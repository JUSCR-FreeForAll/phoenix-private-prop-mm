//! The idempotent two-phase settlement machine (PRD §7.3).
//!
//! ```text
//! INTENT(PaymentSubmitted) --ConfirmPayment--> PaymentConfirmed
//!   --CreateDepositBatch--> batch Pending
//!   --SettleDepositBatch--> batch Settled (shares minted on-chain)
//!   --ActivateShares-----> receipt Active
//! ```
//!
//! Rules (PRD §7.3): every step re-reads on-chain state first and is skipped
//! if already done; a batch settles exactly once (status guard on-chain);
//! nothing is ever re-sent on an ambiguous failure without a fresh read.
//! Batch ids are derived deterministically from the intent identity so a
//! restarted watcher reconstructs the same id without local state:
//! `batch_id = u64_le(sha256(receipt_id ‖ client_ref_id)[..8])`.

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use solana_pubkey::Pubkey;
use tracing::info;

use crate::chain::{ChainReader, ChainSender};
use crate::ixn::{self, LedgerKeys, VaultKeys};
use crate::magicblock_adapter::{settlement_sig_hash, DeterministicIntakeWatcher, PaymentSource};
use crate::pda;
use crate::state::CursorState;
use shared_types::{
    u128_from_le, u128_to_le, ActivateSharesArgs, CreateBatchArgs, IntentStatus,
    PrivateDepositIntent, PrivateInvestorReceipt, ReceiptStatus, SettleBatchArgs, SettlementBatch,
    SettlementKind, SettlementStatus, VaultConfig,
};

pub fn read_vault_config<R: ChainReader>(reader: &R, config: &Pubkey) -> Result<VaultConfig> {
    let snap = reader
        .account(config)?
        .with_context(|| format!("vault config {config} not found"))?;
    pda::parse_pod::<VaultConfig>(&snap.data, "VaultConfig")
}

pub fn batch_id_for(receipt_id: &[u8; 32], client_ref_id: u64) -> u64 {
    let mut h = Sha256::new();
    h.update(receipt_id);
    h.update(client_ref_id.to_le_bytes());
    let d = h.finalize();
    u64::from_le_bytes(d[..8].try_into().unwrap())
}

/// One watcher tick: absorb new intake payments, then push every in-flight
/// intent as far forward as on-chain state allows. Returns actions taken.
pub fn tick<R: ChainReader, S: ChainSender>(
    reader: &R,
    sender: &S,
    vault: &VaultKeys,
    ledger: &LedgerKeys,
    intake: &Pubkey,
    cursor: &mut CursorState,
) -> Result<usize> {
    let mut actions = 0;

    // 1. New payments since the cursor -> remember (sig, amount) envelopes.
    let watcher = DeterministicIntakeWatcher::new(reader, *intake);
    let payments = watcher.poll_payments(cursor.last_processed_signature.as_deref())?;
    if let Some(last) = payments.last() {
        cursor.last_processed_signature = Some(last.signature.clone());
    }
    for p in payments {
        if p.amount_e6 > 0 {
            cursor.pending_payments.push((p.signature, p.amount_e6));
        }
    }

    // 2. Scan ledger intents and drive each one forward.
    let cfg = read_vault_config(reader, &vault.config)?;
    let intents = reader.program_accounts(&ledger.program, PrivateDepositIntent::LEN)?;
    for (_addr, data) in intents {
        let intent: PrivateDepositIntent = match pda::parse_pod(&data, "intent") {
            Ok(i) => i,
            Err(_) => continue,
        };
        actions += drive_intent(reader, sender, vault, ledger, intake, cursor, &cfg, &intent)?;
    }
    Ok(actions)
}

#[allow(clippy::too_many_arguments)]
fn drive_intent<R: ChainReader, S: ChainSender>(
    reader: &R,
    sender: &S,
    vault: &VaultKeys,
    ledger: &LedgerKeys,
    intake: &Pubkey,
    cursor: &mut CursorState,
    cfg: &VaultConfig,
    intent: &PrivateDepositIntent,
) -> Result<usize> {
    let receipt_id = intent.receipt_id;
    let client_ref = intent.client_ref_id;
    let batch_id = batch_id_for(&receipt_id, client_ref);
    let mut actions = 0;

    let status = IntentStatus::from_u8(intent.status);

    // Step 1: ConfirmPayment — only from PaymentSubmitted, and only when a
    // matching unconsumed payment envelope exists (matched by exact amount,
    // oldest first — the deterministic adapter's matching rule).
    if status == Some(IntentStatus::PaymentSubmitted) {
        let found = cursor
            .pending_payments
            .iter()
            .position(|(_, amt)| *amt == intent.amount_e6);
        if let Some(idx) = found {
            let (sig, _) = cursor.pending_payments[idx].clone();
            let hash = settlement_sig_hash(&sig)?;
            let ix = ixn::confirm_payment(ledger, &receipt_id, client_ref, hash);
            sender.send("confirm-payment", &[ix])?;
            cursor.pending_payments.remove(idx);
            cursor.confirmed_sigs.push((batch_id, sig));
            info!(batch_id, amount_e6 = intent.amount_e6, "payment confirmed");
            actions += 1;
        }
        return Ok(actions); // re-read next tick before advancing further
    }

    if status != Some(IntentStatus::PaymentConfirmed) {
        return Ok(actions); // Created (waiting), Consumed, or Expired: nothing to do
    }

    // Step 2: CreateDepositBatch — only if the batch PDA does not exist.
    let batch_key = pda::batch(
        &vault.program,
        &vault.config,
        cfg.current_epoch,
        batch_id,
        SettlementKind::Deposit as u8,
    );
    let batch_snap = reader.account(&batch_key)?;
    let batch: Option<SettlementBatch> = match &batch_snap {
        Some(snap) => Some(pda::parse_pod(&snap.data, "batch")?),
        None => None,
    };
    match batch.map(|b| SettlementStatus::from_u8(b.status)) {
        None => {
            let mut root = [0u8; 32];
            let mut h = Sha256::new();
            h.update(receipt_id);
            h.update(batch_id.to_le_bytes());
            root.copy_from_slice(&h.finalize());
            let args = CreateBatchArgs {
                epoch: cfg.current_epoch,
                batch_id,
                amount_e6: intent.amount_e6,
                shares: u128_to_le(0),
                receipt_root: root,
            };
            let ix = ixn::create_batch(vault, SettlementKind::Deposit, intake, &args);
            sender.send("create-deposit-batch", &[ix])?;
            info!(
                batch_id,
                amount_e6 = intent.amount_e6,
                "deposit batch created"
            );
            actions += 1;
        }
        Some(Some(SettlementStatus::Pending)) => {
            // Step 3: settle exactly once, funded by the intake balance.
            let intake_balance = reader
                .account(intake)?
                .map(|s| pda::token_amount(&s.data))
                .transpose()?
                .unwrap_or(0);
            if intake_balance < intent.amount_e6 {
                return Ok(actions); // wait for funds; do not force
            }
            let sig = cursor
                .confirmed_sigs
                .iter()
                .find(|(b, _)| *b == batch_id)
                .map(|(_, s)| s.clone())
                .context("confirmed payment signature missing from cursor (rescan intake)")?;
            let args = SettleBatchArgs {
                epoch: cfg.current_epoch,
                batch_id,
                settled_signature_hash: settlement_sig_hash(&sig)?,
            };
            let ix = ixn::settle_deposit_batch(vault, intake, &args);
            sender.send("settle-deposit-batch", &[ix])?;
            info!(batch_id, "deposit batch settled");
            actions += 1;
        }
        Some(Some(SettlementStatus::Settled)) => {
            // Step 4: activate shares on the receipt (skipped once Active).
            let receipt_key = pda::receipt(&ledger.program, &receipt_id);
            let receipt: PrivateInvestorReceipt = match reader.account(&receipt_key)? {
                Some(snap) => pda::parse_pod(&snap.data, "receipt")?,
                None => return Ok(actions),
            };
            if ReceiptStatus::from_u8(receipt.status) == Some(ReceiptStatus::PendingEpoch) {
                let shares = u128_from_le(&batch.unwrap().shares);
                let args = ActivateSharesArgs {
                    batch_id,
                    activation_epoch: cfg.current_epoch,
                    shares: u128_to_le(shares),
                    min_lock_epochs: cfg.risk.min_lock_epochs,
                    _pad: [0; 6],
                };
                let ix = ixn::activate_shares(ledger, &receipt_id, client_ref, &args);
                sender.send("activate-shares", &[ix])?;
                info!(batch_id, "shares activated");
                actions += 1;
            }
        }
        _ => {}
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytemuck::Zeroable;
    use shared_types::AccountKind;
    use std::cell::RefCell;
    use std::collections::HashMap;

    use crate::chain::AccountSnapshot;
    use solana_instruction::Instruction;

    /// Scripted chain: accounts by key, plus a recorder for sent labels.
    struct Mock {
        accounts: HashMap<Pubkey, Vec<u8>>,
        intents: Vec<Vec<u8>>,
        sent: RefCell<Vec<String>>,
        payer_key: Pubkey,
    }

    impl ChainReader for Mock {
        fn account(&self, key: &Pubkey) -> Result<Option<AccountSnapshot>> {
            Ok(self.accounts.get(key).map(|d| AccountSnapshot {
                owner: Pubkey::new_unique(),
                data: d.clone(),
            }))
        }
        fn program_accounts(&self, _p: &Pubkey, len: usize) -> Result<Vec<(Pubkey, Vec<u8>)>> {
            Ok(self
                .intents
                .iter()
                .filter(|d| d.len() == len)
                .map(|d| (Pubkey::new_unique(), d.clone()))
                .collect())
        }
        fn signatures_for(&self, _a: &Pubkey, _u: Option<&str>) -> Result<Vec<String>> {
            Ok(vec![])
        }
        fn token_delta(&self, _s: &str, _t: &Pubkey) -> Result<i128> {
            Ok(0)
        }
        fn now_unix(&self) -> i64 {
            0
        }
    }

    impl ChainSender for Mock {
        fn payer(&self) -> Pubkey {
            self.payer_key
        }
        fn send(&self, label: &str, _ixs: &[Instruction]) -> Result<String> {
            self.sent.borrow_mut().push(label.to_string());
            // 64-byte zero signature is valid base58 input for hashing.
            Ok(bs58::encode([7u8; 64]).into_string())
        }
    }

    // ChainSender::send takes &str in the real trait; adapt via a wrapper so
    // the mock can record static labels.
    impl Mock {
        fn new() -> Self {
            Self {
                accounts: HashMap::new(),
                intents: Vec::new(),
                sent: RefCell::new(Vec::new()),
                payer_key: Pubkey::new_unique(),
            }
        }
    }

    fn keys() -> (VaultKeys, LedgerKeys, Pubkey) {
        let vp = Pubkey::new_unique();
        let lp = Pubkey::new_unique();
        let config = pda::config(&vp);
        (
            VaultKeys {
                program: vp,
                config,
                settlement_signer: Pubkey::new_unique(),
                usdc_vault: Pubkey::new_unique(),
            },
            LedgerKeys {
                program: lp,
                config: pda::ledger_config(&lp),
                settlement_signer: Pubkey::new_unique(),
            },
            Pubkey::new_unique(),
        )
    }

    fn vault_config() -> Vec<u8> {
        let mut cfg = VaultConfig::zeroed();
        cfg.kind = AccountKind::VaultConfig as u8;
        cfg.current_epoch = 1;
        bytemuck::bytes_of(&cfg).to_vec()
    }

    fn intent(status: IntentStatus, amount: u64) -> Vec<u8> {
        let mut i = PrivateDepositIntent::zeroed();
        i.kind = AccountKind::DepositIntent as u8;
        i.status = status as u8;
        i.receipt_id = [9u8; 32];
        i.client_ref_id = 1;
        i.amount_e6 = amount;
        bytemuck::bytes_of(&i).to_vec()
    }

    #[test]
    fn batch_id_is_deterministic() {
        let a = batch_id_for(&[9u8; 32], 1);
        let b = batch_id_for(&[9u8; 32], 1);
        assert_eq!(a, b);
        assert_ne!(a, batch_id_for(&[9u8; 32], 2));
    }

    #[test]
    fn confirm_only_fires_with_matching_payment() {
        let (vault, ledger, intake) = keys();
        let mut mock = Mock::new();
        mock.accounts.insert(vault.config, vault_config());
        mock.intents
            .push(intent(IntentStatus::PaymentSubmitted, 500));

        // No pending payment -> no action.
        let mut cursor = CursorState::new(intake.to_string());
        let n = tick(&mock, &mock, &vault, &ledger, &intake, &mut cursor).unwrap();
        assert_eq!(n, 0);
        assert!(mock.sent.borrow().is_empty());

        // Matching payment -> exactly one ConfirmPayment.
        cursor
            .pending_payments
            .push((bs58::encode([1u8; 64]).into_string(), 500));
        let n = tick(&mock, &mock, &vault, &ledger, &intake, &mut cursor).unwrap();
        assert_eq!(n, 1);
        assert_eq!(*mock.sent.borrow(), vec!["confirm-payment"]);
        assert!(cursor.pending_payments.is_empty());
        assert_eq!(cursor.confirmed_sigs.len(), 1);
    }

    #[test]
    fn confirmed_intent_creates_batch_then_settles_then_activates() {
        let (vault, ledger, intake) = keys();
        let mut mock = Mock::new();
        mock.accounts.insert(vault.config, vault_config());
        mock.intents
            .push(intent(IntentStatus::PaymentConfirmed, 500));
        let mut cursor = CursorState::new(intake.to_string());
        let batch_id = batch_id_for(&[9u8; 32], 1);
        cursor
            .confirmed_sigs
            .push((batch_id, bs58::encode([1u8; 64]).into_string()));

        // Tick 1: batch missing -> create only.
        let n = tick(&mock, &mock, &vault, &ledger, &intake, &mut cursor).unwrap();
        assert_eq!(n, 1);
        assert_eq!(*mock.sent.borrow(), vec!["create-deposit-batch"]);

        // Script: batch now Pending + intake funded -> settle only.
        let batch_key = pda::batch(&vault.program, &vault.config, 1, batch_id, 0);
        let mut b = SettlementBatch::zeroed();
        b.status = SettlementStatus::Pending as u8;
        b.amount_e6 = 500;
        mock.accounts
            .insert(batch_key, bytemuck::bytes_of(&b).to_vec());
        let mut token = vec![0u8; 165];
        token[64..72].copy_from_slice(&500u64.to_le_bytes());
        mock.accounts.insert(intake, token);
        mock.sent.borrow_mut().clear();
        let n = tick(&mock, &mock, &vault, &ledger, &intake, &mut cursor).unwrap();
        assert_eq!(n, 1);
        assert_eq!(*mock.sent.borrow(), vec!["settle-deposit-batch"]);

        // Script: batch Settled + receipt PendingEpoch -> activate only.
        b.status = SettlementStatus::Settled as u8;
        b.shares = u128_to_le(500_000);
        mock.accounts
            .insert(batch_key, bytemuck::bytes_of(&b).to_vec());
        let mut r = PrivateInvestorReceipt::zeroed();
        r.status = ReceiptStatus::PendingEpoch as u8;
        r.receipt_id = [9u8; 32];
        mock.accounts.insert(
            pda::receipt(&ledger.program, &[9u8; 32]),
            bytemuck::bytes_of(&r).to_vec(),
        );
        mock.sent.borrow_mut().clear();
        let n = tick(&mock, &mock, &vault, &ledger, &intake, &mut cursor).unwrap();
        assert_eq!(n, 1);
        assert_eq!(*mock.sent.borrow(), vec!["activate-shares"]);

        // Script: receipt Active -> fully idempotent, nothing sent.
        r.status = ReceiptStatus::Active as u8;
        mock.accounts.insert(
            pda::receipt(&ledger.program, &[9u8; 32]),
            bytemuck::bytes_of(&r).to_vec(),
        );
        mock.sent.borrow_mut().clear();
        let n = tick(&mock, &mock, &vault, &ledger, &intake, &mut cursor).unwrap();
        assert_eq!(n, 0);
        assert!(mock.sent.borrow().is_empty());
    }
}
