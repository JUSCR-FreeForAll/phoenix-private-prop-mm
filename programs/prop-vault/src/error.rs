//! Program error codes. Every failure path returns a distinct
//! `ProgramError::Custom(code)` so integration tests can assert exactly which
//! check tripped. The full table is documented in
//! `docs/reference/prop-vault-abi.md`.

use pinocchio::program_error::ProgramError;

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropVaultError {
    // -- dispatch / generic -------------------------------------------------
    InvalidInstruction = 1,
    InvalidArgs = 2,
    NotEnoughAccounts = 3,
    MissingSignature = 4,
    InvalidPda = 5,
    InvalidOwner = 6,
    InvalidAccountData = 7,
    AlreadyInitialized = 8,
    ConfigMismatch = 9,
    InvalidVaultState = 10,
    UnauthorizedAdmin = 11,
    UnauthorizedGuardian = 12,
    UnauthorizedSettlementSigner = 13,
    UnauthorizedStrategySigner = 14,
    InvalidRiskConfig = 15,
    InvalidShareScale = 16,
    InvalidTokenAccount = 17,
    InvalidMint = 18,
    InvalidTokenOwner = 19,
    InvalidDopplerFeed = 20,
    InvalidSystemProgram = 21,
    InvalidTokenProgram = 22,
    InvalidPhoenixProgram = 23,
    InvalidEmberProgram = 24,
    InvalidHawkeyeProgram = 25,
    InvalidPhoenixGlobalConfig = 26,
    InvalidPhoenixAccountGroup = 27,
    InvalidTraderAccount = 28,
    InvalidMarketAccount = 29,
    MathOverflow = 30,
    ZeroAmount = 31,
    InvalidLotConfig = 32,
    InvalidEmberAccount = 33,

    // -- epoch / settlement -------------------------------------------------
    EpochSequence = 40,
    EpochNotOpen = 41,
    EpochMismatch = 42,
    BatchNotPending = 44,
    BatchMismatch = 45,
    DepositTooSmall = 46,
    InitialSeedTooSmall = 47,
    ZeroSignatureHash = 48,
    WithdrawalCapExceeded = 49,
    InsufficientVaultBalance = 50,
    InsufficientIdleLiquidity = 51,
    SharesOutOfRange = 52,
    NavTooStale = 53,
    KeeperEquityMismatch = 54,
    IntakeBalanceInsufficient = 55,
    DepositsBlocked = 56,

    // -- quoting (PRD §6.5, in check order) ----------------------------------
    QuotingNotAllowed = 60,
    SequenceNotAdvanced = 61,
    ProposalExpired = 62,
    ProposalTooLongLived = 63,
    MarketMismatch = 64,
    OracleSequenceNotAdvanced = 65,
    OracleProposalAheadOfFeed = 66,
    OracleInvalidPrice = 67,
    OracleHalted = 68,
    OracleDegraded = 69,
    OracleStale = 70,
    OracleConfidenceTooWide = 71,
    InvalidQuoteMode = 72,
    CrossedQuotes = 73,
    PriceNotTickAligned = 74,
    QuoteDeviationExceeded = 75,
    MarginAtRisk = 76,
    HaltFlagsSet = 77,

    // -- risk-engine violations (one code per RiskViolation variant) ---------
    RiskPerOrderNotional = 80,
    RiskGrossNotional = 81,
    RiskNetInventory = 82,
    RiskMarginBuffer = 83,
    RiskDrawdown = 84,
    RiskIdleLiquidity = 85,
    RiskCrossedQuote = 86,
    RiskZeroSize = 87,
    RiskPriceOutOfBand = 88,
    RiskInvalidInput = 89,

    // -- reduce-only --------------------------------------------------------
    NoInventory = 90,
    WrongReduceSide = 91,
    ReduceSizeExceedsInventory = 92,
    CoSignerRequired = 93,
}

impl From<PropVaultError> for ProgramError {
    fn from(e: PropVaultError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

impl From<doppler_types::OracleGuardError> for PropVaultError {
    fn from(e: doppler_types::OracleGuardError) -> Self {
        use doppler_types::OracleGuardError as O;
        match e {
            O::SequenceNotAdvanced => Self::OracleSequenceNotAdvanced,
            O::Stale => Self::OracleStale,
            O::ConfidenceTooWide => Self::OracleConfidenceTooWide,
            O::Halted => Self::OracleHalted,
            O::DegradedForTrading => Self::OracleDegraded,
            O::InvalidPrice => Self::OracleInvalidPrice,
            O::ProposalAheadOfFeed => Self::OracleProposalAheadOfFeed,
            O::QuoteDeviationExceeded => Self::QuoteDeviationExceeded,
        }
    }
}

impl From<risk_engine::RiskViolation> for PropVaultError {
    fn from(v: risk_engine::RiskViolation) -> Self {
        use risk_engine::RiskViolation as R;
        match v {
            R::PerOrderNotional => Self::RiskPerOrderNotional,
            R::GrossNotional => Self::RiskGrossNotional,
            R::NetInventory => Self::RiskNetInventory,
            R::MarginBuffer => Self::RiskMarginBuffer,
            R::Drawdown => Self::RiskDrawdown,
            R::IdleLiquidity => Self::RiskIdleLiquidity,
            R::CrossedQuote => Self::RiskCrossedQuote,
            R::ZeroSize => Self::RiskZeroSize,
            R::PriceOutOfBand => Self::RiskPriceOutOfBand,
            R::InvalidInput => Self::RiskInvalidInput,
        }
    }
}

impl From<vault_math::MathError> for PropVaultError {
    fn from(e: vault_math::MathError) -> Self {
        use vault_math::MathError as M;
        match e {
            M::Overflow => Self::MathOverflow,
            M::ZeroShares | M::ZeroPayout | M::InsufficientShares | M::ZeroSupply => {
                Self::SharesOutOfRange
            }
        }
    }
}
