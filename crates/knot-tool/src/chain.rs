//! Talks to deployed testnet contracts two ways:
//!
//! - **Writes**: shell out to `rusk-wallet`.
//! - **Reads**: direct RUES HTTP with raw rkyv bodies
//!   (`Content-Type: application/octet-stream`).
//!
//! Supports `knot-registry` and `knot-proposals`. Their contract ids come from
//! the environment (`KNOT_REGISTRY_ID`, `KNOT_PROPOSALS_ID`), never from this
//! repo. Node URL from the vendored Dusk network data. `--network testnet` is
//! hard-coded.

use std::env;
use std::process::Command;

use anyhow::{Context, Result, bail};
use bytecheck::CheckBytes;
use rkyv::validation::validators::DefaultValidator;
use rkyv::{Archive, Deserialize, Infallible, Serialize};

use knot_tool::network::node_url;
use knot_tool::secrets;

/// Accepted by current testnet (1.7.x); mirrors `agent-pay-lp`.
const RUSK_VERSION: &str = "1.0.0";

#[derive(Clone, Copy, Debug)]
pub enum Contract {
    Registry,
    Proposals,
}

impl Contract {
    /// Environment variable holding this contract's id (64 hex chars, optional `0x`).
    fn env_key(self) -> &'static str {
        match self {
            Contract::Registry => "KNOT_REGISTRY_ID",
            Contract::Proposals => "KNOT_PROPOSALS_ID",
        }
    }
}

pub fn contract_self_id_bytes(which: Contract) -> Result<[u8; 32]> {
    let hex = contract_id_hex(which)?;
    let bytes = hex::decode(hex.trim_start_matches("0x"))
        .with_context(|| format!("contract id hex for {:?}", which))?;
    bytes
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("contract id must be 32 bytes"))
}

/// The contract id from the environment. Ids are deployment facts, so they
/// live with the operator, not in the repo.
pub fn contract_id_hex(which: Contract) -> Result<String> {
    let key = which.env_key();
    let value = env::var(key).with_context(|| format!("set {key} to the {which:?} contract id"))?;
    Ok(value.trim().trim_start_matches("0x").to_string())
}

pub fn encode<A>(args: &A) -> Result<Vec<u8>>
where
    A: for<'b> Serialize<rkyv::ser::serializers::AllocSerializer<256>>,
{
    let bytes = rkyv::to_bytes::<_, 256>(args)
        .map_err(|e| anyhow::anyhow!("rkyv serialize failed: {e}"))?;
    Ok(bytes.to_vec())
}

pub fn decode<R>(bytes: &[u8]) -> Result<R>
where
    R: Archive,
    R::Archived: Deserialize<R, Infallible> + for<'b> CheckBytes<DefaultValidator<'b>>,
{
    let mut aligned = rkyv::AlignedVec::with_capacity(bytes.len());
    aligned.extend_from_slice(bytes);
    let archived = rkyv::check_archived_root::<R>(&aligned)
        .map_err(|e| anyhow::anyhow!("rkyv validate failed: {e}"))?;
    archived
        .deserialize(&mut Infallible)
        .map_err(|_| anyhow::anyhow!("rkyv deserialize failed"))
}

pub async fn query_contract_id<R>(
    contract_id_hex: &str,
    fn_name: &str,
    args_bytes: Vec<u8>,
) -> Result<R>
where
    R: Archive,
    R::Archived: Deserialize<R, Infallible> + for<'b> CheckBytes<DefaultValidator<'b>>,
{
    let id = contract_id_hex.trim_start_matches("0x");
    let url = format!("{}/on/contracts:{id}/{fn_name}", node_url());
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("Content-Type", "application/octet-stream")
        .header("rusk-version", RUSK_VERSION)
        .body(args_bytes)
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    let body = resp.bytes().await?.to_vec();
    if !status.is_success() {
        bail!(
            "query {fn_name} failed ({status}): {}",
            String::from_utf8_lossy(&body)
        );
    }
    decode::<R>(&body)
}

pub async fn query_contract<R>(which: Contract, fn_name: &str, args_bytes: Vec<u8>) -> Result<R>
where
    R: Archive,
    R::Archived: Deserialize<R, Infallible> + for<'b> CheckBytes<DefaultValidator<'b>>,
{
    let id = contract_id_hex(which)?;
    query_contract_id(&id, fn_name, args_bytes).await
}

pub async fn chain_height() -> Result<u64> {
    let url = format!("{}/on/graphql/query", node_url());
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body("query { blocks(last: 1) { header { height } } }")
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        bail!("chain height failed ({status}): {body}");
    }
    let parsed: serde_json::Value = serde_json::from_str(&body)?;
    parsed["blocks"][0]["header"]["height"]
        .as_u64()
        .context("chain height response had no block")
}

pub async fn proposal_ttl() -> Result<u64> {
    query_contract(Contract::Proposals, "proposal_ttl", encode(&())?).await
}

/// Free read against `knot-registry`.
pub async fn query<R>(fn_name: &str, args_bytes: Vec<u8>) -> Result<R>
where
    R: Archive,
    R::Archived: Deserialize<R, Infallible> + for<'b> CheckBytes<DefaultValidator<'b>>,
{
    query_contract(Contract::Registry, fn_name, args_bytes).await
}

pub struct WriteResult {
    pub stdout: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Panic,
    Ok,
    Unknown,
}

/// Strip CSI/OSC ANSI sequences so progress spinners don't garble the UI log.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for n in chars.by_ref() {
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                for n in chars.by_ref() {
                    if n == '\u{7}' || n == '\u{1b}' {
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

/// rusk-wallet redraws progress with `\r`; keep the last segment per line so
/// the captured log is readable end-to-end instead of a half-overwritten mess.
pub fn normalize_wallet_log(raw: &str) -> String {
    let stripped = strip_ansi(raw);
    let mut lines = Vec::new();
    for chunk in stripped.split('\n') {
        let last = chunk.split('\r').next_back().unwrap_or("").trim_end();
        lines.push(last.to_string());
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

pub fn classify_write(log: &str) -> WriteOutcome {
    if log.contains("Panic:") || log.contains("panic:") {
        WriteOutcome::Panic
    } else if log.contains("Transaction propagated")
        || log.contains("Transaction sent")
        || log.contains("included into a block")
        || log.contains("Preverify success")
    {
        WriteOutcome::Ok
    } else {
        WriteOutcome::Unknown
    }
}

/// Human status for the UI status row.
pub fn tx_status_label(outcome: WriteOutcome, log: &str) -> &'static str {
    match outcome {
        WriteOutcome::Panic => "failed",
        WriteOutcome::Ok => {
            if log.contains("included into a block") {
                "confirmed"
            } else if log.contains("Transaction propagated") {
                "propagated"
            } else {
                // Preverify success / transaction sent — submitted but not yet in a block.
                "submitted"
            }
        }
        WriteOutcome::Unknown => "unknown",
    }
}

pub fn panic_line(log: &str) -> Option<String> {
    log.lines()
        .find(|l| l.contains("Panic:") || l.contains("panic:"))
        .map(|l| l.trim().to_string())
}

fn looks_like_tx_hash(s: &str) -> bool {
    (s.len() == 64 || s.len() == 66)
        && s.trim_start_matches("0x")
            .chars()
            .all(|c| c.is_ascii_hexdigit())
        && s.trim_start_matches("0x").len() == 64
}

/// Best-effort tx id from wallet / explorer lines in the captured log.
pub fn extract_tx_hash(log: &str) -> Option<String> {
    for line in log.lines() {
        if let Some(idx) = line.find("?id=") {
            let rest = &line[idx + 4..];
            let hash: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
            if looks_like_tx_hash(&hash) {
                return Some(hash);
            }
        }
        for key in ["TX:", "Tx:", "tx:", "hash:", "Hash:"] {
            if let Some(rest) = line.split(key).nth(1) {
                let token = rest
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches(|c: char| !c.is_ascii_hexdigit() && c != 'x');
                if looks_like_tx_hash(token) {
                    return Some(token.trim_start_matches("0x").to_string());
                }
            }
        }
    }
    for word in log.split_whitespace() {
        let token = word.trim_matches(|c: char| !c.is_ascii_hexdigit() && c != 'x');
        if looks_like_tx_hash(token) {
            return Some(token.trim_start_matches("0x").to_string());
        }
    }
    None
}

pub fn submit_call_to(which: Contract, fn_name: &str, args_bytes: &[u8]) -> Result<WriteResult> {
    let id = contract_id_hex(which)?;
    let id = id.trim_start_matches("0x").to_ascii_lowercase();
    if id.len() != 64 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("contract id must be 32-byte hex, got len={}", id.len());
    }
    let args_hex = hex::encode(args_bytes);

    let wallet_password = secrets::wallet_password()?;
    let wallet = WalletOpts::from_env()?;
    // The password is on this one child only: `latch_env` took it out of our
    // own environment, so nothing else we spawn inherits it.
    let output = Command::new("rusk-wallet")
        .args(contract_call_args(&id, fn_name, &args_hex, &wallet))
        .env("RUSK_WALLET_PWD", &*wallet_password)
        .output()
        .context(
            "failed to spawn rusk-wallet — install the rusk-wallet CLI and ensure it is on PATH",
        )?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let combined = normalize_wallet_log(&format!("{stdout}\n{stderr}"));
    if !output.status.success() {
        bail!("rusk-wallet contract-call failed:\n{combined}");
    }
    Ok(WriteResult { stdout: combined })
}

/// Optional wallet settings for `rusk-wallet contract-call`. Each comes from a
/// flag, else the environment: sender address (profile) `--wallet-address` /
/// `KNOT_RUSK_ADDRESS`, `--gas-limit` / `KNOT_RUSK_GAS_LIMIT`, `--gas-price` /
/// `KNOT_RUSK_GAS_PRICE`, wallet directory `--wallet-dir` / `KNOT_RUSK_WALLET_DIR`.
/// Unset means rusk-wallet's own default (profile 0's public account, gas limit
/// 2e9, price 1, `$HOME/.dusk/rusk-wallet`). The network stays `testnet`.
/// `node_url` is set only when the node was overridden, so writes use the node
/// the reads use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalletOpts {
    pub address: Option<String>,
    pub gas_limit: Option<u64>,
    pub gas_price: Option<u64>,
    pub wallet_dir: Option<String>,
    pub node_url: Option<String>,
}

static WALLET_FLAGS: std::sync::OnceLock<WalletOpts> = std::sync::OnceLock::new();

/// Records the wallet flags once at startup; they win over the environment.
pub fn set_wallet_flags(flags: WalletOpts) {
    let _ = WALLET_FLAGS.set(flags);
}

impl WalletOpts {
    pub fn from_env() -> Result<Self> {
        let mut opts = Self::from_lookup(|key| std::env::var(key).ok())?;
        if let Some(flags) = WALLET_FLAGS.get() {
            opts.address = flags.address.clone().or(opts.address);
            opts.gas_limit = flags.gas_limit.or(opts.gas_limit);
            opts.gas_price = flags.gas_price.or(opts.gas_price);
            opts.wallet_dir = flags.wallet_dir.clone().or(opts.wallet_dir);
        }
        opts.node_url = knot_tool::network::node_url_override().map(str::to_string);
        Ok(opts)
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let text = |key: &str| {
            get(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let number = |key: &str| -> Result<Option<u64>> {
            text(key)
                .map(|v| {
                    v.parse::<u64>()
                        .with_context(|| format!("{key} must be a whole number"))
                })
                .transpose()
        };
        Ok(Self {
            address: text("KNOT_RUSK_ADDRESS"),
            gas_limit: number("KNOT_RUSK_GAS_LIMIT")?,
            gas_price: number("KNOT_RUSK_GAS_PRICE")?,
            wallet_dir: text("KNOT_RUSK_WALLET_DIR"),
            node_url: None,
        })
    }
}

/// argv for `rusk-wallet`, with `--address` / `--gas-limit` / `--gas-price` only when set.
pub fn contract_call_args(
    id: &str,
    fn_name: &str,
    args_hex: &str,
    wallet: &WalletOpts,
) -> Vec<String> {
    let mut args: Vec<String> = ["--network", "testnet"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if let Some(dir) = &wallet.wallet_dir {
        args.extend(["--wallet-dir".to_string(), dir.clone()]);
    }
    if let Some(node) = &wallet.node_url {
        args.extend([
            "--state".to_string(),
            node.clone(),
            "--prover".to_string(),
            node.clone(),
        ]);
    }
    args.push("contract-call".to_string());
    if let Some(address) = &wallet.address {
        args.extend(["--address".to_string(), address.clone()]);
    }
    args.extend([
        "--contract-id".to_string(),
        id.to_string(),
        "--fn-name".to_string(),
        fn_name.to_string(),
        "--fn-args".to_string(),
        args_hex.to_string(),
    ]);
    if let Some(limit) = wallet.gas_limit {
        args.extend(["--gas-limit".to_string(), limit.to_string()]);
    }
    if let Some(price) = wallet.gas_price {
        args.extend(["--gas-price".to_string(), price.to_string()]);
    }
    args
}

/// Broadcast against `knot-registry`.
pub fn submit_call(fn_name: &str, args_bytes: &[u8]) -> Result<WriteResult> {
    submit_call_to(Contract::Registry, fn_name, args_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_strips_cr_progress_and_ansi() {
        let raw = "Attempt\rPreverify success!\n\x1b[32mTransaction propagated!\x1b[0m\n";
        let n = normalize_wallet_log(raw);
        assert!(n.contains("Preverify success!"));
        assert!(n.contains("Transaction propagated!"));
        assert!(!n.contains('\u{1b}'));
        assert!(!n.contains("Attempt"));
    }

    #[test]
    fn extract_hash_from_explorer_url() {
        let log = "open https://apps.testnet.dusk.network/explorer/transactions/transaction/?id=abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789\n";
        assert_eq!(
            extract_tx_hash(log).as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
        );
    }

    #[test]
    fn tx_status_label_propagated_not_confirmed() {
        assert_eq!(
            classify_write("Transaction propagated!\n"),
            WriteOutcome::Ok
        );
        assert_eq!(
            tx_status_label(WriteOutcome::Ok, "Transaction propagated!"),
            "propagated"
        );
    }

    #[test]
    fn tx_status_label_preverify_is_submitted() {
        assert_eq!(
            tx_status_label(WriteOutcome::Ok, "Preverify success!\n"),
            "submitted"
        );
    }

    #[test]
    fn tx_status_label_sent_is_submitted() {
        assert_eq!(
            tx_status_label(WriteOutcome::Ok, "Transaction sent to network\n"),
            "submitted"
        );
    }

    #[test]
    fn tx_status_label_block_inclusion_is_confirmed() {
        assert_eq!(
            tx_status_label(
                WriteOutcome::Ok,
                "Transaction included into a block at height 42\n"
            ),
            "confirmed"
        );
    }

    #[test]
    fn tx_status_label_panic_is_failed() {
        assert_eq!(
            tx_status_label(WriteOutcome::Panic, "Panic: nope"),
            "failed"
        );
    }

    #[test]
    fn wallet_opts_unset_keep_rusk_wallet_defaults() {
        let opts = WalletOpts::from_lookup(|_| None).unwrap();
        assert_eq!(opts, WalletOpts::default());
        let args = contract_call_args("ab", "f", "00", &opts);
        assert_eq!(
            args.join(" "),
            "--network testnet contract-call --contract-id ab --fn-name f --fn-args 00"
        );
    }

    #[test]
    fn wallet_opts_from_env_add_address_and_gas() {
        let opts = WalletOpts::from_lookup(|key| match key {
            "KNOT_RUSK_ADDRESS" => Some("zoMd".into()),
            "KNOT_RUSK_GAS_LIMIT" => Some("500000000".into()),
            "KNOT_RUSK_GAS_PRICE" => Some(" 2000 ".into()),
            _ => None,
        })
        .unwrap();
        let args = contract_call_args("ab", "f", "00", &opts);
        assert_eq!(
            args.join(" "),
            "--network testnet contract-call --address zoMd --contract-id ab --fn-name f --fn-args 00 --gas-limit 500000000 --gas-price 2000"
        );
    }

    #[test]
    fn wallet_dir_and_node_go_before_the_subcommand() {
        let opts = WalletOpts {
            wallet_dir: Some("/w".into()),
            node_url: Some("http://127.0.0.1:8080".into()),
            ..WalletOpts::default()
        };
        let args = contract_call_args("ab", "f", "00", &opts);
        assert_eq!(
            args.join(" "),
            "--network testnet --wallet-dir /w --state http://127.0.0.1:8080 --prover http://127.0.0.1:8080 contract-call --contract-id ab --fn-name f --fn-args 00"
        );
    }

    #[test]
    fn wallet_dir_comes_from_the_environment() {
        let opts =
            WalletOpts::from_lookup(|key| (key == "KNOT_RUSK_WALLET_DIR").then(|| " /w ".into()))
                .unwrap();
        assert_eq!(opts.wallet_dir.as_deref(), Some("/w"));
    }

    #[test]
    fn wallet_opts_refuse_a_bad_number() {
        let err =
            WalletOpts::from_lookup(|key| (key == "KNOT_RUSK_GAS_PRICE").then(|| "lots".into()));
        assert!(err.is_err());
    }

    #[test]
    fn tx_status_label_unknown_outcome() {
        assert_eq!(tx_status_label(WriteOutcome::Unknown, ""), "unknown");
    }
}
