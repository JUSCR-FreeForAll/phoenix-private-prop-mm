//! Pure state-transition tables for the receipt and intent lifecycles
//! (PRD §7.7). Factored out of the processor so the full (status,
//! instruction) matrix is host-testable without accounts or a runtime.
//!
//! The processor consults these tables for every status guard; there is no
//! second copy of the rules inside the instruction handlers.

use shared_types::{IntentStatus, PrivateLedgerInstruction, ReceiptStatus};

/// May `ix` act on a receipt currently in state `from`?
///
/// For instructions that never touch a receipt's state machine
/// (`InitLedger`, `ExpireIntent`, `SetAuditor`) this is `false` for every
/// status: they carry no receipt precondition and perform no receipt
/// transition.
///
/// `from == Uninitialized` + `CreateDepositIntent` covers first-touch receipt
/// creation. `PaymentConfirmed` and `Voided` are reachable only by PER-side /
/// future tooling, so nothing is allowed from them here.
pub const fn allowed(from: ReceiptStatus, ix: PrivateLedgerInstruction) -> bool {
    use PrivateLedgerInstruction as I;
    use ReceiptStatus as S;
    match ix {
        // Creates the receipt, or adds another intent to one still gathering
        // deposits.
        I::CreateDepositIntent => matches!(
            from,
            S::Uninitialized | S::PendingPayment | S::PendingEpoch
        ),
        // Intent-side transitions that require the receipt to still be in a
        // deposit-gathering state.
        I::RecordPaymentSubmitted | I::ConfirmPayment => {
            matches!(from, S::PendingPayment | S::PendingEpoch)
        }
        I::ActivateShares => matches!(from, S::PendingEpoch),
        I::RequestWithdrawal => matches!(from, S::Active),
        I::MarkWithdrawalIncluded => matches!(from, S::WithdrawalRequested),
        I::MarkPayoutFunded => matches!(from, S::WithdrawalIncluded),
        I::MarkPaid => matches!(from, S::PayoutFunded),
        I::InitLedger | I::ExpireIntent | I::SetAuditor => false,
    }
}

/// May `ix` act on an intent currently in state `from`?
///
/// `Uninitialized` + `CreateDepositIntent` is intent creation (the PDA create
/// CPI additionally fails if the account already exists — the on-chain replay
/// guard for `client_ref_id`).
pub const fn intent_allowed(from: IntentStatus, ix: PrivateLedgerInstruction) -> bool {
    use IntentStatus as S;
    use PrivateLedgerInstruction as I;
    match ix {
        I::CreateDepositIntent => matches!(from, S::Uninitialized),
        I::RecordPaymentSubmitted => matches!(from, S::Created),
        I::ConfirmPayment => matches!(from, S::PaymentSubmitted),
        I::ActivateShares => matches!(from, S::PaymentConfirmed),
        I::ExpireIntent => matches!(from, S::Created | S::PaymentSubmitted),
        I::InitLedger
        | I::RequestWithdrawal
        | I::MarkWithdrawalIncluded
        | I::MarkPayoutFunded
        | I::MarkPaid
        | I::SetAuditor => false,
    }
}
