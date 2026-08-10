//! PDA derivations and light account parsing shared by the CLI and engine.
//!
//! Seeds mirror `docs/reference/prop-vault-abi.md` and
//! `docs/reference/private-ledger-abi.md`; layouts are the frozen
//! `shared-types` PODs.

use anyhow::{anyhow, bail, Result};
use solana_pubkey::Pubkey;

/// SPL Token program.
pub const TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

/// `["vault_authority", config]` vs the vault program.
pub fn config(vault_program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"config"], vault_program).0
}

pub fn ledger_config(ledger_program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"ledger"], ledger_program).0
}

pub fn vault_authority(vault_program: &Pubkey, config: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[shared_types::SEED_VAULT_AUTHORITY, config.as_ref()],
        vault_program,
    )
    .0
}

/// `["epoch", config, u64_le(epoch)]` vs the vault program.
pub fn epoch_state(vault_program: &Pubkey, config: &Pubkey, epoch: u64) -> Pubkey {
    Pubkey::find_program_address(
        &[
            shared_types::SEED_EPOCH,
            config.as_ref(),
            &epoch.to_le_bytes(),
        ],
        vault_program,
    )
    .0
}

/// `["batch", config, u64_le(epoch), u64_le(id), [kind]]` vs the vault
/// program (kind: 0 deposit / 1 withdrawal).
pub fn batch(
    vault_program: &Pubkey,
    config: &Pubkey,
    epoch: u64,
    batch_id: u64,
    kind: u8,
) -> Pubkey {
    Pubkey::find_program_address(
        &[
            shared_types::SEED_BATCH,
            config.as_ref(),
            &epoch.to_le_bytes(),
            &batch_id.to_le_bytes(),
            &[kind],
        ],
        vault_program,
    )
    .0
}

/// `["receipt", receipt_id]` vs the ledger program.
pub fn receipt(ledger_program: &Pubkey, receipt_id: &[u8; 32]) -> Pubkey {
    Pubkey::find_program_address(&[shared_types::SEED_RECEIPT, receipt_id], ledger_program).0
}

/// `["intent", receipt_id, u64_le(client_ref_id)]` vs the ledger program.
pub fn intent(ledger_program: &Pubkey, receipt_id: &[u8; 32], client_ref_id: u64) -> Pubkey {
    Pubkey::find_program_address(
        &[
            shared_types::SEED_INTENT,
            receipt_id,
            &client_ref_id.to_le_bytes(),
        ],
        ledger_program,
    )
    .0
}

/// Copy-parse a POD account image regardless of alignment.
pub fn parse_pod<T: bytemuck::Pod>(data: &[u8], what: &str) -> Result<T> {
    let len = core::mem::size_of::<T>();
    let bytes = data
        .get(..len)
        .ok_or_else(|| anyhow!("{what}: account data too short ({} < {len})", data.len()))?;
    Ok(bytemuck::pod_read_unaligned(bytes))
}

/// `amount` field (u64 LE at offset 64) of an SPL token account.
pub fn token_amount(data: &[u8]) -> Result<u64> {
    let bytes = data
        .get(64..72)
        .ok_or_else(|| anyhow!("token account data too short"))?;
    Ok(u64::from_le_bytes(bytes.try_into().expect("8-byte slice")))
}

/// Parse a 32-byte hex string (e.g. a receipt root or receipt id).
pub fn parse_hex32(s: &str) -> Result<[u8; 32]> {
    let bytes = hex::decode(s)?;
    let Ok(array) = <[u8; 32]>::try_from(bytes) else {
        bail!("expected 32 bytes of hex, got {} characters", s.len());
    };
    Ok(array)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex32_roundtrip() {
        let root = [7u8; 32];
        assert_eq!(parse_hex32(&hex::encode(root)).unwrap(), root);
        assert!(parse_hex32("abcd").is_err());
    }

    #[test]
    fn token_amount_offset() {
        let mut data = vec![0u8; 165];
        data[64..72].copy_from_slice(&42u64.to_le_bytes());
        assert_eq!(token_amount(&data).unwrap(), 42);
        assert!(token_amount(&data[..60]).is_err());
    }
}
