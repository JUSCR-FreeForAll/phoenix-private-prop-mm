//! Custom error codes. Every wrong-state rejection maps to a distinct code so
//! tests (and the settlement service) can tell guard failures apart.

use pinocchio::program_error::ProgramError;

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerError {
    /// Instruction data missing, short, or unknown tag.
    InvalidInstructionData = 1,
    /// Target account already exists / ledger already initialized.
    AlreadyInitialized = 2,
    /// Account not owned by this program (or empty) where state was expected.
    UninitializedAccount = 3,
    /// Account data failed layout/kind validation.
    InvalidAccountData = 4,
    /// Account key does not match the derived PDA.
    InvalidPda = 5,
    /// A required signature is missing.
    MissingRequiredSignature = 6,
    /// Signer is not the ledger's settlement authority.
    UnauthorizedSettlementAuthority = 7,
    /// Signer is not the receipt's deposit identity.
    UnauthorizedDepositIdentity = 8,
    /// amount_e6 < MIN_DEPOSIT_E6.
    DepositTooSmall = 9,
    /// expires_at <= current unix time at intent creation.
    ExpiryInPast = 10,
    /// Receipt exists with a different deposit identity.
    ReceiptIdentityMismatch = 11,
    /// Intent's receipt_id does not match the receipt account.
    ReceiptIntentMismatch = 12,
    /// Receipt is in the wrong state for this instruction.
    InvalidReceiptStatus = 13,
    /// Intent is in the wrong state for this instruction.
    InvalidIntentStatus = 14,
    /// Intent expired; it must be cranked with ExpireIntent instead.
    IntentExpired = 15,
    /// ExpireIntent called before expires_at.
    IntentNotExpired = 16,
    /// payment_sig_hash of all zeros is not a valid settlement proof.
    PaymentSigHashZero = 17,
    /// payment_sig_hash equals the one already recorded (replay).
    PaymentSigHashReused = 18,
    /// batch_id must be strictly greater than the receipt's latest_batch_id.
    BatchIdNotMonotonic = 19,
    /// Withdrawal requested before unlock_epoch.
    ReceiptLocked = 20,
    /// Zero shares requested.
    ZeroShares = 21,
    /// Requested shares exceed active_shares.
    InsufficientShares = 22,
    /// Checked arithmetic overflow.
    MathOverflow = 23,
}

impl From<LedgerError> for ProgramError {
    fn from(e: LedgerError) -> Self {
        ProgramError::Custom(e as u32)
    }
}
