//! Host-side unit tests: exhaustive state-transition tables, PDA seed layout
//! and derivation, and instruction-argument parsing round-trips.
//!
//! A full runtime walk (intent -> ... -> Active -> ... -> Paid against real
//! accounts) belongs to the Surfpool integration suite; here the transition
//! logic is exercised exhaustively through the same pure tables the processor
//! consults.

use bytemuck::{bytes_of, Zeroable};
use private_ledger::{
    error::LedgerError,
    pda, read_args,
    transition::{allowed, intent_allowed},
};
use shared_types::{
    u128_to_le, ActivateSharesArgs, ConfirmPaymentArgs, CreateDepositIntentArgs, IntentStatus,
    LedgerConfig, MarkWithdrawalIncludedArgs, PrivateDepositIntent, PrivateInvestorReceipt,
    PrivateLedgerInstruction, ReceiptStatus, RequestWithdrawalArgs, SetKeyArgs,
};
use solana_pubkey::Pubkey;

const ALL_RECEIPT_STATUSES: [ReceiptStatus; 10] = [
    ReceiptStatus::Uninitialized,
    ReceiptStatus::PendingPayment,
    ReceiptStatus::PaymentConfirmed,
    ReceiptStatus::PendingEpoch,
    ReceiptStatus::Active,
    ReceiptStatus::WithdrawalRequested,
    ReceiptStatus::WithdrawalIncluded,
    ReceiptStatus::PayoutFunded,
    ReceiptStatus::Paid,
    ReceiptStatus::Voided,
];

const ALL_INTENT_STATUSES: [IntentStatus; 6] = [
    IntentStatus::Uninitialized,
    IntentStatus::Created,
    IntentStatus::PaymentSubmitted,
    IntentStatus::PaymentConfirmed,
    IntentStatus::Consumed,
    IntentStatus::Expired,
];

const ALL_INSTRUCTIONS: [PrivateLedgerInstruction; 11] = [
    PrivateLedgerInstruction::InitLedger,
    PrivateLedgerInstruction::CreateDepositIntent,
    PrivateLedgerInstruction::RecordPaymentSubmitted,
    PrivateLedgerInstruction::ConfirmPayment,
    PrivateLedgerInstruction::ActivateShares,
    PrivateLedgerInstruction::RequestWithdrawal,
    PrivateLedgerInstruction::MarkWithdrawalIncluded,
    PrivateLedgerInstruction::MarkPayoutFunded,
    PrivateLedgerInstruction::MarkPaid,
    PrivateLedgerInstruction::ExpireIntent,
    PrivateLedgerInstruction::SetAuditor,
];

// ---------------------------------------------------------------------------
// Transition tables — every (status, instruction) pair asserted
// ---------------------------------------------------------------------------

/// The complete set of permitted receipt (status, instruction) pairs.
const RECEIPT_ALLOWED: &[(ReceiptStatus, PrivateLedgerInstruction)] = &[
    (
        ReceiptStatus::Uninitialized,
        PrivateLedgerInstruction::CreateDepositIntent,
    ),
    (
        ReceiptStatus::PendingPayment,
        PrivateLedgerInstruction::CreateDepositIntent,
    ),
    (
        ReceiptStatus::PendingPayment,
        PrivateLedgerInstruction::RecordPaymentSubmitted,
    ),
    (
        ReceiptStatus::PendingPayment,
        PrivateLedgerInstruction::ConfirmPayment,
    ),
    (
        ReceiptStatus::PendingEpoch,
        PrivateLedgerInstruction::CreateDepositIntent,
    ),
    (
        ReceiptStatus::PendingEpoch,
        PrivateLedgerInstruction::RecordPaymentSubmitted,
    ),
    (
        ReceiptStatus::PendingEpoch,
        PrivateLedgerInstruction::ConfirmPayment,
    ),
    (
        ReceiptStatus::PendingEpoch,
        PrivateLedgerInstruction::ActivateShares,
    ),
    (
        ReceiptStatus::Active,
        PrivateLedgerInstruction::RequestWithdrawal,
    ),
    (
        ReceiptStatus::WithdrawalRequested,
        PrivateLedgerInstruction::MarkWithdrawalIncluded,
    ),
    (
        ReceiptStatus::WithdrawalIncluded,
        PrivateLedgerInstruction::MarkPayoutFunded,
    ),
    (
        ReceiptStatus::PayoutFunded,
        PrivateLedgerInstruction::MarkPaid,
    ),
];

#[test]
fn receipt_transition_table_exhaustive() {
    let mut checked = 0usize;
    for &status in &ALL_RECEIPT_STATUSES {
        for &ix in &ALL_INSTRUCTIONS {
            let expected = RECEIPT_ALLOWED.contains(&(status, ix));
            assert_eq!(
                allowed(status, ix),
                expected,
                "allowed({status:?}, {ix:?}) should be {expected}"
            );
            checked += 1;
        }
    }
    assert_eq!(
        checked,
        10 * 11,
        "must cover every (status, instruction) pair"
    );
}

/// The complete set of permitted intent (status, instruction) pairs.
const INTENT_ALLOWED: &[(IntentStatus, PrivateLedgerInstruction)] = &[
    (
        IntentStatus::Uninitialized,
        PrivateLedgerInstruction::CreateDepositIntent,
    ),
    (
        IntentStatus::Created,
        PrivateLedgerInstruction::RecordPaymentSubmitted,
    ),
    (
        IntentStatus::Created,
        PrivateLedgerInstruction::ExpireIntent,
    ),
    (
        IntentStatus::PaymentSubmitted,
        PrivateLedgerInstruction::ConfirmPayment,
    ),
    (
        IntentStatus::PaymentSubmitted,
        PrivateLedgerInstruction::ExpireIntent,
    ),
    (
        IntentStatus::PaymentConfirmed,
        PrivateLedgerInstruction::ActivateShares,
    ),
];

#[test]
fn intent_transition_table_exhaustive() {
    let mut checked = 0usize;
    for &status in &ALL_INTENT_STATUSES {
        for &ix in &ALL_INSTRUCTIONS {
            let expected = INTENT_ALLOWED.contains(&(status, ix));
            assert_eq!(
                intent_allowed(status, ix),
                expected,
                "intent_allowed({status:?}, {ix:?}) should be {expected}"
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 6 * 11);
}

/// Canonical lifecycle: every hop of the happy path is permitted by the
/// tables, and terminal states admit nothing.
#[test]
fn happy_path_walk_is_permitted() {
    use PrivateLedgerInstruction as I;
    use ReceiptStatus as S;
    let walk = [
        (S::Uninitialized, I::CreateDepositIntent, S::PendingPayment),
        (
            S::PendingPayment,
            I::RecordPaymentSubmitted,
            S::PendingPayment,
        ),
        (S::PendingPayment, I::ConfirmPayment, S::PendingEpoch),
        (S::PendingEpoch, I::ActivateShares, S::Active),
        (S::Active, I::RequestWithdrawal, S::WithdrawalRequested),
        (
            S::WithdrawalRequested,
            I::MarkWithdrawalIncluded,
            S::WithdrawalIncluded,
        ),
        (S::WithdrawalIncluded, I::MarkPayoutFunded, S::PayoutFunded),
        (S::PayoutFunded, I::MarkPaid, S::Paid),
    ];
    for (from, ix, _to) in walk {
        assert!(
            allowed(from, ix),
            "happy path blocked at ({from:?}, {ix:?})"
        );
    }
    // Terminal: nothing may act on Paid or Voided.
    for &ix in &ALL_INSTRUCTIONS {
        assert!(!allowed(S::Paid, ix));
        assert!(!allowed(S::Voided, ix));
    }
    // Early withdrawal is enforced by an epoch guard, not the table; but a
    // receipt that never activated must not be withdrawable at all.
    assert!(!allowed(S::PendingEpoch, I::RequestWithdrawal));
    assert!(!allowed(S::PendingPayment, I::RequestWithdrawal));
}

// ---------------------------------------------------------------------------
// PDA derivations
// ---------------------------------------------------------------------------

fn program_id() -> Pubkey {
    Pubkey::new_from_array(private_ledger::ID)
}

#[test]
fn program_id_matches_declared_base58() {
    assert_eq!(
        program_id().to_string(),
        "5yzn86FmDn7f3RtMrf4LxT3ok4E8GysPKS4ne9DagsgQ"
    );
}

#[test]
fn seed_layouts_match_frozen_contract() {
    let receipt_id = [7u8; 32];
    let client_ref: u64 = 0x0102_0304_0506_0708;
    let client_ref_le = client_ref.to_le_bytes();

    assert_eq!(pda::ledger_seeds(), [b"ledger".as_ref()]);
    assert_eq!(
        pda::receipt_seeds(&receipt_id),
        [b"receipt".as_ref(), receipt_id.as_ref()]
    );
    assert_eq!(
        pda::intent_seeds(&receipt_id, &client_ref_le),
        [
            b"intent".as_ref(),
            receipt_id.as_ref(),
            [8u8, 7, 6, 5, 4, 3, 2, 1].as_ref() // little-endian
        ]
    );
}

#[test]
fn pda_derivations_are_deterministic_and_distinct() {
    let pid = program_id();
    let receipt_a = [1u8; 32];
    let receipt_b = [2u8; 32];

    let (ledger, _) = Pubkey::find_program_address(&pda::ledger_seeds(), &pid);
    let (ledger2, _) = Pubkey::find_program_address(&pda::ledger_seeds(), &pid);
    assert_eq!(ledger, ledger2, "ledger PDA must be deterministic");

    let (ra, _) = Pubkey::find_program_address(&pda::receipt_seeds(&receipt_a), &pid);
    let (rb, _) = Pubkey::find_program_address(&pda::receipt_seeds(&receipt_b), &pid);
    assert_ne!(ra, rb, "receipts must key off receipt_id");

    // Same receipt, different client_ref_id => different intent PDA
    // (client-side replay guard granularity).
    let le1 = 1u64.to_le_bytes();
    let le2 = 2u64.to_le_bytes();
    let (i1, _) = Pubkey::find_program_address(&pda::intent_seeds(&receipt_a, &le1), &pid);
    let (i2, _) = Pubkey::find_program_address(&pda::intent_seeds(&receipt_a, &le2), &pid);
    let (i3, _) = Pubkey::find_program_address(&pda::intent_seeds(&receipt_b, &le1), &pid);
    assert_ne!(i1, i2);
    assert_ne!(i1, i3);

    // Endianness is load-bearing: 1u64 LE differs from 1u64 BE seed bytes.
    let be1 = 1u64.to_be_bytes();
    let (i1_be, _) = Pubkey::find_program_address(&pda::intent_seeds(&receipt_a, &be1), &pid);
    assert_ne!(i1, i1_be);

    // Privacy invariant: no seed contains a wallet key — receipt seeds are
    // exactly ["receipt", receipt_id], nothing else.
    assert_eq!(pda::receipt_seeds(&receipt_a).len(), 2);
    assert_eq!(pda::intent_seeds(&receipt_a, &le1).len(), 3);
}

// ---------------------------------------------------------------------------
// Instruction argument parsing (round-trips through the real parser)
// ---------------------------------------------------------------------------

/// Simulates the on-chain path: tag byte prepended (so the payload the
/// program parses is misaligned) and stripped before parsing.
fn roundtrip<T: bytemuck::Pod>(tag: u8, args: &T) -> T {
    let mut data = vec![tag];
    data.extend_from_slice(bytes_of(args));
    read_args::<T>(&data[1..]).expect("parse must succeed")
}

#[test]
fn create_deposit_intent_args_roundtrip() {
    let mut args = CreateDepositIntentArgs::zeroed();
    args.receipt_id = [9u8; 32];
    args.client_ref_id = 42;
    args.amount_e6 = 5_000_000;
    args.selected_lock_epochs = 3;
    args.target_batch_id = 7;
    args.expires_at = 1_700_000_000;
    let back = roundtrip(PrivateLedgerInstruction::CreateDepositIntent as u8, &args);
    assert_eq!(bytes_of(&args), bytes_of(&back));
}

#[test]
fn confirm_payment_args_roundtrip() {
    let args = ConfirmPaymentArgs {
        payment_sig_hash: [0xAB; 32],
    };
    let back = roundtrip(PrivateLedgerInstruction::ConfirmPayment as u8, &args);
    assert_eq!(bytes_of(&args), bytes_of(&back));
}

#[test]
fn activate_shares_args_roundtrip() {
    let mut args = ActivateSharesArgs::zeroed();
    args.batch_id = 11;
    args.activation_epoch = 4;
    args.shares = u128_to_le(123_456_789_000_000_000_000_000u128);
    args.min_lock_epochs = 2;
    let back = roundtrip(PrivateLedgerInstruction::ActivateShares as u8, &args);
    assert_eq!(bytes_of(&args), bytes_of(&back));
}

#[test]
fn request_withdrawal_args_roundtrip() {
    let args = RequestWithdrawalArgs {
        shares: u128_to_le(55u128),
        current_epoch: 9,
    };
    let back = roundtrip(PrivateLedgerInstruction::RequestWithdrawal as u8, &args);
    assert_eq!(bytes_of(&args), bytes_of(&back));
}

#[test]
fn mark_withdrawal_included_args_roundtrip() {
    let args = MarkWithdrawalIncludedArgs {
        batch_id: 12,
        root: [0xCD; 32],
    };
    let back = roundtrip(
        PrivateLedgerInstruction::MarkWithdrawalIncluded as u8,
        &args,
    );
    assert_eq!(bytes_of(&args), bytes_of(&back));
}

#[test]
fn set_key_args_roundtrip() {
    let args = SetKeyArgs {
        new_key: [0xEF; 32],
    };
    let back = roundtrip(PrivateLedgerInstruction::SetAuditor as u8, &args);
    assert_eq!(bytes_of(&args), bytes_of(&back));
}

#[test]
fn short_args_are_rejected() {
    let full = bytes_of(&CreateDepositIntentArgs::zeroed()).to_vec();
    assert_eq!(
        read_args::<CreateDepositIntentArgs>(&full[..full.len() - 1]).unwrap_err(),
        LedgerError::InvalidInstructionData.into()
    );
    assert_eq!(
        read_args::<ConfirmPaymentArgs>(&[]).unwrap_err(),
        LedgerError::InvalidInstructionData.into()
    );
    // Trailing bytes are tolerated (forward compatibility).
    let mut extended = full.clone();
    extended.push(0xFF);
    assert!(read_args::<CreateDepositIntentArgs>(&extended).is_ok());
}

#[test]
fn account_and_arg_lengths_match_abi_doc() {
    use core::mem::size_of;
    // Account layouts (docs/reference/private-ledger-abi.md).
    assert_eq!(LedgerConfig::LEN, 144);
    assert_eq!(PrivateInvestorReceipt::LEN, 200);
    assert_eq!(PrivateDepositIntent::LEN, 96);
    // Instruction argument structs.
    assert_eq!(size_of::<CreateDepositIntentArgs>(), 72);
    assert_eq!(size_of::<ConfirmPaymentArgs>(), 32);
    assert_eq!(size_of::<ActivateSharesArgs>(), 40);
    assert_eq!(size_of::<RequestWithdrawalArgs>(), 24);
    assert_eq!(size_of::<MarkWithdrawalIncludedArgs>(), 40);
    assert_eq!(size_of::<SetKeyArgs>(), 32);
}

#[test]
fn instruction_tags_are_frozen() {
    for (i, ix) in ALL_INSTRUCTIONS.iter().enumerate() {
        assert_eq!(*ix as u8, i as u8);
        assert_eq!(PrivateLedgerInstruction::from_u8(i as u8), Some(*ix));
    }
    assert_eq!(PrivateLedgerInstruction::from_u8(11), None);
}
