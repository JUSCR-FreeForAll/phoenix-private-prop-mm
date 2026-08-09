//! Transaction/instruction builders for the settlement path.
//!
//! Wire format per the ABI docs: `[tag: u8] ++ bytemuck::bytes_of(args)`,
//! exact length required. Account orders follow
//! `docs/reference/prop-vault-abi.md` (instructions 8–12, 14) and
//! `docs/reference/private-ledger-abi.md` (instructions 3–4).

use bytemuck::Pod;
use shared_types::{
    ActivateSharesArgs, ConfirmPaymentArgs, CreateBatchArgs, OpenEpochArgs, PropVaultInstruction,
    PrivateLedgerInstruction, SettleBatchArgs, SettlementKind,
};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;

use crate::pda;

/// Keys needed to address the vault program.
#[derive(Debug, Clone)]
pub struct VaultKeys {
    pub program: Pubkey,
    pub config: Pubkey,
    pub settlement_signer: Pubkey,
    pub usdc_vault: Pubkey,
}

/// Keys needed to address the private-ledger program.
#[derive(Debug, Clone)]
pub struct LedgerKeys {
    pub program: Pubkey,
    pub config: Pubkey,
    pub settlement_signer: Pubkey,
}

fn build<T: Pod>(program_id: Pubkey, tag: u8, args: &T, accounts: Vec<AccountMeta>) -> Instruction {
    let body = bytemuck::bytes_of(args);
    let mut data = Vec::with_capacity(1 + body.len());
    data.push(tag);
    data.extend_from_slice(body);
    Instruction {
        program_id,
        accounts,
        data,
    }
}

/// prop-vault 8 — `OpenEpoch` for `args.epoch` (must be current + 1).
pub fn open_epoch(keys: &VaultKeys, args: &OpenEpochArgs) -> Instruction {
    let epoch_state = pda::epoch_state(&keys.program, &keys.config, args.epoch);
    build(
        keys.program,
        PropVaultInstruction::OpenEpoch as u8,
        args,
        vec![
            AccountMeta::new(keys.settlement_signer, true),
            AccountMeta::new(keys.config, false),
            AccountMeta::new(epoch_state, false),
            AccountMeta::new_readonly(solana_system_interface::program::ID, false),
        ],
    )
}

/// prop-vault 9/11 — `CreateDepositBatch` / `CreateWithdrawalBatch`.
/// `intake_or_payout` is the recorded settle source (deposits) or payout
/// destination (withdrawals).
pub fn create_batch(
    keys: &VaultKeys,
    kind: SettlementKind,
    intake_or_payout: &Pubkey,
    args: &CreateBatchArgs,
) -> Instruction {
    let epoch_state = pda::epoch_state(&keys.program, &keys.config, args.epoch);
    let batch = pda::batch(
        &keys.program,
        &keys.config,
        args.epoch,
        args.batch_id,
        kind as u8,
    );
    let tag = match kind {
        SettlementKind::Deposit => PropVaultInstruction::CreateDepositBatch,
        SettlementKind::Withdrawal => PropVaultInstruction::CreateWithdrawalBatch,
    };
    build(
        keys.program,
        tag as u8,
        args,
        vec![
            AccountMeta::new(keys.settlement_signer, true),
            AccountMeta::new_readonly(keys.config, false),
            AccountMeta::new(epoch_state, false),
            AccountMeta::new(batch, false),
            AccountMeta::new_readonly(*intake_or_payout, false),
            AccountMeta::new_readonly(solana_system_interface::program::ID, false),
        ],
    )
}

/// prop-vault 10 — `SettleDepositBatch` (single-use; moves intake → vault).
pub fn settle_deposit_batch(
    keys: &VaultKeys,
    intake: &Pubkey,
    args: &SettleBatchArgs,
) -> Instruction {
    let batch = pda::batch(
        &keys.program,
        &keys.config,
        args.epoch,
        args.batch_id,
        SettlementKind::Deposit as u8,
    );
    let vault_authority = pda::vault_authority(&keys.program, &keys.config);
    build(
        keys.program,
        PropVaultInstruction::SettleDepositBatch as u8,
        args,
        vec![
            AccountMeta::new_readonly(keys.settlement_signer, true),
            AccountMeta::new(keys.config, false),
            AccountMeta::new(batch, false),
            AccountMeta::new(*intake, false),
            AccountMeta::new(keys.usdc_vault, false),
            AccountMeta::new_readonly(vault_authority, false),
            AccountMeta::new_readonly(pda::TOKEN_PROGRAM_ID, false),
        ],
    )
}

/// prop-vault 12 — `SettleWithdrawalBatch` (single-use; pays vault → payout).
pub fn settle_withdrawal_batch(
    keys: &VaultKeys,
    payout: &Pubkey,
    args: &SettleBatchArgs,
) -> Instruction {
    let batch = pda::batch(
        &keys.program,
        &keys.config,
        args.epoch,
        args.batch_id,
        SettlementKind::Withdrawal as u8,
    );
    let vault_authority = pda::vault_authority(&keys.program, &keys.config);
    build(
        keys.program,
        PropVaultInstruction::SettleWithdrawalBatch as u8,
        args,
        vec![
            AccountMeta::new_readonly(keys.settlement_signer, true),
            AccountMeta::new(keys.config, false),
            AccountMeta::new(batch, false),
            AccountMeta::new(keys.usdc_vault, false),
            AccountMeta::new(*payout, false),
            AccountMeta::new_readonly(vault_authority, false),
            AccountMeta::new_readonly(pda::TOKEN_PROGRAM_ID, false),
        ],
    )
}

/// prop-vault 14 — `CloseEpoch` for the config's current epoch.
pub fn close_epoch(keys: &VaultKeys, current_epoch: u64) -> Instruction {
    let epoch_state = pda::epoch_state(&keys.program, &keys.config, current_epoch);
    // No args: data is the tag byte only (`()` serializes to zero bytes).
    build(
        keys.program,
        PropVaultInstruction::CloseEpoch as u8,
        &(),
        vec![
            AccountMeta::new_readonly(keys.settlement_signer, true),
            AccountMeta::new_readonly(keys.config, false),
            AccountMeta::new(epoch_state, false),
        ],
    )
}

/// private-ledger 3 — `ConfirmPayment` binding the payment signature hash to
/// the receipt/intent pair.
pub fn confirm_payment(
    keys: &LedgerKeys,
    receipt_id: &[u8; 32],
    client_ref_id: u64,
    payment_sig_hash: [u8; 32],
) -> Instruction {
    build(
        keys.program,
        PrivateLedgerInstruction::ConfirmPayment as u8,
        &ConfirmPaymentArgs { payment_sig_hash },
        vec![
            AccountMeta::new_readonly(keys.settlement_signer, true),
            AccountMeta::new_readonly(keys.config, false),
            AccountMeta::new(pda::receipt(&keys.program, receipt_id), false),
            AccountMeta::new(pda::intent(&keys.program, receipt_id, client_ref_id), false),
        ],
    )
}

/// private-ledger 4 — `ActivateShares` crediting the batch's shares to the
/// receipt and consuming the confirmed intent.
pub fn activate_shares(
    keys: &LedgerKeys,
    receipt_id: &[u8; 32],
    client_ref_id: u64,
    args: &ActivateSharesArgs,
) -> Instruction {
    build(
        keys.program,
        PrivateLedgerInstruction::ActivateShares as u8,
        args,
        vec![
            AccountMeta::new_readonly(keys.settlement_signer, true),
            AccountMeta::new_readonly(keys.config, false),
            AccountMeta::new(pda::receipt(&keys.program, receipt_id), false),
            AccountMeta::new(pda::intent(&keys.program, receipt_id, client_ref_id), false),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared_types::u128_to_le;

    fn vault_keys() -> VaultKeys {
        VaultKeys {
            program: Pubkey::new_unique(),
            config: Pubkey::new_unique(),
            settlement_signer: Pubkey::new_unique(),
            usdc_vault: Pubkey::new_unique(),
        }
    }

    #[test]
    fn arg_lengths_match_abi() {
        let keys = vault_keys();
        let open = open_epoch(
            &keys,
            &OpenEpochArgs {
                epoch: 1,
                end_slot: 100,
            },
        );
        assert_eq!(open.data.len(), 1 + 16);
        assert_eq!(open.data[0], 8);

        let create = create_batch(
            &keys,
            SettlementKind::Deposit,
            &Pubkey::new_unique(),
            &CreateBatchArgs {
                epoch: 1,
                batch_id: 1,
                amount_e6: 5_000_000,
                shares: u128_to_le(0),
                receipt_root: [9; 32],
            },
        );
        assert_eq!(create.data.len(), 1 + 72);
        assert_eq!(create.data[0], 9);
        assert_eq!(create.accounts.len(), 6);

        let settle = settle_deposit_batch(
            &keys,
            &Pubkey::new_unique(),
            &SettleBatchArgs {
                epoch: 1,
                batch_id: 1,
                settled_signature_hash: [1; 32],
            },
        );
        assert_eq!(settle.data.len(), 1 + 48);
        assert_eq!(settle.data[0], 10);
        assert_eq!(settle.accounts.len(), 7);

        let close = close_epoch(&keys, 1);
        assert_eq!(close.data, vec![14]);
    }

    #[test]
    fn ledger_builders_derive_pdas() {
        let keys = LedgerKeys {
            program: Pubkey::new_unique(),
            config: Pubkey::new_unique(),
            settlement_signer: Pubkey::new_unique(),
        };
        let receipt_id = [3u8; 32];
        let confirm = confirm_payment(&keys, &receipt_id, 7, [5; 32]);
        assert_eq!(confirm.data.len(), 1 + 32);
        assert_eq!(confirm.data[0], 3);
        assert_eq!(
            confirm.accounts[2].pubkey,
            pda::receipt(&keys.program, &receipt_id)
        );
        assert_eq!(
            confirm.accounts[3].pubkey,
            pda::intent(&keys.program, &receipt_id, 7)
        );

        let activate = activate_shares(
            &keys,
            &receipt_id,
            7,
            &ActivateSharesArgs {
                batch_id: 2,
                activation_epoch: 1,
                shares: u128_to_le(1_000_000),
                min_lock_epochs: 1,
                _pad: [0; 6],
            },
        );
        assert_eq!(activate.data.len(), 1 + 40);
        assert_eq!(activate.data[0], 4);
    }
}
