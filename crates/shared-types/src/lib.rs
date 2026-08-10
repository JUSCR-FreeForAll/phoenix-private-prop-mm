//! Wire formats and account layouts shared between the on-chain programs
//! (`prop-vault`, `private-ledger`), the off-chain services, and the tests.
//!
//! Everything here is `no_std`, `repr(C)`, and `bytemuck::Pod` so the exact
//! same byte layout is read on-chain (pinocchio) and off-chain (RPC).
//!
//! Layout rules:
//! - No `u128` fields in POD structs: Solana account data is only guaranteed
//!   8-byte aligned, so 128-bit values are stored as `[u8; 16]` little-endian
//!   and accessed through [`u128_from_le`] / [`u128_to_le`].
//! - All structs are padded explicitly; `Pod` derive rejects implicit padding.
//! - Enums are stored as raw `u8` fields with fallible typed accessors.

#![no_std]
#![allow(clippy::missing_errors_doc)]

use bytemuck::{Pod, Zeroable};

pub type Pubkey = [u8; 32];
pub type U128Le = [u8; 16];

#[inline]
pub fn u128_from_le(v: &U128Le) -> u128 {
    u128::from_le_bytes(*v)
}

#[inline]
pub fn u128_to_le(v: u128) -> U128Le {
    v.to_le_bytes()
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Share amounts are integers scaled by this (1 share == 1e6 raw units).
pub const SHARE_SCALE: u64 = 1_000_000;
// NOTE: the ERC-4626-style virtual share/asset offsets live in `vault-math`
// (single source of truth); they are deliberately not duplicated here.
/// Minimum deposit (1 USDC) and minimum initial seed (100 USDC).
pub const MIN_DEPOSIT_E6: u64 = 1_000_000;
pub const MIN_INITIAL_SEED_E6: u64 = 100_000_000;

pub const BPS_DENOM: u64 = 10_000;

// PDA seeds (prop-vault program).
pub const SEED_CONFIG: &[u8] = b"config";
pub const SEED_VAULT_AUTHORITY: &[u8] = b"vault_authority";
pub const SEED_EXECUTION_AUTHORITY: &[u8] = b"execution_authority";
pub const SEED_EPOCH: &[u8] = b"epoch";
pub const SEED_BATCH: &[u8] = b"batch";

// PDA seeds (private-ledger program). Seeds never contain a depositor's
// primary wallet: receipts key off the fresh `deposit_identity` only.
pub const SEED_LEDGER: &[u8] = b"ledger";
pub const SEED_RECEIPT: &[u8] = b"receipt";
pub const SEED_INTENT: &[u8] = b"intent";

// ---------------------------------------------------------------------------
// Enums (stored as u8)
// ---------------------------------------------------------------------------

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountKind {
    Uninitialized = 0,
    VaultConfig = 1,
    EpochState = 2,
    SettlementBatch = 3,
    LedgerConfig = 4,
    InvestorReceipt = 5,
    DepositIntent = 6,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultState {
    Uninitialized = 0,
    Active = 1,
    /// Quoting allowed only in widened/defensive form.
    Wide = 2,
    /// Only inventory-reducing actions permitted.
    ReduceOnly = 3,
    /// All quoting stopped; only cancel + guardian actions.
    Halted = 4,
    Paused = 5,
    EmergencyUnwind = 6,
}

impl VaultState {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Uninitialized,
            1 => Self::Active,
            2 => Self::Wide,
            3 => Self::ReduceOnly,
            4 => Self::Halted,
            5 => Self::Paused,
            6 => Self::EmergencyUnwind,
            _ => return None,
        })
    }

    /// May the vault accept a risk-increasing quote in this state?
    pub fn allows_risk_increase(self) -> bool {
        matches!(self, Self::Active | Self::Wide)
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrategyMode {
    Normal = 0,
    Wide = 1,
    OneSidedBid = 2,
    OneSidedAsk = 3,
    ReduceOnly = 4,
    Halted = 5,
}

impl StrategyMode {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Normal,
            1 => Self::Wide,
            2 => Self::OneSidedBid,
            3 => Self::OneSidedAsk,
            4 => Self::ReduceOnly,
            5 => Self::Halted,
            _ => return None,
        })
    }
}

/// Which sides a [`QuoteProposal`] asks the vault to post.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteMode {
    BothSides = 0,
    BidOnly = 1,
    AskOnly = 2,
    /// Cancel resting quotes, post nothing.
    CancelOnly = 3,
}

impl QuoteMode {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::BothSides,
            1 => Self::BidOnly,
            2 => Self::AskOnly,
            3 => Self::CancelOnly,
            _ => return None,
        })
    }

    pub fn wants_bid(self) -> bool {
        matches!(self, Self::BothSides | Self::BidOnly)
    }

    pub fn wants_ask(self) -> bool {
        matches!(self, Self::BothSides | Self::AskOnly)
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpochStatus {
    Uninitialized = 0,
    Open = 1,
    /// NAV synced, awaiting settlement batches.
    Closing = 2,
    Closed = 3,
}

impl EpochStatus {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Uninitialized,
            1 => Self::Open,
            2 => Self::Closing,
            3 => Self::Closed,
            _ => return None,
        })
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettlementKind {
    Deposit = 0,
    Withdrawal = 1,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettlementStatus {
    Uninitialized = 0,
    Pending = 1,
    Settled = 2,
    Voided = 3,
}

impl SettlementStatus {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Uninitialized,
            1 => Self::Pending,
            2 => Self::Settled,
            3 => Self::Voided,
            _ => return None,
        })
    }
}

/// Private receipt lifecycle (PRD §7.7).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptStatus {
    Uninitialized = 0,
    PendingPayment = 1,
    PaymentConfirmed = 2,
    PendingEpoch = 3,
    Active = 4,
    WithdrawalRequested = 5,
    WithdrawalIncluded = 6,
    PayoutFunded = 7,
    Paid = 8,
    Voided = 9,
}

impl ReceiptStatus {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Uninitialized,
            1 => Self::PendingPayment,
            2 => Self::PaymentConfirmed,
            3 => Self::PendingEpoch,
            4 => Self::Active,
            5 => Self::WithdrawalRequested,
            6 => Self::WithdrawalIncluded,
            7 => Self::PayoutFunded,
            8 => Self::Paid,
            9 => Self::Voided,
            _ => return None,
        })
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntentStatus {
    Uninitialized = 0,
    Created = 1,
    PaymentSubmitted = 2,
    PaymentConfirmed = 3,
    Consumed = 4,
    Expired = 5,
}

impl IntentStatus {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Uninitialized,
            1 => Self::Created,
            2 => Self::PaymentSubmitted,
            3 => Self::PaymentConfirmed,
            4 => Self::Consumed,
            5 => Self::Expired,
            _ => return None,
        })
    }
}

// Halt flag bits in `VaultConfig::halt_flags`.
pub const HALT_STALE_ORACLE: u64 = 1 << 0;
pub const HALT_INVENTORY_BREACH: u64 = 1 << 1;
pub const HALT_MARGIN: u64 = 1 << 2;
pub const HALT_DRAWDOWN: u64 = 1 << 3;
pub const HALT_GUARDIAN: u64 = 1 << 4;
pub const HALT_SETTLEMENT_MISMATCH: u64 = 1 << 5;
pub const HALT_TX_FAILURE_BURST: u64 = 1 << 6;

// ---------------------------------------------------------------------------
// Risk configuration (PRD §6.2)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct RiskConfig {
    pub max_oracle_age_slots: u64,
    pub max_oracle_confidence_bps: u16,
    pub max_quote_deviation_bps: u16,
    pub max_net_inventory_bps_nav: u16,
    pub max_gross_notional_bps_nav: u16,
    pub max_order_notional_bps_nav: u16,
    pub min_idle_liquidity_bps_nav: u16,
    pub min_margin_buffer_bps: u16,
    pub max_epoch_drawdown_bps: u16,
    pub max_withdrawal_bps_per_epoch: u16,
    pub max_quote_age_slots: u16,
    pub min_lock_epochs: u16,
    pub _pad: [u8; 2],
}

impl RiskConfig {
    pub const LEN: usize = core::mem::size_of::<Self>();

    /// Conservative research defaults (PRD §9.10).
    pub fn research_defaults() -> Self {
        Self {
            max_oracle_age_slots: 25,
            max_oracle_confidence_bps: 50,
            max_quote_deviation_bps: 100,
            max_net_inventory_bps_nav: 2_500,
            max_gross_notional_bps_nav: 10_000,
            max_order_notional_bps_nav: 100,
            min_idle_liquidity_bps_nav: 1_000,
            min_margin_buffer_bps: 2_000,
            max_epoch_drawdown_bps: 500,
            max_withdrawal_bps_per_epoch: 2_000,
            max_quote_age_slots: 150,
            min_lock_epochs: 1,
            _pad: [0; 2],
        }
    }

    pub fn validate(&self) -> bool {
        self.max_oracle_age_slots > 0
            && self.max_quote_deviation_bps > 0
            && u64::from(self.max_net_inventory_bps_nav) <= BPS_DENOM
            && u64::from(self.max_order_notional_bps_nav) <= BPS_DENOM
            && u64::from(self.min_idle_liquidity_bps_nav) <= BPS_DENOM
            && u64::from(self.max_epoch_drawdown_bps) <= BPS_DENOM
            && u64::from(self.max_withdrawal_bps_per_epoch) <= BPS_DENOM
            && self.max_quote_age_slots > 0
    }
}

// ---------------------------------------------------------------------------
// prop-vault account layouts
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct VaultConfig {
    pub kind: u8,
    pub version: u8,
    pub state: u8,
    pub strategy_mode: u8,
    pub config_bump: u8,
    pub vault_authority_bump: u8,
    pub execution_authority_bump: u8,
    pub portfolio_index: u8,
    pub subaccount_index: u8,
    pub _pad0: [u8; 7],

    pub admin: Pubkey,
    pub guardian: Pubkey,
    pub strategy_signer: Pubkey,
    pub settlement_signer: Pubkey,
    pub usdc_mint: Pubkey,
    pub usdc_vault: Pubkey,
    pub phoenix_program: Pubkey,
    pub ember_program: Pubkey,
    pub hawkeye_program: Pubkey,
    pub phoenix_market: Pubkey,
    pub phoenix_trader: Pubkey,
    pub doppler_program: Pubkey,
    pub doppler_feed: Pubkey,
    /// Only allowed destination for emergency unwind funds (PRD §15.1).
    pub recovery_vault: Pubkey,

    pub share_scale: u64,
    pub current_epoch: u64,
    /// Monotonic anti-replay for strategy proposals.
    pub last_proposal_sequence: u64,
    pub last_consumed_oracle_sequence: u64,
    pub last_quote_slot: u64,
    pub halt_flags: u64,

    pub total_shares: U128Le,
    pub epoch_opening_nav_e6: U128Le,
    /// Latest synced NAV (set by `sync_nav`, frozen at epoch close).
    pub last_nav_e6: U128Le,
    pub last_nav_slot: u64,
    /// Cumulative USDC settled for withdrawals in the current epoch.
    pub epoch_withdrawn_e6: u64,

    pub risk: RiskConfig,
    /// e6 value of one Phoenix quote lot (converts Hawkeye quote-lot figures
    /// to USDC e6). Set at init, validated in Surfpool against market params.
    pub quote_lot_size_e6: u64,
    /// Base lots per one base unit at the configured market (notional calc).
    pub lot_notional_divisor: u64,
    pub reserved: [u8; 48],
}

impl VaultConfig {
    pub const LEN: usize = core::mem::size_of::<Self>();
    pub const VERSION: u8 = 1;
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct EpochState {
    pub kind: u8,
    pub version: u8,
    pub status: u8,
    pub _pad0: [u8; 5],

    pub epoch: u64,
    pub start_slot: u64,
    pub end_slot: u64,

    pub opening_nav_e6: U128Le,
    pub closing_nav_e6: U128Le,
    pub opening_total_shares: U128Le,
    pub closing_total_shares: U128Le,

    pub pending_deposits_e6: u64,
    pub _pad1: [u8; 8],
    pub pending_withdraw_shares: U128Le,

    pub deposit_root: [u8; 32],
    pub withdrawal_root: [u8; 32],
    pub reserved: [u8; 32],
}

impl EpochState {
    pub const LEN: usize = core::mem::size_of::<Self>();
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct SettlementBatch {
    pub kind: u8,
    pub version: u8,
    /// [`SettlementKind`]
    pub batch_kind: u8,
    /// [`SettlementStatus`]
    pub status: u8,
    pub _pad0: [u8; 4],

    pub epoch: u64,
    pub batch_id: u64,
    pub amount_e6: u64,
    pub shares: U128Le,

    pub receipt_root: [u8; 32],
    pub intake_or_payout_account: Pubkey,
    /// sha256 of the settlement payment signature — single-use replay guard.
    pub settled_signature_hash: [u8; 32],
    pub reserved: [u8; 16],
}

impl SettlementBatch {
    pub const LEN: usize = core::mem::size_of::<Self>();
}

// ---------------------------------------------------------------------------
// private-ledger account layouts (PRD §7.1)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct LedgerConfig {
    pub kind: u8,
    pub version: u8,
    pub bump: u8,
    pub _pad0: [u8; 5],
    pub settlement_authority: Pubkey,
    /// Read-only membership; may be all-zeros for "none".
    pub auditor: Pubkey,
    pub vault_config: Pubkey,
    pub next_batch_id: u64,
    pub reserved: [u8; 32],
}

impl LedgerConfig {
    pub const LEN: usize = core::mem::size_of::<Self>();
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct PrivateInvestorReceipt {
    pub kind: u8,
    pub version: u8,
    /// [`ReceiptStatus`]
    pub status: u8,
    pub _pad0: [u8; 5],

    pub receipt_id: [u8; 32],
    /// Fresh browser-generated key — never the primary funding wallet.
    pub deposit_identity: Pubkey,

    pub active_shares: U128Le,
    pub pending_withdraw_shares: U128Le,
    pub pending_deposit_e6: u64,

    pub activation_epoch: u64,
    pub unlock_epoch: u64,
    pub latest_batch_id: u64,
    pub withdrawal_request_epoch: u64,
    /// sha256 of the settled private payment signature (replay guard).
    pub payment_sig_hash: [u8; 32],
    pub reserved: [u8; 24],
}

impl PrivateInvestorReceipt {
    pub const LEN: usize = core::mem::size_of::<Self>();
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct PrivateDepositIntent {
    pub kind: u8,
    pub version: u8,
    /// [`IntentStatus`]
    pub status: u8,
    pub _pad0: [u8; 5],

    pub receipt_id: [u8; 32],
    pub client_ref_id: u64,
    pub amount_e6: u64,
    pub selected_lock_epochs: u16,
    pub _pad1: [u8; 6],
    pub target_batch_id: u64,
    pub expires_at: i64,
    pub reserved: [u8; 16],
}

impl PrivateDepositIntent {
    pub const LEN: usize = core::mem::size_of::<Self>();
}

// ---------------------------------------------------------------------------
// Quote proposal (PRD §5.3)
// ---------------------------------------------------------------------------

/// The only thing the private strategy reveals to the chain. Authenticated by
/// the strategy signer co-signing the transaction that carries it; replay is
/// blocked by `sequence` (strictly increasing) and `valid_until_slot`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct QuoteProposal {
    pub market: Pubkey,
    pub sequence: u64,
    pub valid_until_slot: u64,
    pub bid_price_ticks: u64,
    pub bid_base_lots: u64,
    pub ask_price_ticks: u64,
    pub ask_base_lots: u64,
    pub oracle_sequence: u64,
    /// [`QuoteMode`]
    pub mode: u8,
    pub _pad0: [u8; 7],
    /// Hash of private strategy state — audit trail, not a validity proof.
    pub state_hash: [u8; 32],
}

impl QuoteProposal {
    pub const LEN: usize = core::mem::size_of::<Self>();
}

// ---------------------------------------------------------------------------
// prop-vault instruction data
// ---------------------------------------------------------------------------

/// First byte of instruction data selects the instruction.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropVaultInstruction {
    InitializeVault = 0,
    SetStrategySigner = 1,
    SetSettlementSigner = 2,
    SetRiskConfig = 3,
    RotateGuardian = 4,
    Pause = 5,
    Resume = 6,
    BeginEmergencyUnwind = 7,
    OpenEpoch = 8,
    CreateDepositBatch = 9,
    SettleDepositBatch = 10,
    CreateWithdrawalBatch = 11,
    SettleWithdrawalBatch = 12,
    SyncNav = 13,
    CloseEpoch = 14,
    RegisterPhoenixTrader = 15,
    SetPhoenixPositionAuthority = 16,
    DepositToPhoenix = 17,
    WithdrawFromPhoenix = 18,
    ReplaceQuotePair = 19,
    CancelAll = 20,
    PlaceReduceOnlyOrder = 21,
    AcknowledgeFillState = 22,
}

impl PropVaultInstruction {
    pub fn from_u8(v: u8) -> Option<Self> {
        if v <= 22 {
            // SAFETY: contiguous discriminants 0..=22 checked above.
            Some(unsafe { core::mem::transmute::<u8, Self>(v) })
        } else {
            None
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct InitializeVaultArgs {
    pub risk: RiskConfig,
    pub share_scale: u64,
    pub quote_lot_size_e6: u64,
    pub lot_notional_divisor: u64,
    pub portfolio_index: u8,
    pub subaccount_index: u8,
    pub _pad: [u8; 6],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct SetKeyArgs {
    pub new_key: Pubkey,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct OpenEpochArgs {
    pub epoch: u64,
    pub end_slot: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct CreateBatchArgs {
    pub epoch: u64,
    pub batch_id: u64,
    pub amount_e6: u64,
    /// For withdrawal batches: total shares to burn. Zero for deposits.
    pub shares: U128Le,
    pub receipt_root: [u8; 32],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct SettleBatchArgs {
    pub epoch: u64,
    pub batch_id: u64,
    /// sha256 of the private payment signature backing this settlement.
    pub settled_signature_hash: [u8; 32],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct SyncNavArgs {
    /// Keeper-reported Phoenix effective equity (e6, may be negative).
    pub phoenix_equity_e6: i64,
    /// Haircut applied to positive unrealized PnL, bps.
    pub positive_pnl_haircut_bps: u16,
    pub _pad: [u8; 6],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct MovePhoenixFundsArgs {
    pub amount_e6: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct PlaceReduceOnlyArgs {
    pub price_ticks: u64,
    pub base_lots: u64,
    /// 0 = bid (reduce short), 1 = ask (reduce long).
    pub side: u8,
    pub _pad: [u8; 7],
}

// ---------------------------------------------------------------------------
// private-ledger instruction data
// ---------------------------------------------------------------------------

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivateLedgerInstruction {
    InitLedger = 0,
    CreateDepositIntent = 1,
    RecordPaymentSubmitted = 2,
    ConfirmPayment = 3,
    ActivateShares = 4,
    RequestWithdrawal = 5,
    MarkWithdrawalIncluded = 6,
    MarkPayoutFunded = 7,
    MarkPaid = 8,
    ExpireIntent = 9,
    SetAuditor = 10,
}

impl PrivateLedgerInstruction {
    pub fn from_u8(v: u8) -> Option<Self> {
        if v <= 10 {
            // SAFETY: contiguous discriminants 0..=10 checked above.
            Some(unsafe { core::mem::transmute::<u8, Self>(v) })
        } else {
            None
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct CreateDepositIntentArgs {
    pub receipt_id: [u8; 32],
    pub client_ref_id: u64,
    pub amount_e6: u64,
    pub selected_lock_epochs: u16,
    pub _pad: [u8; 6],
    pub target_batch_id: u64,
    pub expires_at: i64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct ConfirmPaymentArgs {
    pub payment_sig_hash: [u8; 32],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct ActivateSharesArgs {
    pub batch_id: u64,
    pub activation_epoch: u64,
    pub shares: U128Le,
    pub min_lock_epochs: u16,
    pub _pad: [u8; 6],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct RequestWithdrawalArgs {
    pub shares: U128Le,
    pub current_epoch: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct MarkWithdrawalIncludedArgs {
    pub batch_id: u64,
    pub root: [u8; 32],
}

// ---------------------------------------------------------------------------
// Size assertions — layout is a cross-boundary contract.
// ---------------------------------------------------------------------------

const _: () = {
    assert!(RiskConfig::LEN == 32);
    assert!(QuoteProposal::LEN == 128);
    assert!(VaultConfig::LEN.is_multiple_of(8));
    assert!(EpochState::LEN.is_multiple_of(8));
    assert!(SettlementBatch::LEN.is_multiple_of(8));
    assert!(PrivateInvestorReceipt::LEN.is_multiple_of(8));
    assert!(PrivateDepositIntent::LEN.is_multiple_of(8));
    assert!(LedgerConfig::LEN.is_multiple_of(8));
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pod_roundtrip() {
        let mut cfg = VaultConfig::zeroed();
        cfg.kind = AccountKind::VaultConfig as u8;
        cfg.total_shares = u128_to_le(123_456_789_012_345_678_901u128);
        let bytes = bytemuck::bytes_of(&cfg);
        let back: &VaultConfig = bytemuck::from_bytes(bytes);
        assert_eq!(
            u128_from_le(&back.total_shares),
            123_456_789_012_345_678_901u128
        );
    }

    #[test]
    fn instruction_tags_roundtrip() {
        for v in 0..=22u8 {
            assert_eq!(PropVaultInstruction::from_u8(v).unwrap() as u8, v);
        }
        assert!(PropVaultInstruction::from_u8(23).is_none());
        for v in 0..=10u8 {
            assert_eq!(PrivateLedgerInstruction::from_u8(v).unwrap() as u8, v);
        }
        assert!(PrivateLedgerInstruction::from_u8(11).is_none());
    }
}
