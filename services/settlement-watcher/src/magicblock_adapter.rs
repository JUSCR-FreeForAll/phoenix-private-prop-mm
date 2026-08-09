//! `MagicBlock` private-payments settlement adapter (PRD §7.2, §14.4-B).
//!
//! The vault settles deposits against *private* payments. What the on-chain
//! two-phase machine actually consumes is tiny: a payment's transaction
//! signature (hashed with sha256 → the single-use `payment_sig_hash` replay
//! guard) plus its e6 amount. [`PaymentEnvelope`] captures exactly that.
//!
//! Two sources produce envelopes behind the [`PaymentSource`] trait:
//!
//! - [`DeterministicIntakeWatcher`] (local research, this crate's `run`
//!   loop): scans the configured intake token account for balance increases
//!   via [`ChainReader`] and emits one envelope per confirmed funding
//!   transaction. Fully deterministic and replayable on Surfpool.
//! - Production: a client for the `MagicBlock` private-payments API
//!   (`POST /v1/spl/transfer`, wire shape [`MagicBlockTransferResponse`]).
//!   Network access to the real API is **out of v0 scope**; only the wire
//!   contract is pinned here (and by the recorded-response fixture under
//!   `tests/fixtures/`). The settlement envelope and the downstream state
//!   machine are identical in both modes.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use solana_pubkey::Pubkey;
use tracing::debug;

use crate::b64;
use crate::chain::ChainReader;

/// Payment visibility as reported by the payment rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Private is the production path; local adapter emits Public
pub enum PaymentVisibility {
    /// Routed through the private rail (production default).
    Private,
    /// Publicly visible transfer (deterministic local adapter).
    Public,
}

/// The settlement-relevant facts of one payment. This is the *only* thing
/// the two-phase machine learns about a payment; identities never enter.
#[derive(Debug, Clone)]
#[allow(dead_code)] // client_ref_id/visibility flow through the production adapter
pub struct PaymentEnvelope {
    /// Base58 transaction signature of the funding transfer.
    pub signature: String,
    /// Net e6 credit to the intake account. `0` marks a non-funding
    /// transaction observed on the intake (cursor still advances past it).
    pub amount_e6: u64,
    /// Client reference id when the payment API supplies one.
    pub client_ref_id: Option<u64>,
    pub visibility: PaymentVisibility,
}

/// A source of payment envelopes, oldest-first, resuming after `cursor`
/// (the last fully processed signature).
pub trait PaymentSource {
    fn poll_payments(&self, cursor: Option<&str>) -> Result<Vec<PaymentEnvelope>>;
}

/// sha256 of the raw 64-byte payment signature — the settlement envelope
/// hash used both by private-ledger `ConfirmPayment` and prop-vault
/// `SettleDepositBatch`/`SettleWithdrawalBatch` (`settled_signature_hash`).
pub fn settlement_sig_hash(signature_base58: &str) -> Result<[u8; 32]> {
    let bytes = bs58::decode(signature_base58)
        .into_vec()
        .context("payment signature is not base58")?;
    if bytes.len() != 64 {
        bail!(
            "payment signature must decode to 64 bytes, got {}",
            bytes.len()
        );
    }
    Ok(Sha256::digest(&bytes).into())
}

/// Deterministic local adapter: emits an envelope for every new confirmed
/// transaction touching the intake token account, with `amount_e6` equal to
/// the net token credit (0 for outflows/no-ops).
pub struct DeterministicIntakeWatcher<'a, R: ChainReader> {
    reader: &'a R,
    intake: Pubkey,
}

impl<'a, R: ChainReader> DeterministicIntakeWatcher<'a, R> {
    pub fn new(reader: &'a R, intake: Pubkey) -> Self {
        Self { reader, intake }
    }
}

impl<R: ChainReader> PaymentSource for DeterministicIntakeWatcher<'_, R> {
    fn poll_payments(&self, cursor: Option<&str>) -> Result<Vec<PaymentEnvelope>> {
        let mut signatures = self.reader.signatures_for(&self.intake, cursor)?;
        signatures.reverse(); // newest-first → oldest-first
        let mut envelopes = Vec::with_capacity(signatures.len());
        for signature in signatures {
            let delta = self.reader.token_delta(&signature, &self.intake)?;
            let amount_e6 = u64::try_from(delta.max(0)).unwrap_or(0);
            debug!(amount_e6, "intake transaction observed");
            envelopes.push(PaymentEnvelope {
                signature,
                amount_e6,
                client_ref_id: None,
                visibility: PaymentVisibility::Public,
            });
        }
        Ok(envelopes)
    }
}

/// Wire shape of a `MagicBlock` `POST /v1/spl/transfer` response (PRD §7.2).
///
/// The `tests/fixtures/magicblock_transfer_response.json` fixture pinning
/// this schema is **synthetic** (hand-recorded to the documented shape);
/// network access to the real API is out of v0 scope.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)] // exercised by the schema contract test; production client pending
pub struct MagicBlockTransferResponse {
    /// Base64-encoded, fully signed transfer transaction.
    pub transaction: String,
    /// Base58 public keys that signed the transfer.
    pub signers: Vec<String>,
    pub client_ref_id: u64,
    /// `"private"` on the private rail.
    pub visibility: String,
}

impl MagicBlockTransferResponse {
    /// Extract the primary (fee-payer) signature from the serialized
    /// transaction: `shortvec(count) ++ signatures[64] ++ message`.
    #[allow(dead_code)] // production-adapter surface, contract-tested
    pub fn primary_signature(&self) -> Result<String> {
        let raw = b64::decode(&self.transaction).context("transaction is not base64")?;
        let (count, offset) = decode_shortvec_len(&raw)?;
        if count == 0 {
            bail!("transaction carries no signatures");
        }
        let sig = raw
            .get(offset..offset + 64)
            .context("transaction too short for its signature table")?;
        Ok(bs58::encode(sig).into_string())
    }

    /// Convert to the settlement envelope. The response does not carry the
    /// amount; the caller supplies it from the transfer request it made.
    #[allow(dead_code, clippy::wrong_self_convention)] // production-adapter surface, contract-tested
    pub fn into_envelope(&self, amount_e6: u64) -> Result<PaymentEnvelope> {
        let visibility = match self.visibility.as_str() {
            "private" => PaymentVisibility::Private,
            "public" => PaymentVisibility::Public,
            other => bail!("unknown payment visibility {other:?}"),
        };
        Ok(PaymentEnvelope {
            signature: self.primary_signature()?,
            amount_e6,
            client_ref_id: Some(self.client_ref_id),
            visibility,
        })
    }
}

/// Decode a Solana compact-u16 (shortvec) length prefix.
#[allow(dead_code)] // used by the production adapter's tx introspection
fn decode_shortvec_len(data: &[u8]) -> Result<(usize, usize)> {
    let mut value = 0usize;
    for (index, &byte) in data.iter().take(3).enumerate() {
        value |= usize::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return Ok((value, index + 1));
        }
    }
    bail!("malformed shortvec length prefix");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recorded-response contract test: the fixture pins the documented
    /// `POST /v1/spl/transfer` schema (synthetic; see module docs).
    #[test]
    fn magicblock_fixture_contract() {
        let raw = include_str!("../tests/fixtures/magicblock_transfer_response.json");
        let response: MagicBlockTransferResponse =
            serde_json::from_str(raw).expect("fixture must match the documented schema");

        assert_eq!(response.visibility, "private");
        assert_eq!(response.client_ref_id, 42);
        assert_eq!(response.signers.len(), 1);

        // The primary signature is recoverable from the serialized tx…
        let signature = response.primary_signature().unwrap();
        assert_eq!(
            signature,
            "2Ana1pUpv2ZbMVkwF5FXapYeBEjdxDatLn7nvJkhgTSXbs59SyZSx866bXirPgj8QQVB57uxHJBG1YFvkRbFj4T"
        );

        // …and hashes to the settlement envelope hash the on-chain machine
        // consumes (sha256 over the 64 raw signature bytes).
        let hash = settlement_sig_hash(&signature).unwrap();
        assert_eq!(
            hex::encode(hash),
            "20a7ec84684f7fe124cb3727d049734ab0b7da2f52fcafbcef989ecfd91e870b"
        );

        let envelope = response.into_envelope(25_000_000).unwrap();
        assert_eq!(envelope.visibility, PaymentVisibility::Private);
        assert_eq!(envelope.client_ref_id, Some(42));
        assert_eq!(envelope.amount_e6, 25_000_000);
    }

    #[test]
    fn sig_hash_rejects_bad_input() {
        assert!(settlement_sig_hash("not-base58-!!").is_err());
        // 32 bytes is a pubkey, not a signature.
        let short = bs58::encode([1u8; 32]).into_string();
        assert!(settlement_sig_hash(&short).is_err());
    }

    #[test]
    fn shortvec_lengths() {
        assert_eq!(decode_shortvec_len(&[1, 0]).unwrap(), (1, 1));
        assert_eq!(decode_shortvec_len(&[0x80, 0x01]).unwrap(), (128, 2));
        assert!(decode_shortvec_len(&[0x80, 0x80, 0x80, 0x80]).is_err());
    }
}
