//! Instruction handlers.
//!
//! PER-compatibility: this file uses nothing beyond vanilla Solana semantics
//! (system CPI, Clock/Rent sysvars). On Surfpool it runs as a normal program;
//! in production the same bytecode is delegated into a MagicBlock Private
//! Ephemeral Rollup without change.
//!
//! Privacy invariant: no handler logs receipt ids, deposit identities, or any
//! other account key — only static instruction tags (logged by the
//! dispatcher) and status-code errors leave the program.

use pinocchio::{
    account_info::AccountInfo,
    cpi::invoke_signed,
    instruction::{AccountMeta, Instruction, Seed, Signer},
    program_error::ProgramError,
    pubkey::{find_program_address, Pubkey},
    sysvars::{clock::Clock, rent::Rent, Sysvar},
    ProgramResult,
};
use shared_types::{
    u128_from_le, u128_to_le, AccountKind, ActivateSharesArgs, ConfirmPaymentArgs,
    CreateDepositIntentArgs, IntentStatus, LedgerConfig, MarkWithdrawalIncludedArgs,
    PrivateDepositIntent, PrivateInvestorReceipt, PrivateLedgerInstruction, ReceiptStatus,
    RequestWithdrawalArgs, SetKeyArgs, MIN_DEPOSIT_E6, SEED_INTENT, SEED_LEDGER, SEED_RECEIPT,
};

use crate::{
    error::LedgerError,
    pda,
    read_args,
    transition::{allowed, intent_allowed},
};

const SYSTEM_PROGRAM_ID: Pubkey = [0u8; 32];
const ZERO_HASH: [u8; 32] = [0u8; 32];

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

#[inline]
fn expect_signer(acc: &AccountInfo) -> Result<(), ProgramError> {
    if !acc.is_signer() {
        return Err(LedgerError::MissingRequiredSignature.into());
    }
    Ok(())
}

/// Existing state account: owned by this program, non-empty, right kind byte.
#[inline]
fn check_owned_kind(acc: &AccountInfo, kind: AccountKind) -> Result<(), ProgramError> {
    if !acc.is_owned_by(&pda::ID) {
        return Err(LedgerError::UninitializedAccount.into());
    }
    let data = acc.try_borrow_data()?;
    if data.first().copied() != Some(kind as u8) {
        return Err(LedgerError::InvalidAccountData.into());
    }
    Ok(())
}

#[inline]
fn load<'a, T: bytemuck::Pod>(data: &'a [u8]) -> Result<&'a T, ProgramError> {
    bytemuck::try_from_bytes(data)
        .map_err(|_| ProgramError::from(LedgerError::InvalidAccountData))
}

#[inline]
fn load_mut<'a, T: bytemuck::Pod>(data: &'a mut [u8]) -> Result<&'a mut T, ProgramError> {
    bytemuck::try_from_bytes_mut(data)
        .map_err(|_| ProgramError::from(LedgerError::InvalidAccountData))
}

#[inline]
fn receipt_status(receipt: &PrivateInvestorReceipt) -> Result<ReceiptStatus, ProgramError> {
    ReceiptStatus::from_u8(receipt.status)
        .ok_or_else(|| ProgramError::from(LedgerError::InvalidAccountData))
}

#[inline]
fn intent_status(intent: &PrivateDepositIntent) -> Result<IntentStatus, ProgramError> {
    IntentStatus::from_u8(intent.status)
        .ok_or_else(|| ProgramError::from(LedgerError::InvalidAccountData))
}

/// Signer must be the ledger's settlement authority.
fn check_settlement_authority(
    authority: &AccountInfo,
    ledger_acc: &AccountInfo,
) -> Result<(), ProgramError> {
    expect_signer(authority)?;
    check_owned_kind(ledger_acc, AccountKind::LedgerConfig)?;
    let data = ledger_acc.try_borrow_data()?;
    let cfg: &LedgerConfig = load(&data)?;
    if cfg.settlement_authority != *authority.key() {
        return Err(LedgerError::UnauthorizedSettlementAuthority.into());
    }
    Ok(())
}

/// Receipt + intent pair: kinds already checked; enforce they belong together.
#[inline]
fn check_pair(
    receipt: &PrivateInvestorReceipt,
    intent: &PrivateDepositIntent,
) -> Result<(), ProgramError> {
    if intent.receipt_id != receipt.receipt_id {
        return Err(LedgerError::ReceiptIntentMismatch.into());
    }
    Ok(())
}

/// Create a rent-exempt PDA account owned by this program via system CPI.
/// `payer` must sign; the PDA signs with `signer_seeds` (incl. bump).
fn create_pda_account(
    payer: &AccountInfo,
    target: &AccountInfo,
    space: usize,
    signer_seeds: &[Seed],
) -> ProgramResult {
    let lamports = Rent::get()?.minimum_balance(space);

    // System program CreateAccount: tag(4) ++ lamports(8) ++ space(8) ++ owner(32)
    let mut data = [0u8; 52];
    data[4..12].copy_from_slice(&lamports.to_le_bytes());
    data[12..20].copy_from_slice(&(space as u64).to_le_bytes());
    data[20..52].copy_from_slice(&pda::ID);

    let metas = [
        AccountMeta::writable_signer(payer.key()),
        AccountMeta::writable_signer(target.key()),
    ];
    let ix = Instruction {
        program_id: &SYSTEM_PROGRAM_ID,
        accounts: &metas,
        data: &data,
    };
    invoke_signed::<2>(&ix, &[payer, target], &[Signer::from(signer_seeds)])
}

// The receipt struct is frozen (shared contract). The intent's
// selected_lock_epochs must survive from ConfirmPayment to ActivateShares
// even across multiple confirmed intents, so it is parked in the receipt's
// reserved region as a little-endian u16 (documented in the ABI reference).
#[inline]
fn stored_lock_epochs(receipt: &PrivateInvestorReceipt) -> u16 {
    u16::from_le_bytes([receipt.reserved[0], receipt.reserved[1]])
}

#[inline]
fn set_stored_lock_epochs(receipt: &mut PrivateInvestorReceipt, v: u16) {
    receipt.reserved[0..2].copy_from_slice(&v.to_le_bytes());
}

// ---------------------------------------------------------------------------
// 0 InitLedger
// ---------------------------------------------------------------------------

/// Accounts: `[payer(ws), ledger(w), settlement_authority(r),
/// auditor(r), vault_config(r), system_program(r)]`
pub fn init_ledger(accounts: &[AccountInfo]) -> ProgramResult {
    let [payer, ledger_acc, settlement_authority, auditor, vault_config, _system, ..] = accounts
    else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    expect_signer(payer)?;

    let (expected, bump) = find_program_address(&pda::ledger_seeds(), &pda::ID);
    if &expected != ledger_acc.key() {
        return Err(LedgerError::InvalidPda.into());
    }
    // Once only: an existing (program-owned or allocated) account is final.
    if ledger_acc.is_owned_by(&pda::ID) || !ledger_acc.data_is_empty() {
        return Err(LedgerError::AlreadyInitialized.into());
    }

    let bump_seed = [bump];
    let seeds = [Seed::from(SEED_LEDGER), Seed::from(&bump_seed)];
    create_pda_account(payer, ledger_acc, LedgerConfig::LEN, &seeds)?;

    let mut data = ledger_acc.try_borrow_mut_data()?;
    let cfg: &mut LedgerConfig = load_mut(&mut data)?;
    cfg.kind = AccountKind::LedgerConfig as u8;
    cfg.version = 1;
    cfg.bump = bump;
    cfg.settlement_authority = *settlement_authority.key();
    cfg.auditor = *auditor.key();
    cfg.vault_config = *vault_config.key();
    cfg.next_batch_id = 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// 1 CreateDepositIntent
// ---------------------------------------------------------------------------

/// Accounts: `[deposit_identity(ws), ledger(r), receipt(w), intent(w),
/// system_program(r)]`
///
/// `deposit_identity` is the fresh browser key: it signs, pays rent for the
/// PDAs it creates, and is recorded on the receipt. It is never a PDA seed.
pub fn create_deposit_intent(accounts: &[AccountInfo], arg_data: &[u8]) -> ProgramResult {
    let args: CreateDepositIntentArgs = read_args(arg_data)?;
    let [deposit_identity, ledger_acc, receipt_acc, intent_acc, _system, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    expect_signer(deposit_identity)?;
    check_owned_kind(ledger_acc, AccountKind::LedgerConfig)?;

    if args.amount_e6 < MIN_DEPOSIT_E6 {
        return Err(LedgerError::DepositTooSmall.into());
    }
    let now = Clock::get()?.unix_timestamp;
    if args.expires_at <= now {
        return Err(LedgerError::ExpiryInPast.into());
    }

    // --- receipt: create on first touch, otherwise validate ---
    let (receipt_pda, receipt_bump) =
        find_program_address(&pda::receipt_seeds(&args.receipt_id), &pda::ID);
    if &receipt_pda != receipt_acc.key() {
        return Err(LedgerError::InvalidPda.into());
    }
    if receipt_acc.is_owned_by(&pda::ID) {
        let data = receipt_acc.try_borrow_data()?;
        let receipt: &PrivateInvestorReceipt = load(&data)?;
        if receipt.kind != AccountKind::InvestorReceipt as u8
            || receipt.receipt_id != args.receipt_id
        {
            return Err(LedgerError::InvalidAccountData.into());
        }
        if receipt.deposit_identity != *deposit_identity.key() {
            return Err(LedgerError::ReceiptIdentityMismatch.into());
        }
        if !allowed(
            receipt_status(receipt)?,
            PrivateLedgerInstruction::CreateDepositIntent,
        ) {
            return Err(LedgerError::InvalidReceiptStatus.into());
        }
    } else {
        let bump_seed = [receipt_bump];
        let seeds = [
            Seed::from(SEED_RECEIPT),
            Seed::from(&args.receipt_id),
            Seed::from(&bump_seed),
        ];
        create_pda_account(
            deposit_identity,
            receipt_acc,
            PrivateInvestorReceipt::LEN,
            &seeds,
        )?;
        let mut data = receipt_acc.try_borrow_mut_data()?;
        let receipt: &mut PrivateInvestorReceipt = load_mut(&mut data)?;
        receipt.kind = AccountKind::InvestorReceipt as u8;
        receipt.version = 1;
        receipt.status = ReceiptStatus::PendingPayment as u8;
        receipt.receipt_id = args.receipt_id;
        receipt.deposit_identity = *deposit_identity.key();
    }

    // --- intent: creation must succeed exactly once per (receipt_id,
    // client_ref_id) — the create CPI failing on an existing account is the
    // replay guard; the explicit check gives a clean error code. ---
    let client_ref_le = args.client_ref_id.to_le_bytes();
    let (intent_pda, intent_bump) =
        find_program_address(&pda::intent_seeds(&args.receipt_id, &client_ref_le), &pda::ID);
    if &intent_pda != intent_acc.key() {
        return Err(LedgerError::InvalidPda.into());
    }
    if intent_acc.is_owned_by(&pda::ID) || !intent_acc.data_is_empty() {
        return Err(LedgerError::AlreadyInitialized.into());
    }
    let bump_seed = [intent_bump];
    let seeds = [
        Seed::from(SEED_INTENT),
        Seed::from(&args.receipt_id),
        Seed::from(&client_ref_le),
        Seed::from(&bump_seed),
    ];
    create_pda_account(
        deposit_identity,
        intent_acc,
        PrivateDepositIntent::LEN,
        &seeds,
    )?;
    let mut data = intent_acc.try_borrow_mut_data()?;
    let intent: &mut PrivateDepositIntent = load_mut(&mut data)?;
    intent.kind = AccountKind::DepositIntent as u8;
    intent.version = 1;
    intent.status = IntentStatus::Created as u8;
    intent.receipt_id = args.receipt_id;
    intent.client_ref_id = args.client_ref_id;
    intent.amount_e6 = args.amount_e6;
    intent.selected_lock_epochs = args.selected_lock_epochs;
    intent.target_batch_id = args.target_batch_id;
    intent.expires_at = args.expires_at;
    Ok(())
}

// ---------------------------------------------------------------------------
// 2 RecordPaymentSubmitted
// ---------------------------------------------------------------------------

/// Accounts: `[deposit_identity(s), receipt(r), intent(w)]`
pub fn record_payment_submitted(accounts: &[AccountInfo]) -> ProgramResult {
    let [deposit_identity, receipt_acc, intent_acc, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    expect_signer(deposit_identity)?;
    check_owned_kind(receipt_acc, AccountKind::InvestorReceipt)?;
    check_owned_kind(intent_acc, AccountKind::DepositIntent)?;

    let receipt_data = receipt_acc.try_borrow_data()?;
    let receipt: &PrivateInvestorReceipt = load(&receipt_data)?;
    if receipt.deposit_identity != *deposit_identity.key() {
        return Err(LedgerError::UnauthorizedDepositIdentity.into());
    }

    let mut intent_data = intent_acc.try_borrow_mut_data()?;
    let intent: &mut PrivateDepositIntent = load_mut(&mut intent_data)?;
    check_pair(receipt, intent)?;

    if !allowed(
        receipt_status(receipt)?,
        PrivateLedgerInstruction::RecordPaymentSubmitted,
    ) {
        return Err(LedgerError::InvalidReceiptStatus.into());
    }
    if !intent_allowed(
        intent_status(intent)?,
        PrivateLedgerInstruction::RecordPaymentSubmitted,
    ) {
        return Err(LedgerError::InvalidIntentStatus.into());
    }
    intent.status = IntentStatus::PaymentSubmitted as u8;
    Ok(())
}

// ---------------------------------------------------------------------------
// 3 ConfirmPayment
// ---------------------------------------------------------------------------

/// Accounts: `[settlement_authority(s), ledger(r), receipt(w), intent(w)]`
pub fn confirm_payment(accounts: &[AccountInfo], arg_data: &[u8]) -> ProgramResult {
    let args: ConfirmPaymentArgs = read_args(arg_data)?;
    let [authority, ledger_acc, receipt_acc, intent_acc, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    check_settlement_authority(authority, ledger_acc)?;
    check_owned_kind(receipt_acc, AccountKind::InvestorReceipt)?;
    check_owned_kind(intent_acc, AccountKind::DepositIntent)?;

    let mut receipt_data = receipt_acc.try_borrow_mut_data()?;
    let receipt: &mut PrivateInvestorReceipt = load_mut(&mut receipt_data)?;
    let mut intent_data = intent_acc.try_borrow_mut_data()?;
    let intent: &mut PrivateDepositIntent = load_mut(&mut intent_data)?;
    check_pair(receipt, intent)?;

    // Double-confirm is rejected here: only PaymentSubmitted confirms.
    if !intent_allowed(
        intent_status(intent)?,
        PrivateLedgerInstruction::ConfirmPayment,
    ) {
        return Err(LedgerError::InvalidIntentStatus.into());
    }
    // An expired intent must be cranked with ExpireIntent, never confirmed.
    let now = Clock::get()?.unix_timestamp;
    if now > intent.expires_at {
        return Err(LedgerError::IntentExpired.into());
    }
    if args.payment_sig_hash == ZERO_HASH {
        return Err(LedgerError::PaymentSigHashZero.into());
    }
    if args.payment_sig_hash == receipt.payment_sig_hash {
        return Err(LedgerError::PaymentSigHashReused.into());
    }
    if !allowed(
        receipt_status(receipt)?,
        PrivateLedgerInstruction::ConfirmPayment,
    ) {
        return Err(LedgerError::InvalidReceiptStatus.into());
    }

    receipt.pending_deposit_e6 = receipt
        .pending_deposit_e6
        .checked_add(intent.amount_e6)
        .ok_or(LedgerError::MathOverflow)?;
    receipt.payment_sig_hash = args.payment_sig_hash;
    // Park the strongest lock selection until activation (frozen layout:
    // lives in reserved[0..2], see ABI reference).
    let lock = stored_lock_epochs(receipt).max(intent.selected_lock_epochs);
    set_stored_lock_epochs(receipt, lock);
    // PendingPayment -> PendingEpoch (or stays PendingEpoch when adding).
    receipt.status = ReceiptStatus::PendingEpoch as u8;
    intent.status = IntentStatus::PaymentConfirmed as u8;
    Ok(())
}

// ---------------------------------------------------------------------------
// 4 ActivateShares
// ---------------------------------------------------------------------------

/// Accounts: `[settlement_authority(s), ledger(r), receipt(w), intent(w)]`
pub fn activate_shares(accounts: &[AccountInfo], arg_data: &[u8]) -> ProgramResult {
    let args: ActivateSharesArgs = read_args(arg_data)?;
    let [authority, ledger_acc, receipt_acc, intent_acc, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    check_settlement_authority(authority, ledger_acc)?;
    check_owned_kind(receipt_acc, AccountKind::InvestorReceipt)?;
    check_owned_kind(intent_acc, AccountKind::DepositIntent)?;

    let mut receipt_data = receipt_acc.try_borrow_mut_data()?;
    let receipt: &mut PrivateInvestorReceipt = load_mut(&mut receipt_data)?;
    let mut intent_data = intent_acc.try_borrow_mut_data()?;
    let intent: &mut PrivateDepositIntent = load_mut(&mut intent_data)?;
    check_pair(receipt, intent)?;

    // Idempotence: only PendingEpoch activates, and the batch id must move
    // strictly forward — a replayed activation fails on both guards.
    if !allowed(
        receipt_status(receipt)?,
        PrivateLedgerInstruction::ActivateShares,
    ) {
        return Err(LedgerError::InvalidReceiptStatus.into());
    }
    if !intent_allowed(
        intent_status(intent)?,
        PrivateLedgerInstruction::ActivateShares,
    ) {
        return Err(LedgerError::InvalidIntentStatus.into());
    }
    if args.batch_id <= receipt.latest_batch_id {
        return Err(LedgerError::BatchIdNotMonotonic.into());
    }

    let add = u128_from_le(&args.shares);
    let active = u128_from_le(&receipt.active_shares)
        .checked_add(add)
        .ok_or(LedgerError::MathOverflow)?;
    receipt.active_shares = u128_to_le(active);
    receipt.pending_deposit_e6 = 0;
    receipt.activation_epoch = args.activation_epoch;

    // unlock = activation + max(selected lock recorded at ConfirmPayment,
    // this intent's selection, service minimum).
    let lock = stored_lock_epochs(receipt)
        .max(intent.selected_lock_epochs)
        .max(args.min_lock_epochs) as u64;
    receipt.unlock_epoch = args
        .activation_epoch
        .checked_add(lock)
        .ok_or(LedgerError::MathOverflow)?;
    set_stored_lock_epochs(receipt, 0);

    receipt.latest_batch_id = args.batch_id;
    receipt.status = ReceiptStatus::Active as u8;
    intent.status = IntentStatus::Consumed as u8;
    Ok(())
}

// ---------------------------------------------------------------------------
// 5 RequestWithdrawal
// ---------------------------------------------------------------------------

/// Accounts: `[deposit_identity(s), receipt(w)]`
pub fn request_withdrawal(accounts: &[AccountInfo], arg_data: &[u8]) -> ProgramResult {
    let args: RequestWithdrawalArgs = read_args(arg_data)?;
    let [deposit_identity, receipt_acc, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    expect_signer(deposit_identity)?;
    check_owned_kind(receipt_acc, AccountKind::InvestorReceipt)?;

    let mut receipt_data = receipt_acc.try_borrow_mut_data()?;
    let receipt: &mut PrivateInvestorReceipt = load_mut(&mut receipt_data)?;
    if receipt.deposit_identity != *deposit_identity.key() {
        return Err(LedgerError::UnauthorizedDepositIdentity.into());
    }
    if !allowed(
        receipt_status(receipt)?,
        PrivateLedgerInstruction::RequestWithdrawal,
    ) {
        return Err(LedgerError::InvalidReceiptStatus.into());
    }
    // Early-withdrawal guard (test C6). The epoch is attested downstream by
    // the settlement authority: a lie here only produces a request the
    // authority refuses to include in a batch.
    if args.current_epoch < receipt.unlock_epoch {
        return Err(LedgerError::ReceiptLocked.into());
    }

    let shares = u128_from_le(&args.shares);
    if shares == 0 {
        return Err(LedgerError::ZeroShares.into());
    }
    let active = u128_from_le(&receipt.active_shares);
    if shares > active {
        return Err(LedgerError::InsufficientShares.into());
    }
    receipt.active_shares = u128_to_le(active - shares);
    let pending = u128_from_le(&receipt.pending_withdraw_shares)
        .checked_add(shares)
        .ok_or(LedgerError::MathOverflow)?;
    receipt.pending_withdraw_shares = u128_to_le(pending);
    receipt.withdrawal_request_epoch = args.current_epoch;
    receipt.status = ReceiptStatus::WithdrawalRequested as u8;
    Ok(())
}

// ---------------------------------------------------------------------------
// 6 MarkWithdrawalIncluded
// ---------------------------------------------------------------------------

/// Accounts: `[settlement_authority(s), ledger(r), receipt(w)]`
pub fn mark_withdrawal_included(accounts: &[AccountInfo], arg_data: &[u8]) -> ProgramResult {
    // args.root is carried for the settlement audit trail; the receipt layout
    // has no field for it and it is intentionally not stored.
    let args: MarkWithdrawalIncludedArgs = read_args(arg_data)?;
    let [authority, ledger_acc, receipt_acc, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    check_settlement_authority(authority, ledger_acc)?;
    check_owned_kind(receipt_acc, AccountKind::InvestorReceipt)?;

    let mut receipt_data = receipt_acc.try_borrow_mut_data()?;
    let receipt: &mut PrivateInvestorReceipt = load_mut(&mut receipt_data)?;
    if !allowed(
        receipt_status(receipt)?,
        PrivateLedgerInstruction::MarkWithdrawalIncluded,
    ) {
        return Err(LedgerError::InvalidReceiptStatus.into());
    }
    receipt.latest_batch_id = args.batch_id;
    receipt.status = ReceiptStatus::WithdrawalIncluded as u8;
    Ok(())
}

// ---------------------------------------------------------------------------
// 7 MarkPayoutFunded
// ---------------------------------------------------------------------------

/// Accounts: `[settlement_authority(s), ledger(r), receipt(w)]`
pub fn mark_payout_funded(accounts: &[AccountInfo]) -> ProgramResult {
    let [authority, ledger_acc, receipt_acc, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    check_settlement_authority(authority, ledger_acc)?;
    check_owned_kind(receipt_acc, AccountKind::InvestorReceipt)?;

    let mut receipt_data = receipt_acc.try_borrow_mut_data()?;
    let receipt: &mut PrivateInvestorReceipt = load_mut(&mut receipt_data)?;
    if !allowed(
        receipt_status(receipt)?,
        PrivateLedgerInstruction::MarkPayoutFunded,
    ) {
        return Err(LedgerError::InvalidReceiptStatus.into());
    }
    receipt.status = ReceiptStatus::PayoutFunded as u8;
    Ok(())
}

// ---------------------------------------------------------------------------
// 8 MarkPaid
// ---------------------------------------------------------------------------

/// Accounts: `[settlement_authority(s), ledger(r), receipt(w)]`
///
/// Args share the `ConfirmPaymentArgs` shape (payment_sig_hash of the payout
/// transaction). Exactly-once: only PayoutFunded transitions, and the sig
/// hash replay guards reject a re-run.
pub fn mark_paid(accounts: &[AccountInfo], arg_data: &[u8]) -> ProgramResult {
    let args: ConfirmPaymentArgs = read_args(arg_data)?;
    let [authority, ledger_acc, receipt_acc, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    check_settlement_authority(authority, ledger_acc)?;
    check_owned_kind(receipt_acc, AccountKind::InvestorReceipt)?;

    let mut receipt_data = receipt_acc.try_borrow_mut_data()?;
    let receipt: &mut PrivateInvestorReceipt = load_mut(&mut receipt_data)?;
    if !allowed(receipt_status(receipt)?, PrivateLedgerInstruction::MarkPaid) {
        return Err(LedgerError::InvalidReceiptStatus.into());
    }
    if args.payment_sig_hash == ZERO_HASH {
        return Err(LedgerError::PaymentSigHashZero.into());
    }
    if args.payment_sig_hash == receipt.payment_sig_hash {
        return Err(LedgerError::PaymentSigHashReused.into());
    }

    receipt.pending_withdraw_shares = u128_to_le(0);
    receipt.payment_sig_hash = args.payment_sig_hash;
    // Partial withdrawal: remaining active shares keep the receipt Active.
    receipt.status = if u128_from_le(&receipt.active_shares) > 0 {
        ReceiptStatus::Active as u8
    } else {
        ReceiptStatus::Paid as u8
    };
    Ok(())
}

// ---------------------------------------------------------------------------
// 9 ExpireIntent
// ---------------------------------------------------------------------------

/// Accounts: `[intent(w)]` — permissionless crank after expires_at.
/// Rolls back nothing else: the receipt is untouched.
pub fn expire_intent(accounts: &[AccountInfo]) -> ProgramResult {
    let [intent_acc, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    check_owned_kind(intent_acc, AccountKind::DepositIntent)?;

    let mut intent_data = intent_acc.try_borrow_mut_data()?;
    let intent: &mut PrivateDepositIntent = load_mut(&mut intent_data)?;
    let now = Clock::get()?.unix_timestamp;
    if now <= intent.expires_at {
        return Err(LedgerError::IntentNotExpired.into());
    }
    if !intent_allowed(
        intent_status(intent)?,
        PrivateLedgerInstruction::ExpireIntent,
    ) {
        return Err(LedgerError::InvalidIntentStatus.into());
    }
    intent.status = IntentStatus::Expired as u8;
    Ok(())
}

// ---------------------------------------------------------------------------
// 10 SetAuditor
// ---------------------------------------------------------------------------

/// Accounts: `[settlement_authority(s), ledger(w)]`
///
/// The auditor is *read-only membership*: this program only records the key.
/// Read-access enforcement happens PER-side in production (the Private
/// Ephemeral Rollup grants the auditor state visibility); on a public
/// validator like Surfpool everything is world-readable anyway.
pub fn set_auditor(accounts: &[AccountInfo], arg_data: &[u8]) -> ProgramResult {
    let args: SetKeyArgs = read_args(arg_data)?;
    let [authority, ledger_acc, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    check_settlement_authority(authority, ledger_acc)?;

    let mut data = ledger_acc.try_borrow_mut_data()?;
    let cfg: &mut LedgerConfig = load_mut(&mut data)?;
    cfg.auditor = args.new_key;
    Ok(())
}
