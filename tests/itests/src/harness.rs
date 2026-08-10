//! Shared per-test-file environment: boots a surfnet, installs the real
//! mainnet Phoenix programs, replays the Rise fixture bootstrap, deploys our
//! three programs, and exposes typed helpers. Also emits the acceptance
//! artifacts (`target/acceptance/itest-results.json` +
//! `target/acceptance/cu-report.json`).

use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde_json::json;
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_signer::Signer;

use crate::oracle::OracleDriver;
use crate::proposals::ProposalDriver;
use crate::rise_fixture::RiseFixture;
use crate::surfnet::{repo_root, Surfnet, TxOutcome};
use crate::vault::{self, VaultKeys};
use shared_types::{PropVaultInstruction, RiskConfig};

pub fn acceptance_dir() -> PathBuf {
    let d = repo_root().join("target/acceptance");
    std::fs::create_dir_all(&d).ok();
    d
}

fn keys_dir() -> PathBuf {
    repo_root().join("fixtures/keys")
}

pub fn load_key(name: &str) -> Keypair {
    let path = keys_dir().join(format!("{name}.json"));
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    let bytes: Vec<u8> = serde_json::from_str(&raw).expect("keypair json");
    let arr: [u8; 64] = bytes.as_slice().try_into().expect("64-byte keypair");
    Keypair::try_from(&arr[..]).expect("keypair")
}

pub struct Env {
    pub surf: Surfnet,
    pub fix: RiseFixture,
    pub payer: Keypair,
    pub admin: Keypair,
    pub guardian: Keypair,
    pub strategy: Keypair,
    pub settlement: Keypair,
    pub oracle: OracleDriver,
    pub prop: ProposalDriver,
    /// deposit/withdrawal batch id allocator (unique per env).
    next_batch_id: std::sync::atomic::AtomicU64,
}

impl Env {
    /// Full boot pipeline (PRD §14.2 Mode B).
    pub fn boot() -> Result<Env> {
        let surf = Surfnet::boot().context("surfnet boot")?;
        surf.install_mainnet_programs()
            .context("install mainnet phoenix programs")?;

        let fix = RiseFixture::load()?;
        fix.replay_bootstrap(&surf).context("fixture bootstrap")?;

        let payer = load_key("payer");
        let admin = load_key("admin");
        let guardian = load_key("guardian");
        let strategy = load_key("strategy");
        let settlement = load_key("settlement");
        let publisher = load_key("publisher");
        for k in [
            &payer,
            &admin,
            &guardian,
            &strategy,
            &settlement,
            &publisher,
        ] {
            surf.airdrop(&k.pubkey(), 500_000_000_000)?;
        }

        // Deploy OUR programs through the standard CLI path.
        let deploy = repo_root().join("programs/target/deploy");
        let payer_path = keys_dir().join("payer.json");
        for (so, key) in [
            ("prop_vault.so", "prop-vault.json"),
            ("private_ledger.so", "private-ledger.json"),
            ("mm_oracle.so", "mm-oracle.json"),
        ] {
            surf.deploy_program(&deploy.join(so), &keys_dir().join(key), &payer_path)
                .with_context(|| format!("deploy {so}"))?;
        }

        let oracle = OracleDriver::new(publisher);
        oracle.create_feed(&surf, &payer)?;

        Ok(Env {
            surf,
            fix,
            payer,
            admin,
            guardian,
            strategy,
            settlement,
            oracle,
            prop: ProposalDriver::new(),
            next_batch_id: std::sync::atomic::AtomicU64::new(1),
        })
    }

    pub fn next_batch_id(&self) -> u64 {
        self.next_batch_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Send a prop-vault instruction, recording CU usage per tag on success.
    pub fn send_pv(
        &self,
        tag: PropVaultInstruction,
        signers: &[&Keypair],
        ix: solana_instruction::Instruction,
    ) -> Result<TxOutcome> {
        let label = format!("pv:{tag:?}");
        let out = self.surf.send_ixs(&label, &self.payer, signers, &[ix])?;
        if out.is_ok() {
            record_cu(&format!("{tag:?}"), &out);
        }
        Ok(out)
    }

    /// Fresh oracle price + matching QuoteProposal + ReplaceQuotePair send.
    #[allow(clippy::too_many_arguments)]
    pub fn quote(
        &self,
        keys: &VaultKeys,
        oracle_price_e6: u64,
        bid_e6: u64,
        bid_lots: u64,
        ask_e6: u64,
        ask_lots: u64,
        mode: shared_types::QuoteMode,
    ) -> Result<TxOutcome> {
        let oracle_seq = self
            .oracle
            .push_price(&self.surf, &self.payer, oracle_price_e6)?;
        self.quote_at_oracle(keys, oracle_seq, bid_e6, bid_lots, ask_e6, ask_lots, mode)
    }

    /// Build + send a proposal against an already-pushed oracle sequence.
    #[allow(clippy::too_many_arguments)]
    pub fn quote_at_oracle(
        &self,
        keys: &VaultKeys,
        oracle_seq: u64,
        bid_e6: u64,
        bid_lots: u64,
        ask_e6: u64,
        ask_lots: u64,
        mode: shared_types::QuoteMode,
    ) -> Result<TxOutcome> {
        let slot = self.surf.slot()?;
        let p = crate::proposals::proposal(
            &keys.orderbook,
            self.prop.next_sequence(),
            slot + 100,
            bid_e6,
            bid_lots,
            ask_e6,
            ask_lots,
            oracle_seq,
            mode,
        );
        let ix = vault::replace_quote_pair(&self.surf, &self.strategy.pubkey(), keys, &p)?;
        self.send_pv(
            PropVaultInstruction::ReplaceQuotePair,
            &[&self.strategy],
            ix,
        )
    }

    /// Compute the keeper-side Phoenix equity (e6) for SyncNav via a
    /// simulated Hawkeye ViewMargin (quote lot size is 1e-6 USDC on the
    /// fixture, so lots == e6).
    pub fn keeper_equity_e6(&self, trader: &Pubkey) -> Result<i64> {
        if !self.surf.account_exists(trader) {
            return Ok(0);
        }
        let vm = vault::view_margin(&self.surf, &self.payer, trader)?;
        Ok(vm.equity_lots())
    }

    /// SyncNav with keeper equity derived from Hawkeye.
    pub fn sync_nav(&self, keys: &VaultKeys) -> Result<TxOutcome> {
        let equity = self.keeper_equity_e6(&keys.trader)?;
        let ix = vault::sync_nav(
            &self.surf,
            &self.settlement.pubkey(),
            &keys.usdc_vault,
            &keys.trader,
            equity,
            0,
        )?;
        self.send_pv(PropVaultInstruction::SyncNav, &[&self.settlement], ix)
    }

    /// Fund the vault through the deposit rail: open epoch (if requested),
    /// create + settle a deposit batch backed by minted fake USDC.
    pub fn seed_deposit(
        &self,
        keys: &VaultKeys,
        intake: &Pubkey,
        epoch: u64,
        amount_e6: u64,
    ) -> Result<u64> {
        let batch_id = self.next_batch_id();
        let ix = vault::create_batch(
            0,
            &self.settlement.pubkey(),
            epoch,
            batch_id,
            amount_e6,
            0,
            [1u8; 32],
            intake,
        );
        self.send_pv(
            PropVaultInstruction::CreateDepositBatch,
            &[&self.settlement],
            ix,
        )?
        .assert_ok();
        self.fix.mint_fake_usdc(&self.surf, intake, amount_e6)?;
        let mut hash = [0u8; 32];
        hash[..8].copy_from_slice(&batch_id.to_le_bytes());
        hash[8] = 0xB4;
        let ix = vault::settle_deposit_batch(
            &self.settlement.pubkey(),
            epoch,
            batch_id,
            hash,
            intake,
            &keys.usdc_vault,
        );
        self.send_pv(
            PropVaultInstruction::SettleDepositBatch,
            &[&self.settlement],
            ix,
        )?
        .assert_ok();
        Ok(batch_id)
    }
}

/// A fully initialized vault context (the common preamble for most groups).
pub struct VaultCtx {
    pub keys: VaultKeys,
    pub intake: Pubkey,
    pub lot_divisor: u64,
}

/// Options controlling `setup_vault`.
pub struct VaultSetup {
    pub risk: RiskConfig,
    /// Open epoch 1 + settle a seed deposit of this many e6 (0 = skip).
    pub seed_deposit_e6: u64,
    /// DepositToPhoenix this much after seeding (0 = skip).
    pub phoenix_deposit_e6: u64,
    /// Register trader + delegate execution authority + enable capabilities.
    pub wire_phoenix: bool,
}

impl Default for VaultSetup {
    fn default() -> Self {
        let mut risk = RiskConfig::research_defaults();
        // Give tests a workable per-order envelope by default (5% NAV).
        risk.max_order_notional_bps_nav = 500;
        Self {
            risk,
            seed_deposit_e6: 10_000_000_000,   // 10k USDC
            phoenix_deposit_e6: 5_000_000_000, // 5k USDC
            wire_phoenix: true,
        }
    }
}

impl Env {
    /// Initialize the vault end-to-end. Panics on any failed leg.
    pub fn setup_vault(&self, opts: &VaultSetup) -> Result<VaultCtx> {
        let vault_auth = vault::vault_authority_pda();
        let usdc_vault = self.fix.create_token_account(
            &self.surf,
            &self.fix.addresses.fake_usdc_mint,
            &vault_auth,
        )?;
        let recovery = self.fix.create_token_account(
            &self.surf,
            &self.fix.addresses.fake_usdc_mint,
            &self.admin.pubkey(),
        )?;
        let mut keys = VaultKeys::from_fixture(&self.fix, usdc_vault, recovery);
        keys.doppler_feed = self.oracle.feed;

        let market = self.fix.market("SOL");
        let ix = vault::initialize_vault(
            &self.payer.pubkey(),
            &self.admin.pubkey(),
            &self.guardian.pubkey(),
            &self.strategy.pubkey(),
            &self.settlement.pubkey(),
            &keys,
            opts.risk,
            market.lots_per_unit(),
        );
        self.send_pv(PropVaultInstruction::InitializeVault, &[&self.admin], ix)?
            .assert_ok();

        // Vault ATAs used by the Ember/Phoenix funding legs.
        for mint in [
            self.fix.addresses.fake_usdc_mint,
            self.fix.addresses.phoenix_collateral_mint,
        ] {
            let ix = spl_associated_token_account_interface::instruction::
                create_associated_token_account_idempotent(
                    &self.payer.pubkey(),
                    &vault_auth,
                    &mint,
                    &vault::SPL_TOKEN,
                );
            self.surf
                .send_ixs("create-vault-ata", &self.payer, &[], &[ix])?
                .assert_ok();
        }

        if opts.wire_phoenix {
            let ix = vault::register_phoenix_trader(&self.admin.pubkey(), &keys.trader);
            self.send_pv(
                PropVaultInstruction::RegisterPhoenixTrader,
                &[&self.admin],
                ix,
            )?
            .assert_ok();
            let ix = vault::set_phoenix_position_authority(&self.admin.pubkey(), &keys.trader);
            self.send_pv(
                PropVaultInstruction::SetPhoenixPositionAuthority,
                &[&self.admin],
                ix,
            )?
            .assert_ok();
            self.fix
                .enable_trader_capabilities(&self.surf, &keys.trader)?;
        }

        let intake = self.fix.create_token_account(
            &self.surf,
            &self.fix.addresses.fake_usdc_mint,
            &vault_auth,
        )?;

        if opts.seed_deposit_e6 > 0 {
            let slot = self.surf.slot()?;
            let ix = vault::open_epoch(&self.settlement.pubkey(), 1, slot + 100_000);
            self.send_pv(PropVaultInstruction::OpenEpoch, &[&self.settlement], ix)?
                .assert_ok();
            self.seed_deposit(&keys, &intake, 1, opts.seed_deposit_e6)?;
            self.sync_nav(&keys)?.assert_ok();
        }

        if opts.phoenix_deposit_e6 > 0 {
            let ix = vault::move_phoenix_funds(
                &self.surf,
                PropVaultInstruction::DepositToPhoenix,
                &self.settlement.pubkey(),
                &keys,
                opts.phoenix_deposit_e6,
            )?;
            self.send_pv(
                PropVaultInstruction::DepositToPhoenix,
                &[&self.settlement],
                ix,
            )?
            .assert_ok();
            self.sync_nav(&keys)?.assert_ok();
        }

        Ok(VaultCtx {
            keys,
            intake,
            lot_divisor: market.lots_per_unit(),
        })
    }
}

// ---------------------------------------------------------------------------
// Result artifacts
// ---------------------------------------------------------------------------

static RESULTS_LOCK: Mutex<()> = Mutex::new(());

/// Append one test result (JSON object per line) to itest-results.json.
pub fn record_result(group: &str, name: &str, pass: bool, note: &str, cu: Option<u64>) {
    let _g = RESULTS_LOCK.lock().unwrap();
    let path = acceptance_dir().join("itest-results.json");
    let mut line = json!({
        "group": group,
        "name": name,
        "pass": pass,
    });
    if !note.is_empty() {
        line["note"] = json!(note);
    }
    if let Some(cu) = cu {
        line["cu_used"] = json!(cu);
    }
    let mut buf = serde_json::to_string(&line).unwrap();
    buf.push('\n');
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    f.write_all(buf.as_bytes()).unwrap();
}

/// Merge one instruction's CU usage into cu-report.json.
pub fn record_cu(instruction: &str, out: &TxOutcome) {
    let Some(cu) = out.cu else { return };
    let _g = RESULTS_LOCK.lock().unwrap();
    let path = acceptance_dir().join("cu-report.json");
    let mut root: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    let entry = &root[instruction];
    // Keep the max observed CU per instruction (whole-tx, incl. ~300 CU of
    // ComputeBudget overhead).
    let prev = entry["cu_used"].as_u64().unwrap_or(0);
    if cu >= prev {
        root[instruction] = json!({"cu_used": cu, "signature": out.signature});
    }
    std::fs::write(&path, serde_json::to_string_pretty(&root).unwrap()).unwrap();
}

// ---------------------------------------------------------------------------
// Test wrapper
// ---------------------------------------------------------------------------

pub struct TestReporter;

/// Run every case in a group (even after failures), record each outcome in
/// the acceptance artifact, then fail the surrounding #[test] if any case
/// failed. This keeps the pass/fail matrix complete for the final report.
#[allow(clippy::type_complexity)]
pub fn run_group<'a>(
    group: &str,
    cases: Vec<(&'static str, Box<dyn FnOnce() -> Result<()> + 'a>)>,
) {
    let mut failures: Vec<String> = Vec::new();
    for (name, f) in cases {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        match outcome {
            Ok(Ok(())) => {
                record_result(group, name, true, "", None);
                println!("[{group}] {name}: PASS");
            }
            Ok(Err(e)) => {
                record_result(group, name, false, &format!("{e:#}"), None);
                println!("[{group}] {name}: FAIL: {e:#}");
                failures.push(name.to_string());
            }
            Err(p) => {
                let msg = p
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_string()))
                    .unwrap_or_else(|| "panic".into());
                record_result(group, name, false, &msg, None);
                println!("[{group}] {name}: FAIL (panic): {msg}");
                failures.push(name.to_string());
            }
        }
    }
    assert!(failures.is_empty(), "[{group}] failed cases: {failures:?}");
}

/// Run a test body, record its outcome in the results artifact, and re-panic
/// on failure so cargo test reports it.
pub fn test_case<F>(group: &str, name: &str, f: F)
where
    F: FnOnce() -> Result<()> + std::panic::UnwindSafe,
{
    let outcome = std::panic::catch_unwind(f);
    match outcome {
        Ok(Ok(())) => {
            record_result(group, name, true, "", None);
            println!("[{group}] {name}: PASS");
        }
        Ok(Err(e)) => {
            record_result(group, name, false, &format!("{e:#}"), None);
            panic!("[{group}] {name} failed: {e:#}");
        }
        Err(p) => {
            let msg = p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_string()))
                .unwrap_or_else(|| "panic".into());
            record_result(group, name, false, &msg, None);
            std::panic::resume_unwind(p);
        }
    }
}
