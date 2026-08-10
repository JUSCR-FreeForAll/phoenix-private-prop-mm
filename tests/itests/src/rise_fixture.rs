//! Parse + replay `fixtures/rise/default-localnet.json` (Rise SDK localnet
//! bootstrap, copied verbatim from Ellipsis-Labs/rise-public @ 38cc64a).
//!
//! Mirrors `rust/litesvm-test/src/{fixture,context,instructions}.rs` from the
//! pinned rev: keypairs derive from `sha256("rise-sdk-localnet-v1-" + seed)`,
//! setup transactions replay one instruction per transaction in file order,
//! and the oracle/spline action templates are re-encoded with fresh values.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_signer::Signer;

use crate::surfnet::{decode_b64, repo_root, Surfnet, TxOutcome};

pub const SPL_TOKEN_ID: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";

/// Fixture oracle updates use a strictly-increasing unitless timestamp with
/// this base (mirrors litesvm-test).
pub const ORACLE_TS_BASE: u64 = 1_900_000_000;

/// Phoenix instruction discriminants (sha256("global:" ++ name)[..8]).
pub fn discriminant(name: &str) -> [u8; 8] {
    let mut h = Sha256::new();
    h.update(format!("global:{name}"));
    let d = h.finalize();
    d[..8].try_into().unwrap()
}

#[derive(Debug, Clone)]
pub struct ActorInfo {
    pub name: String,
    pub seed: String,
    pub pubkey: Pubkey,
    pub trader_account: Pubkey,
    pub fake_usdc_token_account: Pubkey,
    pub phoenix_token_account: Pubkey,
}

#[derive(Debug, Clone)]
pub struct MarketInfo {
    pub symbol: String,
    pub orderbook: Pubkey,
    pub spline: Pubkey,
    pub tick_size: u64,
    pub base_lot_decimals: u32,
}

impl MarketInfo {
    /// Base lots per 1.0 base unit.
    pub fn lots_per_unit(&self) -> u64 {
        10u64.pow(self.base_lot_decimals)
    }

    /// USDC-e6 price -> Phoenix ticks (quote lot size is 1 atom on fixture
    /// markets). Panics on inexact division: tests must pick aligned prices.
    pub fn price_e6_to_ticks(&self, price_e6: u64) -> u64 {
        let denom = self.tick_size * self.lots_per_unit();
        assert_eq!(price_e6 % denom, 0, "price {price_e6} not tick aligned");
        price_e6 / denom
    }
}

pub struct Addresses {
    pub global_config: Pubkey,
    pub log_authority: Pubkey,
    pub perp_asset_map: Pubkey,
    pub withdraw_queue: Pubkey,
    pub global_vault: Pubkey,
    pub gti_header: Pubkey,
    pub atb_header: Pubkey,
    pub ember_state: Pubkey,
    pub ember_vault: Pubkey,
    pub fake_usdc_mint: Pubkey,
    pub phoenix_collateral_mint: Pubkey,
    pub phoenix_program: Pubkey,
    pub ember_program: Pubkey,
}

pub struct RiseFixture {
    json: Value,
    /// Deterministic signers by seed name.
    pub signers: HashMap<String, Keypair>,
    pub addresses: Addresses,
    oracle_seq: std::sync::atomic::AtomicU64,
}

fn pk(s: &str) -> Pubkey {
    s.parse().expect("pubkey parse")
}

impl RiseFixture {
    pub fn fixture_path() -> PathBuf {
        repo_root().join("fixtures/rise/default-localnet.json")
    }

    pub fn load() -> Result<Self> {
        let raw = std::fs::read_to_string(Self::fixture_path())?;
        let json: Value = serde_json::from_str(&raw)?;

        let base = json["keypairBaseSeed"].as_str().unwrap().to_string();
        let mut signers = HashMap::new();
        for s in json["signers"].as_array().unwrap() {
            let seed = s["seed"].as_str().unwrap().to_string();
            let mut h = Sha256::new();
            h.update(format!("{base}-{seed}"));
            let kp = Keypair::new_from_array(h.finalize().into());
            anyhow::ensure!(
                kp.pubkey().to_string() == s["pubkey"].as_str().unwrap(),
                "derived signer {} mismatch",
                s["name"]
            );
            signers.insert(seed, kp);
        }

        let a = &json["addresses"];
        let addresses = Addresses {
            global_config: pk(a["globalConfig"].as_str().unwrap()),
            log_authority: pk(a["logAuthority"].as_str().unwrap()),
            perp_asset_map: pk(a["perpAssetMap"].as_str().unwrap()),
            withdraw_queue: pk(a["withdrawQueue"].as_str().unwrap()),
            global_vault: pk(a["globalVault"].as_str().unwrap()),
            gti_header: pk(a["globalTraderIndex"][0].as_str().unwrap()),
            atb_header: pk(a["activeTraderBuffer"][0].as_str().unwrap()),
            ember_state: pk(a["emberState"].as_str().unwrap()),
            ember_vault: pk(a["emberVault"].as_str().unwrap()),
            fake_usdc_mint: pk(json["mints"][0]["pubkey"].as_str().unwrap()),
            phoenix_collateral_mint: pk(json["mints"][1]["pubkey"].as_str().unwrap()),
            phoenix_program: pk(json["programs"]["phoenixEternal"].as_str().unwrap()),
            ember_program: pk(json["programs"]["ember"].as_str().unwrap()),
        };

        Ok(Self {
            json,
            signers,
            addresses,
            oracle_seq: std::sync::atomic::AtomicU64::new(1),
        })
    }

    pub fn payer(&self) -> &Keypair {
        &self.signers["payer"]
    }

    pub fn actor(&self, name: &str) -> ActorInfo {
        let a = self.json["actors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == name)
            .unwrap_or_else(|| panic!("no actor {name}"));
        ActorInfo {
            name: name.to_string(),
            seed: a["seed"].as_str().unwrap().to_string(),
            pubkey: pk(a["pubkey"].as_str().unwrap()),
            trader_account: pk(a["traderAccount"].as_str().unwrap()),
            fake_usdc_token_account: pk(a["fakeUsdcTokenAccount"].as_str().unwrap()),
            phoenix_token_account: pk(a["phoenixTokenAccount"].as_str().unwrap()),
        }
    }

    pub fn market(&self, symbol: &str) -> MarketInfo {
        let m = self.json["markets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["symbol"] == symbol)
            .unwrap_or_else(|| panic!("no market {symbol}"));
        MarketInfo {
            symbol: symbol.to_string(),
            orderbook: pk(m["orderbook"].as_str().unwrap()),
            spline: pk(m["spline"].as_str().unwrap()),
            tick_size: m["tickSizeInQuoteLotsPerBaseLot"].as_u64().unwrap(),
            base_lot_decimals: u32::try_from(m["baseLotDecimals"].as_u64().unwrap()).unwrap(),
        }
    }

    fn decode_ix(ix: &Value) -> Result<Instruction> {
        let program_id = pk(ix["programId"].as_str().unwrap());
        let accounts = ix["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| AccountMeta {
                pubkey: pk(a["pubkey"].as_str().unwrap()),
                is_signer: a["isSigner"].as_bool().unwrap(),
                is_writable: a["isWritable"].as_bool().unwrap(),
            })
            .collect();
        let data = decode_b64(ix["dataBase64"].as_str().unwrap())?;
        Ok(Instruction {
            program_id,
            accounts,
            data,
        })
    }

    /// Look up an instruction template by (transaction, instruction) name in
    /// either setupTransactions or actionTemplates.
    pub fn template(&self, tx_name: &str, ix_name: &str) -> Result<Instruction> {
        for group in ["setupTransactions", "actionTemplates"] {
            if let Some(t) = self.json[group]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == tx_name)
            {
                let ix = t["instructions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|i| i["name"] == ix_name)
                    .ok_or_else(|| anyhow!("no instruction {ix_name} in {tx_name}"))?;
                return Self::decode_ix(ix);
            }
        }
        Err(anyhow!("no fixture transaction {tx_name}"))
    }

    /// Send one decoded fixture instruction with the right signers.
    fn send_fixture_ix(
        &self,
        surf: &Surfnet,
        label: &str,
        ix: Instruction,
        fee_payer_seed: &str,
    ) -> Result<TxOutcome> {
        let by_pubkey: HashMap<Pubkey, &Keypair> =
            self.signers.values().map(|k| (k.pubkey(), k)).collect();
        let payer = self
            .signers
            .get(fee_payer_seed)
            .ok_or_else(|| anyhow!("no fee payer seed {fee_payer_seed}"))?;
        let mut signers: Vec<&Keypair> = Vec::new();
        for meta in &ix.accounts {
            if meta.is_signer {
                let kp = by_pubkey
                    .get(&meta.pubkey)
                    .ok_or_else(|| anyhow!("missing signer {} for {label}", meta.pubkey))?;
                signers.push(kp);
            }
        }
        let out = surf.send_ixs(label, payer, &signers, &[ix])?;
        out.assert_ok();
        Ok(out)
    }

    /// Airdrop every fixture signer its `initialLamports`, then replay all
    /// setup transactions instruction-by-instruction in file order.
    pub fn replay_bootstrap(&self, surf: &Surfnet) -> Result<()> {
        for s in self.json["signers"].as_array().unwrap() {
            let lamports = s["initialLamports"].as_u64().unwrap();
            if lamports == 0 {
                continue;
            }
            surf.airdrop(&pk(s["pubkey"].as_str().unwrap()), lamports)?;
        }

        for t in self.json["setupTransactions"].as_array().unwrap() {
            let tx_name = t["name"].as_str().unwrap();
            let seeds: Vec<&str> = t["signerSeeds"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap())
                .collect();
            let fee_payer = if seeds.contains(&"payer") {
                "payer"
            } else {
                seeds[0]
            };
            for ix_json in t["instructions"].as_array().unwrap() {
                let ix_name = ix_json["name"].as_str().unwrap();
                let ix = Self::decode_ix(ix_json)?;
                self.send_fixture_ix(surf, &format!("{tx_name}:{ix_name}"), ix, fee_payer)
                    .with_context(|| format!("fixture bootstrap {tx_name}:{ix_name}"))?;
            }
        }
        Ok(())
    }

    /// Enable trading capabilities for an arbitrary trader account by
    /// replaying the fixture's `enable<Actor>TraderCapabilities` instruction
    /// with the trader account swapped (same 6-pair toggle payload, same
    /// exchange-authority signer).
    pub fn enable_trader_capabilities(
        &self,
        surf: &Surfnet,
        trader_account: &Pubkey,
    ) -> Result<TxOutcome> {
        let mut ix = self.template(
            "seedOrderbookTraderCollateral",
            "enableOrderbookTraderTraderCapabilities",
        )?;
        // Account order: [phoenix, log, global_config, authority s, permission w,
        //                 trader_account w, gti header w, atb header w]
        ix.accounts[5].pubkey = *trader_account;
        self.send_fixture_ix(surf, "enable-vault-trader-capabilities", ix, "payer")
    }

    fn next_oracle_ts(&self) -> u64 {
        ORACLE_TS_BASE
            + self
                .oracle_seq
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Update the Phoenix-internal oracle mark+spot price for one symbol.
    /// `usd_e3` is USD * 1000 (fixture price exponent 3).
    pub fn update_oracle_price(&self, surf: &Surfnet, symbol: &str, usd_e3: u64) -> Result<()> {
        let mut ix = self.template("oracleSetPrices", "updateOraclePrices")?;
        let mut data = discriminant("update_oracle_prices_with_ordering").to_vec();
        data.extend_from_slice(&self.next_oracle_ts().to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes()); // Vec len
        let mut sym = [0u8; 16];
        sym[..symbol.len()].copy_from_slice(symbol.as_bytes());
        data.extend_from_slice(&sym);
        for _ in 0..2 {
            // perp: Option tag first
            if data.len() == 8 + 8 + 4 + 16 {
                data.push(1);
            }
            data.extend_from_slice(&usd_e3.to_le_bytes());
            data.push(3); // expo
        }
        data.push(0); // flags
        ix.data = data;
        self.send_fixture_ix(surf, &format!("oracle-set-{symbol}"), ix, "price-oracle")?;
        Ok(())
    }

    /// Update one market's spline mid price (Phoenix ticks).
    pub fn update_spline(&self, surf: &Surfnet, symbol: &str, mid_ticks: u64) -> Result<()> {
        let ix_name = format!("update{}SplinePrice", symbol.to_ascii_uppercase());
        let mut ix = self.template("splineUpdatePrices", &ix_name)?;
        let mut data = discriminant("update_spline_price").to_vec();
        data.extend_from_slice(&mid_ticks.to_le_bytes());
        data.push(0); // user_update_slot: None
        data.push(1); // refresh_regions: true
        ix.data = data;
        self.send_fixture_ix(surf, &format!("spline-set-{symbol}"), ix, "spline-trader")?;
        Ok(())
    }

    /// Replay the fixture's maker levels for one symbol (verbatim template).
    pub fn place_maker_levels(&self, surf: &Surfnet, symbol: &str) -> Result<()> {
        let ix = self.template(
            "orderbookPlaceLevels",
            &format!("place{}MakerLevels", symbol.to_ascii_uppercase()),
        )?;
        self.send_fixture_ix(
            surf,
            &format!("place-{symbol}-levels"),
            ix,
            "orderbook-trader",
        )?;
        Ok(())
    }

    /// Cancel the fixture maker's levels for one symbol.
    pub fn cancel_maker_levels(&self, surf: &Surfnet, symbol: &str) -> Result<()> {
        let ix = self.template(
            "orderbookCancelLevels",
            &format!("cancel{}MakerLevels", symbol.to_ascii_uppercase()),
        )?;
        self.send_fixture_ix(
            surf,
            &format!("cancel-{symbol}-levels"),
            ix,
            "orderbook-trader",
        )?;
        Ok(())
    }

    /// Mint fake USDC (payer is mint authority) to any token account.
    pub fn mint_fake_usdc(&self, surf: &Surfnet, to: &Pubkey, amount: u64) -> Result<()> {
        let mut data = vec![7u8]; // MintTo
        data.extend_from_slice(&amount.to_le_bytes());
        let ix = Instruction {
            program_id: pk(SPL_TOKEN_ID),
            accounts: vec![
                AccountMeta::new(self.addresses.fake_usdc_mint, false),
                AccountMeta::new(*to, false),
                AccountMeta::new_readonly(self.payer().pubkey(), true),
            ],
            data,
        };
        surf.send_ixs("mint-fake-usdc", self.payer(), &[], &[ix])?
            .assert_ok();
        Ok(())
    }

    /// Create a standalone SPL token account (fresh keypair) for `owner`.
    pub fn create_token_account(
        &self,
        surf: &Surfnet,
        mint: &Pubkey,
        owner: &Pubkey,
    ) -> Result<Pubkey> {
        let acct = Keypair::new();
        let rent = surf.rpc.get_minimum_balance_for_rent_exemption(165)?;
        let create = solana_system_interface::instruction::create_account(
            &self.payer().pubkey(),
            &acct.pubkey(),
            rent,
            165,
            &pk(SPL_TOKEN_ID),
        );
        // InitializeAccount3: tag 18 ++ owner pubkey
        let mut data = vec![18u8];
        data.extend_from_slice(owner.as_ref());
        let init = Instruction {
            program_id: pk(SPL_TOKEN_ID),
            accounts: vec![
                AccountMeta::new(acct.pubkey(), false),
                AccountMeta::new_readonly(*mint, false),
            ],
            data,
        };
        surf.send_ixs(
            "create-token-account",
            self.payer(),
            &[&acct],
            &[create, init],
        )?
        .assert_ok();
        Ok(acct.pubkey())
    }

    /// SPL transfer between token accounts, signed by `owner`.
    pub fn spl_transfer(
        &self,
        surf: &Surfnet,
        from: &Pubkey,
        to: &Pubkey,
        owner: &Keypair,
        amount: u64,
    ) -> Result<TxOutcome> {
        let mut data = vec![3u8];
        data.extend_from_slice(&amount.to_le_bytes());
        let ix = Instruction {
            program_id: pk(SPL_TOKEN_ID),
            accounts: vec![
                AccountMeta::new(*from, false),
                AccountMeta::new(*to, false),
                AccountMeta::new_readonly(owner.pubkey(), true),
            ],
            data,
        };
        let out = surf.send_ixs("spl-transfer", self.payer(), &[owner], &[ix])?;
        out.assert_ok();
        Ok(out)
    }

    /// Have a fixture actor place a MARKET order (IOC) on `symbol`.
    pub fn taker_market_order(
        &self,
        surf: &Surfnet,
        actor_name: &str,
        symbol: &str,
        side_is_bid: bool,
        base_lots: u64,
    ) -> Result<TxOutcome> {
        use phoenix_rise_ix::market_order::MarketOrderParams;
        use phoenix_rise_ix::types::{OrderFlags, SelfTradeBehavior, Side};

        let actor = self.actor(actor_name);
        let market = self.market(symbol);
        let params = MarketOrderParams::builder()
            .trader(actor.pubkey)
            .trader_account(actor.trader_account)
            .perp_asset_map(self.addresses.perp_asset_map)
            .orderbook(market.orderbook)
            .spline_collection(market.spline)
            .global_trader_index(vec![self.addresses.gti_header])
            .active_trader_buffer(vec![self.addresses.atb_header])
            .side(if side_is_bid { Side::Bid } else { Side::Ask })
            .num_base_lots(base_lots)
            .self_trade_behavior(SelfTradeBehavior::Abort)
            .order_flags(OrderFlags::None)
            .symbol(symbol.to_string())
            .build()
            .map_err(|e| anyhow!("market order params: {e}"))?;
        let ix: Instruction = phoenix_rise_ix::market_order::create_place_market_order_ix(params)
            .map_err(|e| anyhow!("market order ix: {e}"))?
            .into();
        let signer = &self.signers[&actor.seed];
        surf.send_ixs(
            &format!("taker-market-{actor_name}-{symbol}"),
            self.payer(),
            &[signer],
            &[ix],
        )
    }
}
