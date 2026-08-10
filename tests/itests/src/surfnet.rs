//! Surfpool (surfnet) lifecycle + JSON-RPC cheatcode client + tx helper.
//!
//! Every test file boots its own surfnet on a dynamically probed free port.
//! The surfpool process is supervised by a small `sh` watchdog that kills it
//! as soon as the test process exits (including panics/aborts), so no
//! validator survives the suite. A targeted `pkill` on `Drop` covers the
//! nominal path as well.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use solana_commitment_config::CommitmentConfig;
use solana_instruction::Instruction;
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::RpcClient;
use solana_rpc_client_api::config::RpcSendTransactionConfig;
use solana_rpc_client_api::request::RpcRequest;
use solana_signer::Signer;
use solana_transaction::Transaction;

pub const SURFPOOL_BIN: &str = "surfpool";

/// Loader used for cheatcode-installed program accounts (non-upgradeable,
/// no programdata indirection).
pub const BPF_LOADER_2: &str = "BPFLoader2111111111111111111111111111111111";

/// The four real mainnet Phoenix protocol ELFs, hash-pinned in
/// `fixtures/programs-cache`, installed at their canonical addresses.
pub const MAINNET_PROGRAMS: &[(&str, &str)] = &[
    (
        "EtrnLzgbS7nMMy5fbD42kXiUzGg8XQzJ972Xtk1cjWih",
        "phoenix_eternal.so",
    ),
    (
        "EMBERpYNE6ehWmXymZZS2skiFmCa9V5dp14e1iduM5qy",
        "phoenix_ember.so",
    ),
    (
        "RiSeVw3ZjNfsaXPRb4mgaqYaEEt41pNNJoDvVh7pgQj",
        "phoenix_hawkeye.so",
    ),
    (
        "F1ightu9cujFYo34k9CabifLrJT8qzfDVM2Q7BqhJn2W",
        "phoenix_flight.so",
    ),
];

static TX_NONCE: AtomicU64 = AtomicU64::new(1);

pub fn repo_root() -> PathBuf {
    // tests/itests -> repo root
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn surfpool_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/debian".into());
    PathBuf::from(home).join(".local/bin").join(SURFPOOL_BIN)
}

fn solana_cli_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/debian".into());
    PathBuf::from(home).join(".local/share/solana/install/active_release/bin/solana")
}

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    l.local_addr().unwrap().port()
}

/// The solana CLI derives the pubsub endpoint as RPC port + 1, so the two
/// ports must be adjacent or `solana program deploy` cannot reach the TPU
/// websocket.
fn free_port_pair() -> (u16, u16) {
    for _ in 0..64 {
        let p = free_port();
        if p == u16::MAX {
            continue;
        }
        if TcpListener::bind(("127.0.0.1", p + 1)).is_ok() {
            return (p, p + 1);
        }
    }
    panic!("could not find adjacent free port pair");
}

/// Outcome of a confirmed transaction (successful or failed on-chain).
#[derive(Debug, Clone)]
pub struct TxOutcome {
    pub signature: String,
    pub label: String,
    /// `meta.err` verbatim (None = success).
    pub err: Option<Value>,
    pub logs: Vec<String>,
    pub cu: Option<u64>,
}

impl TxOutcome {
    pub fn is_ok(&self) -> bool {
        self.err.is_none()
    }

    /// Extract the custom program error code from `meta.err`, if any.
    pub fn custom_code(&self) -> Option<u32> {
        let e = self.err.as_ref()?;
        let arr = e.get("InstructionError")?.as_array()?;
        arr.get(1)?
            .get("Custom")?
            .as_u64()
            .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
    }

    pub fn assert_ok(&self) -> &Self {
        assert!(
            self.is_ok(),
            "tx `{}` failed: {:?}\nlogs:\n{}",
            self.label,
            self.err,
            self.logs.join("\n")
        );
        self
    }

    pub fn assert_custom(&self, code: u32) -> &Self {
        assert_eq!(
            self.custom_code(),
            Some(code),
            "tx `{}` expected custom error {code}, got err={:?}\nlogs:\n{}",
            self.label,
            self.err,
            self.logs.join("\n")
        );
        self
    }
}

pub struct Surfnet {
    pub rpc_url: String,
    pub rpc: RpcClient,
    pub port: u16,
    child: Option<Child>,
    log_path: PathBuf,
    /// Every confirmed transaction outcome, in order (privacy-scan corpus).
    pub tx_log: std::sync::Mutex<Vec<TxOutcome>>,
}

impl Surfnet {
    /// Boot a fresh offline surfnet with no startup airdrops.
    pub fn boot() -> Result<Self> {
        let (port, ws_port) = free_port_pair();
        let scratch = std::env::temp_dir().join(format!("itest-surfnet-{port}"));
        std::fs::create_dir_all(&scratch)?;
        let log_path = scratch.join("surfpool.log");

        // Watchdog shell: run surfpool in the background, kill it when either
        // it dies or the parent test process disappears.
        let parent = std::process::id();
        let script = format!(
            "{bin} start --offline --no-tui --no-studio --no-deploy \
             --port {port} --ws-port {ws} -q 0 --log-bytes-limit 0 \
             > {log} 2>&1 & SP=$!; \
             while [ -d /proc/{parent} ] && [ -d /proc/$SP ]; do sleep 0.5; done; \
             kill -9 $SP 2>/dev/null; exit 0",
            bin = surfpool_path().display(),
            port = port,
            ws = ws_port,
            log = log_path.display(),
            parent = parent,
        );
        let child = Command::new("sh")
            .arg("-c")
            .arg(&script)
            .current_dir(&scratch)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("spawning surfpool watchdog")?;

        let rpc_url = format!("http://127.0.0.1:{port}");
        let rpc = RpcClient::new_with_timeout_and_commitment(
            rpc_url.clone(),
            Duration::from_secs(60),
            CommitmentConfig::confirmed(),
        );

        let me = Self {
            rpc_url,
            rpc,
            port,
            child: Some(child),
            log_path,
            tx_log: std::sync::Mutex::new(Vec::new()),
        };
        me.wait_healthy(Duration::from_secs(60))?;
        Ok(me)
    }

    fn wait_healthy(&self, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        loop {
            if let Ok(v) = self.rpc.send::<Value>(RpcRequest::GetHealth, json!([])) {
                if v == json!("ok") {
                    return Ok(());
                }
            }
            if start.elapsed() > timeout {
                let tail = std::fs::read_to_string(&self.log_path).unwrap_or_default();
                bail!(
                    "surfnet on port {} not healthy after {timeout:?}; log tail:\n{}",
                    self.port,
                    tail.chars()
                        .rev()
                        .take(2000)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect::<String>()
                );
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    // ---------------------------------------------------------------------
    // Cheatcodes
    // ---------------------------------------------------------------------

    pub fn cheat(&self, method: &'static str, params: Value) -> Result<Value> {
        self.rpc
            .send::<Value>(RpcRequest::Custom { method }, params)
            .map_err(|e| anyhow!("cheatcode {method} failed: {e}"))
    }

    /// `surfnet_setAccount` with hex-encoded data.
    pub fn set_account(
        &self,
        address: &Pubkey,
        lamports: u64,
        data: &[u8],
        owner: &str,
        executable: bool,
    ) -> Result<()> {
        self.cheat(
            "surfnet_setAccount",
            json!([address.to_string(), {
                "lamports": lamports,
                "data": hex::encode(data),
                "owner": owner,
                "executable": executable,
                "rentEpoch": 0,
            }]),
        )?;
        Ok(())
    }

    /// Jump the chain clock to an absolute slot (keeps ticking afterwards).
    pub fn time_travel_to_slot(&self, absolute_slot: u64) -> Result<()> {
        self.cheat(
            "surfnet_timeTravel",
            json!([{ "absoluteSlot": absolute_slot }]),
        )?;
        Ok(())
    }

    /// Advance the chain by at least `delta` slots via time travel, then wait
    /// until `getSlot` reflects it.
    pub fn advance_slots(&self, delta: u64) -> Result<u64> {
        let now = self.slot()?;
        let target = now + delta;
        self.time_travel_to_slot(target)?;
        let start = Instant::now();
        loop {
            let s = self.slot()?;
            if s >= target {
                return Ok(s);
            }
            if start.elapsed() > Duration::from_secs(20) {
                bail!("slot did not reach {target} after time travel (at {s})");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Install the four real mainnet Phoenix ELFs at their fixed addresses
    /// (loader-v2 executable accounts via `surfnet_setAccount`).
    pub fn install_mainnet_programs(&self) -> Result<()> {
        let cache = repo_root().join("fixtures/programs-cache");
        for (addr, file) in MAINNET_PROGRAMS {
            let elf = std::fs::read(cache.join(file)).with_context(|| format!("reading {file}"))?;
            let pk: Pubkey = addr.parse().unwrap();
            self.set_account(&pk, 10_000_000_000, &elf, BPF_LOADER_2, true)?;
            // Read back and prove installation.
            let acct = self
                .rpc
                .get_account(&pk)
                .with_context(|| format!("read-back of {addr}"))?;
            anyhow::ensure!(acct.executable, "{addr} not executable after install");
            anyhow::ensure!(acct.data.len() == elf.len(), "{addr} truncated");
            anyhow::ensure!(&acct.data[..4] == b"\x7fELF", "{addr} not an ELF");
        }
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Chain helpers
    // ---------------------------------------------------------------------

    pub fn slot(&self) -> Result<u64> {
        Ok(self.rpc.get_slot()?)
    }

    /// Chain wall-clock in unix milliseconds (Clock sysvar based).
    pub fn chain_time_ms(&self) -> Result<i64> {
        let slot = self.slot()?;
        let t: Value = self
            .rpc
            .send(RpcRequest::GetBlockTime, json!([slot]))
            .unwrap_or(Value::Null);
        if let Some(secs) = t.as_i64() {
            return Ok(secs * 1000);
        }
        // Fallback: host wall clock (surfnet tracks real time unless traveled).
        Ok(i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap())
    }

    pub fn airdrop(&self, to: &Pubkey, lamports: u64) -> Result<()> {
        let _sig = self.rpc.request_airdrop(to, lamports)?;
        let start = Instant::now();
        loop {
            let bal = self.rpc.get_balance(to)?;
            if bal >= lamports {
                return Ok(());
            }
            if start.elapsed() > Duration::from_secs(20) {
                bail!("airdrop of {lamports} to {to} not visible (balance {bal})");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn account_data(&self, key: &Pubkey) -> Option<Vec<u8>> {
        self.rpc
            .get_account_with_commitment(key, CommitmentConfig::confirmed())
            .ok()?
            .value
            .map(|a| a.data)
    }

    pub fn account_exists(&self, key: &Pubkey) -> bool {
        self.account_data(key).is_some()
    }

    /// SPL token account balance (u64 LE at offset 64).
    pub fn token_balance(&self, key: &Pubkey) -> u64 {
        let data = self.account_data(key).unwrap_or_default();
        if data.len() < 72 {
            return 0;
        }
        u64::from_le_bytes(data[64..72].try_into().unwrap())
    }

    /// Deploy one of OUR programs through the standard CLI path
    /// (`solana program deploy --program-id <keypair> <so>`).
    pub fn deploy_program(
        &self,
        so: &std::path::Path,
        program_keypair: &std::path::Path,
        payer_keypair: &std::path::Path,
    ) -> Result<()> {
        let out = Command::new(solana_cli_path())
            .arg("program")
            .arg("deploy")
            .arg("--program-id")
            .arg(program_keypair)
            .arg(so)
            .arg("-u")
            .arg(&self.rpc_url)
            .arg("-k")
            .arg(payer_keypair)
            .arg("--commitment")
            .arg("confirmed")
            .output()
            .context("running solana program deploy")?;
        if !out.status.success() {
            bail!(
                "solana program deploy {} failed:\n{}\n{}",
                so.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Transactions
    // ---------------------------------------------------------------------

    /// Send instructions in one transaction and wait for on-chain
    /// confirmation, returning logs / CU / error verbatim.
    ///
    /// All transactions are sent with `skip_preflight = true` so failing
    /// transactions land on-chain and report their deterministic custom error
    /// code. A ComputeBudget limit (1.4M) and a unique compute-unit-price
    /// nonce are prepended: the former for multi-CPI instructions, the latter
    /// so identical retries never dedupe to the same signature.
    pub fn send_ixs(
        &self,
        label: &str,
        payer: &Keypair,
        signers: &[&Keypair],
        ixs: &[Instruction],
    ) -> Result<TxOutcome> {
        use solana_compute_budget_interface::ComputeBudgetInstruction;
        let nonce = TX_NONCE.fetch_add(1, Ordering::Relaxed);
        let mut all = vec![
            ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
            ComputeBudgetInstruction::set_compute_unit_price(nonce),
        ];
        all.extend_from_slice(ixs);

        // Dedupe signers (payer first).
        let mut uniq: Vec<&Keypair> = vec![payer];
        for s in signers {
            if !uniq.iter().any(|k| k.pubkey() == s.pubkey()) {
                uniq.push(s);
            }
        }

        let blockhash = self.rpc.get_latest_blockhash()?;
        let tx = Transaction::new_signed_with_payer(&all, Some(&payer.pubkey()), &uniq, blockhash);
        let sig = self.rpc.send_transaction_with_config(
            &tx,
            RpcSendTransactionConfig {
                skip_preflight: true,
                ..RpcSendTransactionConfig::default()
            },
        )?;

        let outcome = self.wait_for_tx(label, &sig.to_string())?;
        self.tx_log.lock().unwrap().push(outcome.clone());
        Ok(outcome)
    }

    fn wait_for_tx(&self, label: &str, sig: &str) -> Result<TxOutcome> {
        let start = Instant::now();
        loop {
            let resp: Result<Value, _> = self.rpc.send(
                RpcRequest::GetTransaction,
                json!([sig, {"encoding": "json", "commitment": "confirmed",
                             "maxSupportedTransactionVersion": 0}]),
            );
            if let Ok(v) = resp {
                if !v.is_null() {
                    let meta = &v["meta"];
                    let err = if meta["err"].is_null() {
                        None
                    } else {
                        Some(meta["err"].clone())
                    };
                    let logs = meta["logMessages"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|l| l.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    let cu = meta["computeUnitsConsumed"].as_u64();
                    return Ok(TxOutcome {
                        signature: sig.to_string(),
                        label: label.to_string(),
                        err,
                        logs,
                        cu,
                    });
                }
            }
            if start.elapsed() > Duration::from_secs(30) {
                bail!("tx `{label}` ({sig}) not confirmed after 30s");
            }
            std::thread::sleep(Duration::from_millis(80));
        }
    }

    /// Simulate a transaction (used for Hawkeye ViewMargin reads) and return
    /// base64-decoded return data.
    pub fn simulate_return_data(&self, payer: &Keypair, ixs: &[Instruction]) -> Result<Vec<u8>> {
        let blockhash = self.rpc.get_latest_blockhash()?;
        let tx =
            Transaction::new_signed_with_payer(ixs, Some(&payer.pubkey()), &[payer], blockhash);
        let serialized = wire_encode_transaction(&tx);
        let v: Value = self.rpc.send(
            RpcRequest::SimulateTransaction,
            json!([encode_b64(&serialized), {"encoding": "base64", "commitment": "confirmed",
                                       "sigVerify": false, "replaceRecentBlockhash": true}]),
        )?;
        let val = &v["value"];
        if !val["err"].is_null() {
            bail!("simulation failed: {} logs:\n{}", val["err"], val["logs"]);
        }
        let data_b64 = val["returnData"]["data"][0]
            .as_str()
            .ok_or_else(|| anyhow!("no return data"))?;
        decode_b64(data_b64)
    }
}

impl Drop for Surfnet {
    fn drop(&mut self) {
        // Targeted kill of this instance's surfpool (the watchdog exits by
        // itself once surfpool is gone).
        let _ = Command::new("pkill")
            .arg("-f")
            .arg(format!("surfpool start .*--port {}", self.port))
            .status();
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

// Minimal base64 helpers (no extra deps): encode via the standard alphabet.
pub fn encode_b64(data: &[u8]) -> String {
    const AL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(AL[(n >> 18) as usize & 63] as char);
        out.push(AL[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            AL[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            AL[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub fn decode_b64(s: &str) -> Result<Vec<u8>> {
    fn val(c: u8) -> Result<u32> {
        Ok(match c {
            b'A'..=b'Z' => u32::from(c - b'A'),
            b'a'..=b'z' => u32::from(c - b'a') + 26,
            b'0'..=b'9' => u32::from(c - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => bail!("bad base64 char {c}"),
        })
    }
    let s: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    for chunk in s.chunks(4) {
        let pad = chunk.iter().filter(|&&c| c == b'=').count();
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            let v = if c == b'=' { 0 } else { val(c)? };
            n |= v << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

/// Manual legacy-transaction wire encoding (bincode-compatible):
/// shortvec(signatures) ++ message.
fn wire_encode_transaction(tx: &Transaction) -> Vec<u8> {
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
    out
}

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
