//! Surfpool integration harness for the Phoenix private prop-MM stack
//! (PRD §14 acceptance gate).
//!
//! Modules:
//! - [`surfnet`]: surfpool lifecycle, cheatcode client, tx helper.
//! - [`rise_fixture`]: deterministic Rise localnet bootstrap replay.
//! - [`oracle`]: mm-oracle feed create/update/read.
//! - [`vault`]: typed prop-vault instruction builders + account readers.
//! - [`ledger`]: private-ledger instruction builders + account readers.
//! - [`proposals`]: QuoteProposal construction helpers.
//! - [`harness`]: shared per-test-file environment + result artifacts.

pub mod harness;
pub mod ledger;
pub mod oracle;
pub mod proposals;
pub mod rise_fixture;
pub mod surfnet;
pub mod vault;

pub use harness::{Env, TestReporter};
pub use surfnet::{Surfnet, TxOutcome};
