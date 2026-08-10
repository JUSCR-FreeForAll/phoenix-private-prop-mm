//! Thin RPC abstraction (PRD §11.9).
//!
//! Core settlement logic only sees the [`ChainReader`] / [`ChainSender`]
//! traits so it can be unit-tested against scripted account states without a
//! validator. [`RpcChain`] is the production implementation wrapping
//! `solana-rpc-client`.

use std::str::FromStr;

use anyhow::{bail, Context, Result};
use serde_json::json;
use solana_commitment_config::CommitmentConfig;
use solana_instruction::Instruction;
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::{GetConfirmedSignaturesForAddress2Config, RpcClient};
use solana_rpc_client_api::request::RpcRequest;
use solana_signature::Signature;
use solana_signer::Signer;
use solana_transaction::Transaction;
use tracing::{debug, info};

use crate::b64;

/// Owner + raw data of one on-chain account.
#[derive(Debug, Clone)]
pub struct AccountSnapshot {
    /// Kept for owner-verification in the production adapter.
    #[allow(dead_code)]
    pub owner: Pubkey,
    pub data: Vec<u8>,
}

/// Read-only chain access. Everything the settlement machine decides on is
/// re-read through this trait immediately before acting — the local state
/// file is never authoritative.
pub trait ChainReader {
    /// Fetch one account; `Ok(None)` when it does not exist.
    fn account(&self, key: &Pubkey) -> Result<Option<AccountSnapshot>>;

    /// All accounts owned by `program` whose data length is exactly
    /// `data_len` (`getProgramAccounts` with a dataSize filter).
    fn program_accounts(&self, program: &Pubkey, data_len: usize)
        -> Result<Vec<(Pubkey, Vec<u8>)>>;

    /// Signatures of successful transactions mentioning `address`,
    /// newest-first, stopping (exclusive) at `until` when given.
    fn signatures_for(&self, address: &Pubkey, until: Option<&str>) -> Result<Vec<String>>;

    /// Net SPL-token amount change of `token_account` caused by transaction
    /// `signature` (post − pre token balances).
    fn token_delta(&self, signature: &str, token_account: &Pubkey) -> Result<i128>;

    /// Wall-clock unix time used only for advisory pre-filters (expiry);
    /// the on-chain Clock is authoritative.
    #[allow(dead_code)]
    fn now_unix(&self) -> i64;
}

/// Transaction submission with the settlement keypair.
pub trait ChainSender {
    /// The settlement signer / fee payer public key.
    #[allow(dead_code)]
    fn payer(&self) -> Pubkey;

    /// Sign and send `instructions` as one transaction; wait for
    /// confirmation and return the signature.
    fn send(&self, label: &str, instructions: &[Instruction]) -> Result<String>;
}

/// Production implementation over `solana-rpc-client`.
pub struct RpcChain {
    rpc: RpcClient,
    keypair: Keypair,
}

impl RpcChain {
    pub fn new(rpc_url: &str, keypair: Keypair) -> Self {
        Self {
            rpc: RpcClient::new_with_commitment(rpc_url.to_string(), CommitmentConfig::confirmed()),
            keypair,
        }
    }
}

impl ChainReader for RpcChain {
    fn account(&self, key: &Pubkey) -> Result<Option<AccountSnapshot>> {
        let response = self
            .rpc
            .get_account_with_commitment(key, CommitmentConfig::confirmed())
            .with_context(|| format!("getAccountInfo({key})"))?;
        Ok(response.value.map(|account| AccountSnapshot {
            owner: account.owner,
            data: account.data,
        }))
    }

    fn program_accounts(
        &self,
        program: &Pubkey,
        data_len: usize,
    ) -> Result<Vec<(Pubkey, Vec<u8>)>> {
        // Raw request so the dataSize filter + base64 encoding do not pull in
        // extra client-side account-decoder dependencies.
        let params = json!([
            program.to_string(),
            {
                "encoding": "base64",
                "commitment": "confirmed",
                "filters": [{ "dataSize": data_len }],
            }
        ]);
        let rows: serde_json::Value = self
            .rpc
            .send(RpcRequest::GetProgramAccounts, params)
            .with_context(|| format!("getProgramAccounts({program}, dataSize={data_len})"))?;
        let rows = rows
            .as_array()
            .context("getProgramAccounts: expected a JSON array")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let key = row["pubkey"]
                .as_str()
                .context("getProgramAccounts row missing pubkey")?;
            let data_b64 = row["account"]["data"][0]
                .as_str()
                .context("getProgramAccounts row missing base64 data")?;
            out.push((Pubkey::from_str(key)?, b64::decode(data_b64)?));
        }
        Ok(out)
    }

    fn signatures_for(&self, address: &Pubkey, until: Option<&str>) -> Result<Vec<String>> {
        let until = until
            .map(Signature::from_str)
            .transpose()
            .context("invalid cursor signature")?;
        let config = GetConfirmedSignaturesForAddress2Config {
            before: None,
            until,
            limit: Some(1000),
            commitment: Some(CommitmentConfig::confirmed()),
        };
        let statuses = self
            .rpc
            .get_signatures_for_address_with_config(address, config)
            .with_context(|| format!("getSignaturesForAddress({address})"))?;
        Ok(statuses
            .into_iter()
            .filter(|status| status.err.is_none())
            .map(|status| status.signature)
            .collect())
    }

    fn token_delta(&self, signature: &str, token_account: &Pubkey) -> Result<i128> {
        let params = json!([
            signature,
            {
                "encoding": "json",
                "commitment": "confirmed",
                "maxSupportedTransactionVersion": 0,
            }
        ]);
        let tx: serde_json::Value = self
            .rpc
            .send(RpcRequest::GetTransaction, params)
            .with_context(|| "getTransaction for intake scan".to_string())?;
        if tx.is_null() {
            bail!("transaction not found while scanning intake");
        }
        let meta = &tx["meta"];
        if meta.is_null() {
            bail!("transaction meta unavailable while scanning intake");
        }

        let mut keys: Vec<String> = Vec::new();
        if let Some(static_keys) = tx["transaction"]["message"]["accountKeys"].as_array() {
            keys.extend(
                static_keys
                    .iter()
                    .filter_map(|k| k.as_str().map(String::from)),
            );
        }
        for side in ["writable", "readonly"] {
            if let Some(loaded) = meta["loadedAddresses"][side].as_array() {
                keys.extend(loaded.iter().filter_map(|k| k.as_str().map(String::from)));
            }
        }

        let target = token_account.to_string();
        let sum_for = |field: &str| -> i128 {
            meta[field].as_array().map_or(0, |entries| {
                entries
                    .iter()
                    .filter(|entry| {
                        entry["accountIndex"]
                            .as_u64()
                            .and_then(|index| keys.get(index as usize))
                            .is_some_and(|key| *key == target)
                    })
                    .filter_map(|entry| {
                        entry["uiTokenAmount"]["amount"]
                            .as_str()
                            .and_then(|amount| amount.parse::<i128>().ok())
                    })
                    .sum()
            })
        };
        let delta = sum_for("postTokenBalances") - sum_for("preTokenBalances");
        debug!(delta, "intake token delta computed");
        Ok(delta)
    }

    fn now_unix(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
    }
}

impl ChainSender for RpcChain {
    fn payer(&self) -> Pubkey {
        self.keypair.pubkey()
    }

    fn send(&self, label: &str, instructions: &[Instruction]) -> Result<String> {
        let blockhash = self
            .rpc
            .get_latest_blockhash()
            .context("getLatestBlockhash")?;
        let tx = Transaction::new_signed_with_payer(
            instructions,
            Some(&self.keypair.pubkey()),
            &[&self.keypair],
            blockhash,
        );
        let signature = self
            .rpc
            .send_and_confirm_transaction(&tx)
            .with_context(|| format!("send {label}"))?;
        info!(%label, %signature, "transaction confirmed");
        Ok(signature.to_string())
    }
}
