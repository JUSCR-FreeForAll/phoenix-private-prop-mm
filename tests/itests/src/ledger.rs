//! private-ledger instruction builders + readers
//! (docs/reference/private-ledger-abi.md).

use anyhow::{anyhow, Result};
use bytemuck::Zeroable;
use shared_types::{
    ActivateSharesArgs, ConfirmPaymentArgs, CreateDepositIntentArgs, LedgerConfig,
    MarkWithdrawalIncludedArgs, PrivateDepositIntent, PrivateInvestorReceipt,
    PrivateLedgerInstruction, RequestWithdrawalArgs,
};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;

use crate::surfnet::Surfnet;
use crate::vault::{PRIVATE_LEDGER_ID, SYSTEM_PROGRAM};

pub fn ledger_pda() -> Pubkey {
    Pubkey::find_program_address(&[b"ledger"], &PRIVATE_LEDGER_ID).0
}

pub fn receipt_pda(receipt_id: &[u8; 32]) -> Pubkey {
    Pubkey::find_program_address(&[b"receipt", receipt_id], &PRIVATE_LEDGER_ID).0
}

pub fn intent_pda(receipt_id: &[u8; 32], client_ref_id: u64) -> Pubkey {
    Pubkey::find_program_address(
        &[b"intent", receipt_id, &client_ref_id.to_le_bytes()],
        &PRIVATE_LEDGER_ID,
    )
    .0
}

fn data_of<T: bytemuck::Pod>(tag: PrivateLedgerInstruction, args: &T) -> Vec<u8> {
    let mut d = vec![tag as u8];
    d.extend_from_slice(bytemuck::bytes_of(args));
    d
}

pub fn init_ledger(
    payer: &Pubkey,
    settlement_authority: &Pubkey,
    auditor: &Pubkey,
    vault_config: &Pubkey,
) -> Instruction {
    Instruction {
        program_id: PRIVATE_LEDGER_ID,
        accounts: vec![
            AccountMeta::new(*payer, true),
            AccountMeta::new(ledger_pda(), false),
            AccountMeta::new_readonly(*settlement_authority, false),
            AccountMeta::new_readonly(*auditor, false),
            AccountMeta::new_readonly(*vault_config, false),
            AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
        ],
        data: vec![PrivateLedgerInstruction::InitLedger as u8],
    }
}

#[allow(clippy::too_many_arguments)]
pub fn create_deposit_intent(
    deposit_identity: &Pubkey,
    receipt_id: [u8; 32],
    client_ref_id: u64,
    amount_e6: u64,
    selected_lock_epochs: u16,
    target_batch_id: u64,
    expires_at: i64,
) -> Instruction {
    let mut args = CreateDepositIntentArgs::zeroed();
    args.receipt_id = receipt_id;
    args.client_ref_id = client_ref_id;
    args.amount_e6 = amount_e6;
    args.selected_lock_epochs = selected_lock_epochs;
    args.target_batch_id = target_batch_id;
    args.expires_at = expires_at;
    Instruction {
        program_id: PRIVATE_LEDGER_ID,
        accounts: vec![
            AccountMeta::new(*deposit_identity, true),
            AccountMeta::new_readonly(ledger_pda(), false),
            AccountMeta::new(receipt_pda(&receipt_id), false),
            AccountMeta::new(intent_pda(&receipt_id, client_ref_id), false),
            AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
        ],
        data: data_of(PrivateLedgerInstruction::CreateDepositIntent, &args),
    }
}

pub fn record_payment_submitted(
    deposit_identity: &Pubkey,
    receipt_id: &[u8; 32],
    client_ref_id: u64,
) -> Instruction {
    Instruction {
        program_id: PRIVATE_LEDGER_ID,
        accounts: vec![
            AccountMeta::new_readonly(*deposit_identity, true),
            AccountMeta::new_readonly(receipt_pda(receipt_id), false),
            AccountMeta::new(intent_pda(receipt_id, client_ref_id), false),
        ],
        data: vec![PrivateLedgerInstruction::RecordPaymentSubmitted as u8],
    }
}

pub fn confirm_payment(
    settlement_authority: &Pubkey,
    receipt_id: &[u8; 32],
    client_ref_id: u64,
    payment_sig_hash: [u8; 32],
) -> Instruction {
    let args = ConfirmPaymentArgs { payment_sig_hash };
    Instruction {
        program_id: PRIVATE_LEDGER_ID,
        accounts: vec![
            AccountMeta::new_readonly(*settlement_authority, true),
            AccountMeta::new_readonly(ledger_pda(), false),
            AccountMeta::new(receipt_pda(receipt_id), false),
            AccountMeta::new(intent_pda(receipt_id, client_ref_id), false),
        ],
        data: data_of(PrivateLedgerInstruction::ConfirmPayment, &args),
    }
}

pub fn activate_shares(
    settlement_authority: &Pubkey,
    receipt_id: &[u8; 32],
    client_ref_id: u64,
    batch_id: u64,
    activation_epoch: u64,
    shares: u128,
    min_lock_epochs: u16,
) -> Instruction {
    let mut args = ActivateSharesArgs::zeroed();
    args.batch_id = batch_id;
    args.activation_epoch = activation_epoch;
    args.shares = shares.to_le_bytes();
    args.min_lock_epochs = min_lock_epochs;
    Instruction {
        program_id: PRIVATE_LEDGER_ID,
        accounts: vec![
            AccountMeta::new_readonly(*settlement_authority, true),
            AccountMeta::new_readonly(ledger_pda(), false),
            AccountMeta::new(receipt_pda(receipt_id), false),
            AccountMeta::new(intent_pda(receipt_id, client_ref_id), false),
        ],
        data: data_of(PrivateLedgerInstruction::ActivateShares, &args),
    }
}

pub fn request_withdrawal(
    deposit_identity: &Pubkey,
    receipt_id: &[u8; 32],
    shares: u128,
    current_epoch: u64,
) -> Instruction {
    let args = RequestWithdrawalArgs {
        shares: shares.to_le_bytes(),
        current_epoch,
    };
    Instruction {
        program_id: PRIVATE_LEDGER_ID,
        accounts: vec![
            AccountMeta::new_readonly(*deposit_identity, true),
            AccountMeta::new(receipt_pda(receipt_id), false),
        ],
        data: data_of(PrivateLedgerInstruction::RequestWithdrawal, &args),
    }
}

/// Tags 6 / 7 / 8 share the same account shape.
pub fn withdrawal_mark(
    tag: PrivateLedgerInstruction,
    settlement_authority: &Pubkey,
    receipt_id: &[u8; 32],
    data: Vec<u8>,
) -> Instruction {
    Instruction {
        program_id: PRIVATE_LEDGER_ID,
        accounts: vec![
            AccountMeta::new_readonly(*settlement_authority, true),
            AccountMeta::new_readonly(ledger_pda(), false),
            AccountMeta::new(receipt_pda(receipt_id), false),
        ],
        data: {
            let mut d = vec![tag as u8];
            d.extend_from_slice(&data);
            d
        },
    }
}

pub fn mark_withdrawal_included(
    settlement_authority: &Pubkey,
    receipt_id: &[u8; 32],
    batch_id: u64,
    root: [u8; 32],
) -> Instruction {
    let args = MarkWithdrawalIncludedArgs { batch_id, root };
    withdrawal_mark(
        PrivateLedgerInstruction::MarkWithdrawalIncluded,
        settlement_authority,
        receipt_id,
        bytemuck::bytes_of(&args).to_vec(),
    )
}

pub fn mark_payout_funded(settlement_authority: &Pubkey, receipt_id: &[u8; 32]) -> Instruction {
    withdrawal_mark(
        PrivateLedgerInstruction::MarkPayoutFunded,
        settlement_authority,
        receipt_id,
        Vec::new(),
    )
}

pub fn mark_paid(
    settlement_authority: &Pubkey,
    receipt_id: &[u8; 32],
    payment_sig_hash: [u8; 32],
) -> Instruction {
    withdrawal_mark(
        PrivateLedgerInstruction::MarkPaid,
        settlement_authority,
        receipt_id,
        payment_sig_hash.to_vec(),
    )
}

// ---------------------------------------------------------------------------
// Readers
// ---------------------------------------------------------------------------

pub fn read_ledger(surf: &Surfnet) -> Result<LedgerConfig> {
    let data = surf
        .account_data(&ledger_pda())
        .ok_or_else(|| anyhow!("ledger config missing"))?;
    Ok(bytemuck::pod_read_unaligned(&data[..LedgerConfig::LEN]))
}

pub fn read_receipt(surf: &Surfnet, receipt_id: &[u8; 32]) -> Result<PrivateInvestorReceipt> {
    let data = surf
        .account_data(&receipt_pda(receipt_id))
        .ok_or_else(|| anyhow!("receipt missing"))?;
    Ok(bytemuck::pod_read_unaligned(
        &data[..PrivateInvestorReceipt::LEN],
    ))
}

pub fn read_intent(
    surf: &Surfnet,
    receipt_id: &[u8; 32],
    client_ref_id: u64,
) -> Result<PrivateDepositIntent> {
    let data = surf
        .account_data(&intent_pda(receipt_id, client_ref_id))
        .ok_or_else(|| anyhow!("intent missing"))?;
    Ok(bytemuck::pod_read_unaligned(
        &data[..PrivateDepositIntent::LEN],
    ))
}
