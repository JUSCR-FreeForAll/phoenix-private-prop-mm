//! mm-oracle (Doppler-derived) feed lifecycle: create via
//! `create_account_with_seed`, update with raw 40-byte `seq ++ payload`
//! instructions signed by the compiled-in publisher/admin key.

use anyhow::{Result, anyhow};
use doppler_types::{MmOracle, MmOraclePayload};
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_signer::Signer;

use crate::surfnet::{Surfnet, TxOutcome};
use crate::vault::MM_ORACLE_ID;

pub const FEED_SEED: &str = "SOL-PERP/IDX";

pub struct OracleDriver {
    pub publisher: Keypair,
    pub feed: Pubkey,
    seq: std::sync::atomic::AtomicU64,
}

impl OracleDriver {
    pub fn new(publisher: Keypair) -> Self {
        let feed = Pubkey::create_with_seed(&publisher.pubkey(), FEED_SEED, &MM_ORACLE_ID)
            .expect("create_with_seed");
        Self {
            publisher,
            feed,
            seq: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Create the 40-byte feed account owned by mm-oracle.
    pub fn create_feed(&self, surf: &Surfnet, payer: &Keypair) -> Result<()> {
        if surf.account_exists(&self.feed) {
            return Ok(());
        }
        let rent = surf.rpc.get_minimum_balance_for_rent_exemption(40)?;
        let ix = solana_system_interface::instruction::create_account_with_seed(
            &payer.pubkey(),
            &self.feed,
            &self.publisher.pubkey(),
            FEED_SEED,
            rent,
            40,
            &MM_ORACLE_ID,
        );
        surf.send_ixs("create-oracle-feed", payer, &[&self.publisher], &[ix])?
            .assert_ok();
        Ok(())
    }

    pub fn next_sequence(&self) -> u64 {
        self.seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1
    }

    pub fn last_sequence(&self) -> u64 {
        self.seq.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Push a raw update (sequence handled by caller).
    pub fn push_raw(
        &self,
        surf: &Surfnet,
        payer: &Keypair,
        sequence: u64,
        payload: MmOraclePayload,
    ) -> Result<TxOutcome> {
        let oracle = MmOracle { sequence, payload };
        let ix = Instruction {
            program_id: MM_ORACLE_ID,
            accounts: vec![
                AccountMeta::new_readonly(self.publisher.pubkey(), true),
                AccountMeta::new(self.feed, false),
            ],
            data: oracle.write().to_vec(),
        };
        surf.send_ixs("oracle-update", payer, &[&self.publisher], &[ix])
    }

    /// Push a fresh, healthy price at the next sequence, timestamped with the
    /// current chain clock. Returns the sequence used.
    pub fn push_price(&self, surf: &Surfnet, payer: &Keypair, price_e6: u64) -> Result<u64> {
        self.push_with(surf, payer, price_e6, 10_000, 0, 0)
    }

    /// Push with explicit confidence / status flags / timestamp offset (ms,
    /// added to the current chain time — negative = stale).
    pub fn push_with(
        &self,
        surf: &Surfnet,
        payer: &Keypair,
        price_e6: u64,
        confidence_e6: u64,
        status_flags: u8,
        ts_offset_ms: i64,
    ) -> Result<u64> {
        let seq = self.next_sequence();
        let now = surf.chain_time_ms()?;
        let payload = MmOraclePayload {
            price_e6,
            confidence_e6,
            publish_ts_ms: now + ts_offset_ms,
            source_count: 3,
            status_flags,
            reserved: [0; 6],
        };
        self.push_raw(surf, payer, seq, payload)?.assert_ok();
        Ok(seq)
    }

    pub fn read(&self, surf: &Surfnet) -> Result<MmOracle> {
        let data = surf
            .account_data(&self.feed)
            .ok_or_else(|| anyhow!("feed missing"))?;
        MmOracle::read(&data).ok_or_else(|| anyhow!("bad feed length {}", data.len()))
    }
}
