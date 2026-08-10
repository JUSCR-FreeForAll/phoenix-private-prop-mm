//! NAV keeper (PRD §11.8).
//!
//! Each tick: read `VaultConfig` → read the idle USDC balance → compute the
//! keeper-side Phoenix equity by SIMULATING a Hawkeye `view_margin`
//! instruction and decoding its return data (exactly how the vault reads it
//! on-chain) → submit `SyncNav`. Any read failure or inconsistency skips the
//! tick (fail closed); `--max-failures` consecutive failures exit non-zero.

use anyhow::{bail, ensure, Context, Result};
use bytemuck::{Pod, Zeroable};
use clap::Parser;
use serde_json::json;
use sha2::{Digest, Sha256};
use solana_commitment_config::CommitmentConfig;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_message::Message;
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::RpcClient;
use solana_rpc_client_api::request::RpcRequest;
use solana_signer::Signer;
use solana_transaction::Transaction;

use shared_types::{u128_from_le, PropVaultInstruction, SyncNavArgs, VaultConfig};

// ---------------------------------------------------------------------------
// Hawkeye ViewMargin return data (rise-cpi-notes.md, 112 bytes)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct ViewMarginReturn {
    pub magic: u64,
    pub version: u16,
    pub position_count: u16,
    pub risk_state: u8,
    pub risk_tier: u8,
    pub is_liquidatable: u8,
    #[allow(clippy::pub_underscore_fields)]
    pub _padding: u8,
    pub collateral_quote_lots: i64,
    pub effective_collateral_quote_lots: i64,
    pub free_collateral_quote_lots: i64,
    pub withdrawable_collateral_quote_lots: u64,
    pub initial_margin_quote_lots: u64,
    pub maintenance_margin_quote_lots: u64,
    pub cancel_margin_quote_lots: u64,
    pub backstop_margin_quote_lots: u64,
    pub high_risk_margin_quote_lots: u64,
    pub unrealized_pnl_quote_lots: i64,
    pub discounted_unrealized_pnl_quote_lots: i64,
    pub unsettled_funding_quote_lots: i64,
}

const _: () = assert!(core::mem::size_of::<ViewMarginReturn>() == 112);

impl ViewMarginReturn {
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() == core::mem::size_of::<Self>(),
            "view_margin return: expected 112 bytes, got {}",
            bytes.len()
        );
        Ok(bytemuck::pod_read_unaligned(bytes))
    }

    /// The vault's conservative equity composition (mirrors prop-vault).
    pub fn equity_lots(&self) -> i64 {
        let composed = self
            .collateral_quote_lots
            .saturating_add(self.discounted_unrealized_pnl_quote_lots)
            .saturating_add(self.unsettled_funding_quote_lots);
        self.effective_collateral_quote_lots.min(composed)
    }
}

fn discriminant(name: &str) -> [u8; 8] {
    let d = Sha256::digest(format!("global:{name}").as_bytes());
    d[..8].try_into().unwrap()
}

// ---------------------------------------------------------------------------
// Account assembly
// ---------------------------------------------------------------------------

fn pubkey_at(data: &[u8], off: usize) -> Pubkey {
    Pubkey::new_from_array(data[off..off + 32].try_into().unwrap())
}

/// Arena groups from a header account: `num_arenas` is u16 at offset 52.
/// v0 exchanges use single-account groups; larger counts fail closed until
/// arena-key enumeration is implemented.
pub fn arena_group(header: &Pubkey, header_data: &[u8]) -> Result<Vec<Pubkey>> {
    ensure!(header_data.len() >= 54, "arena header too short");
    let n = u16::from_le_bytes(header_data[52..54].try_into().unwrap());
    ensure!(
        n == 1,
        "arena group has {n} accounts; multi-arena enumeration not implemented (fail closed)"
    );
    Ok(vec![*header])
}

struct HawkeyeAccounts {
    phoenix_global_config: Pubkey,
    perp_asset_map: Pubkey,
    gti: Vec<Pubkey>,
    atb: Vec<Pubkey>,
}

fn view_margin_ix(cfg: &VaultConfig, h: &HawkeyeAccounts) -> Instruction {
    let mut accounts = vec![
        AccountMeta::new_readonly(Pubkey::new_from_array(cfg.phoenix_program), false),
        AccountMeta::new_readonly(h.phoenix_global_config, false),
    ];
    for k in h.gti.iter().chain(h.atb.iter()) {
        accounts.push(AccountMeta::new_readonly(*k, false));
    }
    accounts.push(AccountMeta::new_readonly(h.perp_asset_map, false));
    accounts.push(AccountMeta::new_readonly(
        Pubkey::new_from_array(cfg.phoenix_trader),
        false,
    ));
    Instruction {
        program_id: Pubkey::new_from_array(cfg.hawkeye_program),
        accounts,
        data: discriminant("view_margin").to_vec(),
    }
}

fn sync_nav_ix(
    vault_program: &Pubkey,
    config: &Pubkey,
    cfg: &VaultConfig,
    settlement: &Pubkey,
    h: &HawkeyeAccounts,
    equity_e6: i64,
    haircut_bps: u16,
) -> Instruction {
    let args = SyncNavArgs {
        phoenix_equity_e6: equity_e6,
        positive_pnl_haircut_bps: haircut_bps,
        _pad: [0; 6],
    };
    let mut data = vec![PropVaultInstruction::SyncNav as u8];
    data.extend_from_slice(bytemuck::bytes_of(&args));
    let mut accounts = vec![
        AccountMeta::new_readonly(*settlement, true),
        AccountMeta::new(*config, false),
        AccountMeta::new_readonly(Pubkey::new_from_array(cfg.usdc_vault), false),
        AccountMeta::new_readonly(Pubkey::new_from_array(cfg.phoenix_program), false),
        AccountMeta::new_readonly(Pubkey::new_from_array(cfg.hawkeye_program), false),
        AccountMeta::new_readonly(h.phoenix_global_config, false),
        AccountMeta::new_readonly(h.perp_asset_map, false),
        AccountMeta::new_readonly(Pubkey::new_from_array(cfg.phoenix_trader), false),
    ];
    for k in h.gti.iter().chain(h.atb.iter()) {
        accounts.push(AccountMeta::new_readonly(*k, false));
    }
    Instruction {
        program_id: *vault_program,
        accounts,
        data,
    }
}

// ---------------------------------------------------------------------------
// Keeper loop
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(
    name = "nav-keeper",
    about = "SyncNav keeper over Hawkeye margin state"
)]
struct Cli {
    #[arg(long, default_value = "http://127.0.0.1:8899")]
    rpc_url: String,
    #[arg(long)]
    settlement_keypair: std::path::PathBuf,
    #[arg(long, default_value = "CBcZthchNws8GsQotgTQMCKeXeFS5fpZMKWq4GAfmDf3")]
    vault_program: Pubkey,
    #[arg(long, default_value_t = 5_000)]
    interval_ms: u64,
    /// Haircut applied on-chain to positive unrealized `PnL`, bps.
    #[arg(long, default_value_t = 5_000)]
    haircut_bps: u16,
    /// Equity source: `simulate` (Hawkeye view) or `flat:<e6>` (tests only).
    #[arg(long, default_value = "simulate")]
    equity_source: String,
    #[arg(long, default_value_t = 10)]
    max_failures: u32,
    /// Sync once and exit.
    #[arg(long)]
    once: bool,
}

struct Keeper {
    rpc: RpcClient,
    keypair: Keypair,
    vault_program: Pubkey,
    config_key: Pubkey,
}

impl Keeper {
    fn config(&self) -> Result<VaultConfig> {
        let data = self.rpc.get_account_data(&self.config_key)?;
        ensure!(data.len() >= VaultConfig::LEN, "config account too short");
        Ok(bytemuck::pod_read_unaligned(&data[..VaultConfig::LEN]))
    }

    fn hawkeye_accounts(&self, cfg: &VaultConfig) -> Result<HawkeyeAccounts> {
        // Phoenix global config PDA ["global"] under the phoenix program.
        let phoenix = Pubkey::new_from_array(cfg.phoenix_program);
        let global_config = Pubkey::find_program_address(&[b"global"], &phoenix).0;
        let gc = self.rpc.get_account_data(&global_config)?;
        ensure!(gc.len() >= 776, "phoenix global config too short");
        let perp_asset_map = pubkey_at(&gc, 360);
        let gti_header = pubkey_at(&gc, 392);
        let atb_header = pubkey_at(&gc, 424);
        let gti = arena_group(&gti_header, &self.rpc.get_account_data(&gti_header)?)?;
        let atb = arena_group(&atb_header, &self.rpc.get_account_data(&atb_header)?)?;
        Ok(HawkeyeAccounts {
            phoenix_global_config: global_config,
            perp_asset_map,
            gti,
            atb,
        })
    }

    /// Simulate Hawkeye `view_margin` and decode the return data.
    fn simulated_equity_e6(&self, cfg: &VaultConfig, h: &HawkeyeAccounts) -> Result<i64> {
        let ix = view_margin_ix(cfg, h);
        let payer = self.keypair.pubkey();
        let blockhash = self.rpc.get_latest_blockhash()?;
        let msg = Message::new_with_blockhash(&[ix], Some(&payer), &blockhash);
        let tx = Transaction::new(&[&self.keypair], msg, blockhash);
        let encoded = {
            let bytes = bincode_serialize(&tx)?;
            base64_encode(&bytes)
        };
        let resp: serde_json::Value = self.rpc.send(
            RpcRequest::SimulateTransaction,
            json!([encoded, {"encoding": "base64", "commitment": "confirmed"}]),
        )?;
        if !resp["err"].is_null() {
            bail!("view_margin simulation failed: {}", resp["err"]);
        }
        let data_b64 = resp["returnData"]["data"][0]
            .as_str()
            .context("no return data from view_margin simulation")?;
        let raw = base64_decode(data_b64)?;
        let vm = ViewMarginReturn::decode(&raw)?;
        // quote lots are 1e-6 USDC on the target markets => lots == e6.
        let scale = i64::try_from(cfg.quote_lot_size_e6).unwrap_or(1).max(1);
        Ok(vm.equity_lots().saturating_mul(scale))
    }

    fn tick(&self, haircut_bps: u16, equity_source: &str) -> Result<()> {
        let cfg = self.config()?;
        let trader_exists = self
            .rpc
            .get_account_with_commitment(
                &Pubkey::new_from_array(cfg.phoenix_trader),
                CommitmentConfig::confirmed(),
            )?
            .value
            .is_some();
        let h = self.hawkeye_accounts(&cfg)?;
        let equity = match equity_source {
            "simulate" => {
                if trader_exists {
                    self.simulated_equity_e6(&cfg, &h)?
                } else {
                    0
                }
            }
            other => {
                let flat = other
                    .strip_prefix("flat:")
                    .context("equity source must be `simulate` or `flat:<e6>`")?;
                flat.parse::<i64>().context("flat equity parse")?
            }
        };
        let ix = sync_nav_ix(
            &self.vault_program,
            &self.config_key,
            &cfg,
            &self.keypair.pubkey(),
            &h,
            equity,
            haircut_bps,
        );
        let blockhash = self.rpc.get_latest_blockhash()?;
        let msg = Message::new_with_blockhash(&[ix], Some(&self.keypair.pubkey()), &blockhash);
        let tx = Transaction::new(&[&self.keypair], msg, blockhash);
        let sig = self.rpc.send_and_confirm_transaction(&tx)?;
        let cfg_after = self.config()?;
        tracing::info!(
            equity_e6 = equity,
            nav_e6 = u128_from_le(&cfg_after.last_nav_e6) as u64,
            state = cfg_after.state,
            %sig,
            "nav synced"
        );
        if cfg_after.state != cfg.state {
            tracing::warn!(
                from = cfg.state,
                to = cfg_after.state,
                halt_flags = cfg_after.halt_flags,
                "VAULT STATE CHANGED AFTER SYNC (drawdown gate?)"
            );
        }
        Ok(())
    }
}

/// Manual Solana wire encoding (shortvec framing) — avoids depending on a
/// bincode helper that the granular v3 crates do not re-export.
#[allow(clippy::unnecessary_wraps)]
fn bincode_serialize(tx: &Transaction) -> Result<Vec<u8>> {
    fn shortvec(out: &mut Vec<u8>, mut n: usize) {
        loop {
            let mut b = (n & 0x7f) as u8;
            n >>= 7;
            if n != 0 {
                b |= 0x80;
            }
            out.push(b);
            if n == 0 {
                break;
            }
        }
    }
    let mut out = Vec::new();
    shortvec(&mut out, tx.signatures.len());
    for sig in &tx.signatures {
        out.extend_from_slice(sig.as_ref());
    }
    let m = &tx.message;
    out.push(m.header.num_required_signatures);
    out.push(m.header.num_readonly_signed_accounts);
    out.push(m.header.num_readonly_unsigned_accounts);
    shortvec(&mut out, m.account_keys.len());
    for k in &m.account_keys {
        out.extend_from_slice(k.as_ref());
    }
    out.extend_from_slice(m.recent_blockhash.as_ref());
    shortvec(&mut out, m.instructions.len());
    for ix in &m.instructions {
        out.push(ix.program_id_index);
        shortvec(&mut out, ix.accounts.len());
        out.extend_from_slice(&ix.accounts);
        shortvec(&mut out, ix.data.len());
        out.extend_from_slice(&ix.data);
    }
    Ok(out)
}

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(s: &str) -> Result<Vec<u8>> {
    fn val(c: u8) -> Result<u32> {
        Ok(match c {
            b'A'..=b'Z' => u32::from(c - b'A'),
            b'a'..=b'z' => u32::from(c - b'a') + 26,
            b'0'..=b'9' => u32::from(c - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => bail!("invalid base64 byte {c}"),
        })
    }
    let s = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    let raw = std::fs::read_to_string(&cli.settlement_keypair)?;
    let bytes: Vec<u8> = serde_json::from_str(&raw)?;
    let keypair = Keypair::try_from(bytes.as_slice()).context("keypair")?;
    let keeper = Keeper {
        rpc: RpcClient::new_with_commitment(cli.rpc_url.clone(), CommitmentConfig::confirmed()),
        keypair,
        vault_program: cli.vault_program,
        config_key: Pubkey::find_program_address(&[b"config"], &cli.vault_program).0,
    };

    let mut failures = 0u32;
    loop {
        match keeper.tick(cli.haircut_bps, &cli.equity_source) {
            Ok(()) => failures = 0,
            Err(e) => {
                failures += 1;
                tracing::error!(consecutive = failures, "sync tick failed: {e:#}");
                if failures >= cli.max_failures {
                    bail!("{failures} consecutive failures — exiting (fail closed)");
                }
            }
        }
        if cli.once {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(cli.interval_ms));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build the 112-byte return buffer by hand at the documented offsets.
    fn sample_return() -> Vec<u8> {
        let mut b = vec![0u8; 112];
        b[0..8].copy_from_slice(&7u64.to_le_bytes()); // magic (opaque here)
        b[8..10].copy_from_slice(&1u16.to_le_bytes()); // version
        b[10..12].copy_from_slice(&2u16.to_le_bytes()); // position_count
        b[12] = 0; // risk_state Healthy
        b[13] = 0; // risk_tier Safe
        b[16..24].copy_from_slice(&100_000_000i64.to_le_bytes()); // collateral
        b[24..32].copy_from_slice(&95_000_000i64.to_le_bytes()); // effective
        b[32..40].copy_from_slice(&40_000_000i64.to_le_bytes()); // free
        b[48..56].copy_from_slice(&55_000_000u64.to_le_bytes()); // initial margin
        b[88..96].copy_from_slice(&(-3_000_000i64).to_le_bytes()); // upnl
        b[96..104].copy_from_slice(&(-2_000_000i64).to_le_bytes()); // discounted upnl
        b[104..112].copy_from_slice(&(-1_000_000i64).to_le_bytes()); // funding
        b
    }

    #[test]
    fn decodes_documented_offsets() {
        let vm = ViewMarginReturn::decode(&sample_return()).unwrap();
        assert_eq!(vm.version, 1);
        assert_eq!(vm.position_count, 2);
        assert_eq!(vm.collateral_quote_lots, 100_000_000);
        assert_eq!(vm.effective_collateral_quote_lots, 95_000_000);
        assert_eq!(vm.initial_margin_quote_lots, 55_000_000);
        assert_eq!(vm.discounted_unrealized_pnl_quote_lots, -2_000_000);
        assert!(ViewMarginReturn::decode(&[0u8; 111]).is_err());
    }

    #[test]
    fn equity_takes_conservative_min() {
        let vm = ViewMarginReturn::decode(&sample_return()).unwrap();
        // composed = 100 - 2 - 1 = 97M; effective = 95M -> min = 95M.
        assert_eq!(vm.equity_lots(), 95_000_000);
    }

    #[test]
    fn arena_group_fails_closed_on_multi() {
        let header = Pubkey::new_unique();
        let mut data = vec![0u8; 64];
        data[52..54].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(arena_group(&header, &data).unwrap(), vec![header]);
        data[52..54].copy_from_slice(&3u16.to_le_bytes());
        assert!(arena_group(&header, &data).is_err());
    }

    #[test]
    fn base64_roundtrip() {
        for len in 0..40 {
            let data: Vec<u8> = (0..len as u8).collect();
            let enc = base64_encode(&data);
            assert_eq!(base64_decode(&enc).unwrap(), data);
        }
    }
}
