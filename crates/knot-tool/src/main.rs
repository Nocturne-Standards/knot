// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Nocturne Standards

//! `knot-tool` — local signing tool + web UI for exercising
//! `knot-registry` against the real Dusk testnet. See README.md.
//!
//! Every identity's secret key stays inside this process (or the encrypted
//! local keystore file) — the web UI never receives one, and every chain
//! interaction is hard-locked to testnet. See README.md's security section.

extern crate alloc;

mod chain;
mod keystore;
mod loopback;
mod proposals_types;
mod registry_types;
mod rpc;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use dusk_bytes::Serializable;
use dusk_core::abi::ContractId;
use dusk_core::signatures::bls::PublicKey as BlsPublicKey;
use knot_tool::out::{self, CliError, ErrorKind};
use knot_tool::secrets;
use knot_tool::{blob, bls, collector_client, diagnose, evm, membership, mock_ledger, say};
use serde_json::{Value, json};

use proposals_types::call_types::{
    ApproveArgs, CancelProposalArgs, ProposalStatus, ProposalView, ProposeArgs,
};
use registry_types::call_types::{
    CancelPendingArgs, ChangeAccountArgs, CreateAccountArgs, MultisigAccountView, SetTimelockArgs,
    SignatureEntry, VerifyQuorumAggregateArgs, VerifyQuorumArgs,
};

#[derive(Parser)]
#[command(
    name = "knot-tool",
    about = "Local signing tool for knot-registry (testnet only)",
    version
)]
struct Cli {
    /// Identity store path.
    #[arg(long, global = true)]
    store: Option<PathBuf>,

    /// Output format. `json` prints one envelope line on stdout and moves
    /// human text out of the way. Defaults to `KNOT_FORMAT`, then `text`.
    #[arg(long, global = true, value_enum)]
    format: Option<FormatArg>,

    /// Same as `--format json`.
    #[arg(long, global = true, conflicts_with = "format")]
    json: bool,

    #[command(flatten)]
    secrets: SecretFlags,

    #[command(flatten)]
    chain: ChainFlags,

    #[command(subcommand)]
    cmd: Cmd,
}

/// Where each password comes from. No flag takes the password itself, so it
/// never reaches argv. At most one source per secret. `--*-fd` is Unix only.
/// Password files must be mode 0600 or tighter.
#[derive(clap::Args, Default)]
struct SecretFlags {
    /// Read the identity store password from one line on stdin.
    #[arg(long, global = true, conflicts_with_all = ["password_fd", "password_file"])]
    password_stdin: bool,
    /// Read the identity store password from one line on this open fd (3 or higher).
    #[arg(long, global = true, value_name = "N", conflicts_with_all = ["password_stdin", "password_file"])]
    password_fd: Option<i32>,
    /// Read the identity store password from the first line of this file (mode 0600).
    #[arg(long, global = true, value_name = "PATH", conflicts_with_all = ["password_stdin", "password_fd"])]
    password_file: Option<PathBuf>,

    /// Read the new store password (`init`, `change-password`) from stdin.
    #[arg(long, global = true, conflicts_with_all = ["new_password_fd", "new_password_file"])]
    new_password_stdin: bool,
    /// Read the new store password from this open fd.
    #[arg(long, global = true, value_name = "N", conflicts_with_all = ["new_password_stdin", "new_password_file"])]
    new_password_fd: Option<i32>,
    /// Read the new store password from this file (mode 0600).
    #[arg(long, global = true, value_name = "PATH", conflicts_with_all = ["new_password_stdin", "new_password_fd"])]
    new_password_file: Option<PathBuf>,

    /// Read the rusk-wallet keystore password from stdin.
    #[arg(long, global = true, conflicts_with_all = ["wallet_password_fd", "wallet_password_file"])]
    wallet_password_stdin: bool,
    /// Read the rusk-wallet keystore password from this open fd.
    #[arg(long, global = true, value_name = "N", conflicts_with_all = ["wallet_password_stdin", "wallet_password_file"])]
    wallet_password_fd: Option<i32>,
    /// Read the rusk-wallet keystore password from this file (mode 0600).
    #[arg(long, global = true, value_name = "PATH", conflicts_with_all = ["wallet_password_stdin", "wallet_password_fd"])]
    wallet_password_file: Option<PathBuf>,
}

impl SecretFlags {
    fn sources(&self) -> Result<secrets::Sources, CliError> {
        Ok(secrets::Sources {
            store: secrets::source_from_flags(
                "store",
                self.password_stdin,
                self.password_fd,
                self.password_file.as_deref(),
            )?,
            new: secrets::source_from_flags(
                "new",
                self.new_password_stdin,
                self.new_password_fd,
                self.new_password_file.as_deref(),
            )?,
            wallet: secrets::source_from_flags(
                "wallet",
                self.wallet_password_stdin,
                self.wallet_password_fd,
                self.wallet_password_file.as_deref(),
            )?,
        })
    }
}

/// Node and wallet settings. Each flag beats its environment variable; defaults
/// are unchanged. The network stays testnet.
#[derive(clap::Args, Default)]
struct ChainFlags {
    /// Node base URL for reads and, via --state/--prover, for writes. `https://`
    /// or `http://` on loopback. Env: `KNOT_NODE_URL`.
    #[arg(long, global = true, value_name = "URL")]
    node_url: Option<String>,
    /// rusk-wallet data directory. Env: `KNOT_RUSK_WALLET_DIR`.
    #[arg(long, global = true, value_name = "PATH")]
    wallet_dir: Option<String>,
    /// rusk-wallet address (profile) that pays gas. Env: `KNOT_RUSK_ADDRESS`.
    #[arg(long, global = true, value_name = "ADDRESS")]
    wallet_address: Option<String>,
    /// Gas limit for chain writes. Env: `KNOT_RUSK_GAS_LIMIT`.
    #[arg(long, global = true, value_name = "N")]
    gas_limit: Option<u64>,
    /// Gas price (LUX) for chain writes. Env: `KNOT_RUSK_GAS_PRICE`.
    #[arg(long, global = true, value_name = "N")]
    gas_price: Option<u64>,
}

impl ChainFlags {
    fn apply(&self) -> Result<(), CliError> {
        let node = self.node_url.clone().or_else(|| {
            std::env::var("KNOT_NODE_URL")
                .ok()
                .filter(|v| !v.trim().is_empty())
        });
        if let Some(url) = node {
            knot_tool::network::set_node_url_override(&url)
                .map_err(|m| CliError::new(ErrorKind::Usage, m))?;
            out::note_err(format!(
                "warning: node URL overridden: {}",
                knot_tool::network::node_url()
            ));
        }
        chain::set_wallet_flags(chain::WalletOpts {
            address: self.wallet_address.clone(),
            gas_limit: self.gas_limit,
            gas_price: self.gas_price,
            wallet_dir: self.wallet_dir.clone(),
            node_url: None,
        });
        Ok(())
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum FormatArg {
    Text,
    Json,
}

#[derive(Subcommand)]
enum Cmd {
    /// First-run setup: create the local identity store if missing (prompts
    /// for a new password twice), optionally with a first identity. If the
    /// store already exists, just unlock-checks it and prints a summary.
    Init {
        /// Optional first identity to create when the store is being
        /// created fresh. Ignored (with a note) if the store already exists.
        #[arg(long)]
        name: Option<String>,
    },
    /// Re-encrypt the identity store under a new password. Asks for the
    /// current password (or `KNOT_PWD` with `KNOT_ALLOW_ENV_PWD=1`), then
    /// always prompts twice for the new one; the new one is never read from env.
    ChangePassword,
    /// Manage local BLS "member" identities.
    Identity {
        #[command(subcommand)]
        cmd: IdentityCmd,
    },
    /// Create or query a knot-registry account.
    Account {
        #[command(subcommand)]
        cmd: AccountCmd,
    },
    /// Individual-signature quorum flow (verify_quorum).
    Quorum {
        #[command(subcommand)]
        cmd: QuorumCmd,
    },
    /// Aggregate-signature quorum flow (verify_quorum_aggregate).
    QuorumAgg {
        #[command(subcommand)]
        cmd: QuorumAggCmd,
    },
    /// Governance: replace an account's members/threshold (change_account).
    ChangeAccount {
        #[command(subcommand)]
        cmd: ChangeAccountCmd,
    },
    /// On-chain propose → approve → finalize (`knot-proposals`).
    Proposal {
        #[command(subcommand)]
        cmd: ProposalCmd,
    },
    /// Topology B: file / BYO-channel ProposalBlob (QR deferred).
    Blob {
        #[command(subcommand)]
        cmd: BlobCmd,
    },
    /// Party-finder roster on the collector (off-chain rendezvous only).
    Party {
        #[command(subcommand)]
        cmd: PartyCmd,
    },
    /// DuskEVM: publish the member set to `KnotEvmRoot` and sign actions it accepts
    /// (testnet only, not audited yet).
    Evm {
        #[command(subcommand)]
        cmd: EvmCmd,
    },
    /// Serve the local web UI + RPC on 127.0.0.1.
    ///
    /// Requires `DEMO_MODE=mock` (in-process MockLedger for account/proposal APIs)
    /// or `DEMO_MODE=testnet` (live chain path). Unset or unknown values refuse start.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8877")]
        bind: String,
    },
    /// Sign a 32-byte digest the integrator already domain-separated.
    /// Prints the domain and the digest, then requires `--confirm`.
    /// Refuses a text message.
    SignDigest {
        #[arg(long)]
        signer: String,
        /// 64 hex chars (optional 0x). Any other length is refused.
        #[arg(long)]
        digest: String,
        /// Label of the domain that produced the digest. Printed, not hashed again.
        #[arg(long)]
        domain: String,
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Subcommand)]
enum IdentityCmd {
    New {
        name: String,
    },
    List,
    /// Print a local identity's public key (base58 + hex) for sharing.
    Export {
        name: String,
    },
    /// Import a foreign public key as a pk-only identity (cannot sign).
    ImportPk {
        name: String,
        /// Base58 or 96-byte hex compressed BLS public key.
        pk: String,
    },
}

#[derive(Subcommand)]
enum AccountCmd {
    Create {
        /// Member identity name (repeatable, in order).
        #[arg(long = "member", required = true)]
        members: Vec<String>,
        #[arg(long)]
        threshold: u32,
    },
    Query {
        account_id: u64,
    },
    /// Free-read scalars only (threshold/nonce/members_len) — no BLS keys.
    Meta {
        account_id: u64,
    },
    /// Free-read raw 96-byte member public keys.
    Keys {
        account_id: u64,
    },
    /// Free-read next account id the contract will allocate.
    NextId,
    /// Scan registry accounts `0..min(next_id, limit)` and print summaries.
    List {
        #[arg(long, default_value_t = 64)]
        limit: u64,
    },
    /// Raise or lower this account's delay (quorum of current members).
    SetTimelock {
        #[arg(long)]
        account: u64,
        #[arg(long)]
        blocks: u64,
        #[arg(long = "signer", required = true)]
        signers: Vec<String>,
        #[arg(long)]
        confirm: bool,
    },
    ExecutePending {
        #[arg(long)]
        account: u64,
    },
    CancelPending {
        #[arg(long)]
        account: u64,
        #[arg(long = "signer", required = true)]
        signers: Vec<String>,
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Subcommand)]
enum QuorumCmd {
    /// Broadcast verify_quorum as a real transaction (no return value surfaced).
    Submit {
        #[arg(long)]
        account: u64,
        #[arg(long)]
        msg: String,
        /// Interpret --msg as hex instead of UTF-8 text.
        #[arg(long)]
        hex: bool,
        /// Signer identity name (repeatable, must meet the account's threshold).
        #[arg(long = "signer", required = true)]
        signers: Vec<String>,
        /// Required — show fingerprint first, then re-run with `--confirm`.
        #[arg(long)]
        confirm: bool,
    },
    /// Free RUES read of verify_quorum — returns the on-chain bool (diagnostic).
    Check {
        #[arg(long)]
        account: u64,
        #[arg(long)]
        msg: String,
        #[arg(long)]
        hex: bool,
        #[arg(long = "signer", required = true)]
        signers: Vec<String>,
    },
    /// Off-chain diagnose — membership/verify counters + member key dump.
    Diagnose {
        #[arg(long)]
        account: u64,
        #[arg(long)]
        msg: String,
        #[arg(long)]
        hex: bool,
        #[arg(long = "signer", required = true)]
        signers: Vec<String>,
    },
}

#[derive(Subcommand)]
enum QuorumAggCmd {
    /// Broadcast verify_quorum_aggregate as a real transaction.
    Submit {
        #[arg(long)]
        account: u64,
        #[arg(long)]
        msg: String,
        #[arg(long)]
        hex: bool,
        #[arg(long = "signer", required = true)]
        signers: Vec<String>,
        /// Required — show fingerprint first, then re-run with `--confirm`.
        #[arg(long)]
        confirm: bool,
    },
    /// Free RUES read of verify_quorum_aggregate — returns the on-chain bool.
    Check {
        #[arg(long)]
        account: u64,
        #[arg(long)]
        msg: String,
        #[arg(long)]
        hex: bool,
        #[arg(long = "signer", required = true)]
        signers: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ChangeAccountCmd {
    Submit {
        #[arg(long)]
        account: u64,
        #[arg(long = "new-member", required = true)]
        new_members: Vec<String>,
        #[arg(long)]
        new_threshold: u32,
        /// Must be a quorum of the account's *current* members.
        #[arg(long = "signer", required = true)]
        signers: Vec<String>,
        /// Bypass the broken `account` free-read by supplying the nonce
        /// directly (0 for a never-changed account). Diagnostic only —
        /// wrong nonce will fail the on-chain quorum/message check.
        #[arg(long)]
        nonce: Option<u64>,
        /// Required — show fingerprint first, then re-run with `--confirm`.
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Subcommand)]
enum ProposalCmd {
    /// Owner-only: wire proposals contract to the live registry ContractId.
    InitRegistry,
    /// Open a structured proposal (target + function + args → §4a digest).
    Create {
        #[arg(long)]
        account: u64,
        #[arg(long)]
        target: String,
        #[arg(long)]
        function: String,
        /// Call args as hex (rkyv payload), or empty.
        #[arg(long, default_value = "")]
        args_hex: String,
        /// Block height. `0` means `now + min(proposal_ttl, 100)`.
        #[arg(long, default_value_t = 0)]
        deadline: u64,
        /// Caller uniquifier (v3); CSPRNG default when omitted.
        #[arg(long)]
        nonce: Option<u64>,
    },
    /// Approve with one local signing identity (recomputes digest + shows intent).
    Approve {
        #[arg(long)]
        id: u64,
        #[arg(long)]
        signer: String,
        /// Refuse to sign unless this full digest hex matches recomputed intent.
        #[arg(long)]
        expect_digest: Option<String>,
        /// Required — print fingerprint first (omit this flag), then re-run with `--confirm`.
        #[arg(long)]
        confirm: bool,
    },
    /// Free-read proposal view / status.
    Status {
        #[arg(long)]
        id: u64,
    },
    /// Finalize when approvals meet the registry account threshold.
    Finalize {
        #[arg(long)]
        id: u64,
    },
    Execute {
        #[arg(long)]
        id: u64,
    },
    Cancel {
        #[arg(long)]
        id: u64,
        #[arg(long = "signer", required = true)]
        signers: Vec<String>,
        #[arg(long)]
        confirm: bool,
    },
    /// Free-read next proposal id.
    NextId,
}

#[derive(Subcommand)]
enum BlobCmd {
    /// Create an empty ProposalBlob JSON file (no partials yet).
    Create {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 1)]
        chain_id: u64,
        #[arg(long)]
        committee_id: u64,
        /// Caller uniquifier (v3); CSPRNG default when omitted.
        #[arg(long)]
        nonce: Option<u64>,
        #[arg(long)]
        target: String,
        #[arg(long)]
        function: String,
        #[arg(long, default_value = "")]
        args_hex: String,
        #[arg(long, default_value_t = 0)]
        deadline: u64,
        #[arg(long)]
        threshold: u32,
        #[arg(long)]
        summary: Option<String>,
    },
    /// Recompute digest + print canonical intent (refuses on mismatch).
    Show { file: PathBuf },
    /// Gate + add one local `sign_multisig` partial; write updated file.
    ///
    /// Local mode: `--file`/`--out` (unchanged).
    ///
    /// Collector mode: `--collector` + `--id` pull the proposal, sign, and
    /// POST the partial back — `--out` then optionally writes a local copy
    /// of the server's merged blob too.
    Sign {
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        signer: String,
        #[arg(long)]
        out: Option<PathBuf>,
        /// Collector base URL (falls back to KNOT_COLLECTOR_URL). Presence
        /// of this flag (or the env var) switches to collector mode.
        #[arg(long)]
        collector: Option<String>,
        /// Proposal id on the collector — required in collector mode.
        #[arg(long)]
        id: Option<String>,
        /// Required — show fingerprint first, then re-run with `--confirm`.
        #[arg(long)]
        confirm: bool,
    },
    /// Aggregate partials (threshold must be met); print keys + aggregate hex.
    Aggregate { file: PathBuf },
    /// Aggregate + submit `verify_quorum_aggregate` as one testnet tx.
    SubmitAgg {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        account: u64,
    },
    /// Print out-of-band full-digest fingerprint (hex + 24 fingerprint words).
    Fingerprint { file: PathBuf },
    /// POST a local blob file to the collector; prints the content-addressed id.
    Push {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        collector: Option<String>,
    },
    /// GET a proposal from the collector by id; writes it as a local blob file.
    Pull {
        #[arg(long)]
        id: String,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        collector: Option<String>,
    },
}

#[derive(Subcommand)]
enum EvmCmd {
    /// Sign the bootstrap message for `publish_bootstrap_root` and add the partial to `--file`.
    /// Account members, threshold and nonce are read from the registry named by KNOT_REGISTRY_ID.
    BootstrapSign {
        #[arg(long)]
        account: u64,
        /// `KnotEvmRoot` address (20-byte hex) the registry is configured to send to.
        #[arg(long)]
        receiver: String,
        #[arg(long)]
        signer: String,
        /// Partial file (public data). Created if missing, else merged.
        #[arg(long)]
        file: PathBuf,
        /// Required — preview first, then re-run with `--confirm`.
        #[arg(long)]
        confirm: bool,
    },
    /// Check the partials (threshold, signatures) and submit `publish_bootstrap_root`.
    BootstrapSubmit {
        #[arg(long)]
        file: PathBuf,
        /// Required — preview first, then re-run with `--confirm`.
        #[arg(long)]
        confirm: bool,
    },
    /// Sign `KnotEvmRoot.actionMessage` for `checkAction` and add the partial to `--file`.
    ActionSign {
        #[arg(long)]
        account: u64,
        /// `KnotEvmRoot` address (20-byte hex).
        #[arg(long)]
        root: String,
        /// DuskEVM chain id (`block.chainid`). Defaults to testnet's, from the
        /// network data.
        #[arg(long)]
        evm_chain: Option<u64>,
        /// `KnotEvmRoot.rotationNonce(account)` right now.
        #[arg(long)]
        rotation_nonce: u64,
        /// Address that will call `checkAction` (`msg.sender`).
        #[arg(long)]
        consumer: String,
        /// 32-byte action digest (64 hex chars).
        #[arg(long)]
        digest: String,
        #[arg(long)]
        signer: String,
        /// Partial file (public data). Created if missing, else merged.
        #[arg(long)]
        file: PathBuf,
        /// Required — preview first, then re-run with `--confirm`.
        #[arg(long)]
        confirm: bool,
    },
    /// Aggregate the action partials and print the `cast send ... checkAction` arguments.
    ActionArgs {
        #[arg(long)]
        file: PathBuf,
    },
}

#[derive(Subcommand)]
enum PartyCmd {
    /// List the party-finder roster.
    List {
        #[arg(long)]
        collector: Option<String>,
    },
    /// Sign up (or refresh, if `--pk` already present) on the roster.
    Signup {
        #[arg(long)]
        name: String,
        /// Base58 or 96-byte hex compressed BLS public key.
        #[arg(long)]
        pk: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        collector: Option<String>,
    },
}

/// Prompting needs a terminal. With none and no source, fail instead of hanging.
fn require_tty(what: &str) -> Result<()> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return Ok(());
    }
    Err(secrets::no_tty_error(what).into())
}

/// The store password: flag source, then latched env, then a prompt.
fn store_password() -> Result<zeroize::Zeroizing<String>> {
    if let Some(pwd) = secrets::store_password()? {
        return Ok(pwd);
    }
    require_tty("identity store")?;
    let pwd =
        rpassword::prompt_password("Identity store password: ").context("reading password")?;
    Ok(zeroize::Zeroizing::new(pwd))
}

/// For `serve` (rpc.rs), which keeps the password for the process lifetime.
fn prompt_password() -> Result<zeroize::Zeroizing<String>> {
    // Taken, not cloned: `serve` becomes the only holder of the password.
    if let Some(pwd) = secrets::take_store_password()? {
        return Ok(pwd);
    }
    store_password()
}

fn prompt_twice(first: &str, again: &str) -> Result<zeroize::Zeroizing<String>> {
    require_tty("new identity store")?;
    let pwd1 =
        zeroize::Zeroizing::new(rpassword::prompt_password(first).context("reading password")?);
    let pwd2 = zeroize::Zeroizing::new(
        rpassword::prompt_password(again).context("reading password confirmation")?,
    );
    if *pwd1 != *pwd2 {
        bail!("passwords did not match");
    }
    Ok(pwd1)
}

/// Like `store_password`, but for creating a brand-new store: the new-password
/// flag, then the store-password flag, then `KNOT_PWD` (latched, as `init` has
/// always allowed), then a prompt asked twice so a typo cannot lock the user out.
fn prompt_new_password() -> Result<zeroize::Zeroizing<String>> {
    if let Some(pwd) = secrets::first_store_password()? {
        return Ok(pwd);
    }
    prompt_twice("New identity store password: ", "Confirm password: ")
}

/// A replacement password: the new-password flag or a prompt asked twice.
/// Never the environment, so a scripted `KNOT_PWD` cannot silently become it.
fn prompt_replacement_password() -> Result<zeroize::Zeroizing<String>> {
    if let Some(pwd) = secrets::new_password()? {
        return Ok(pwd);
    }
    prompt_twice("New identity store password: ", "Confirm new password: ")
}

fn parse_digest32(text: &str) -> Result<[u8; 32]> {
    let raw = hex::decode(text.trim().trim_start_matches("0x")).context("digest is not hex")?;
    if raw.len() != 32 {
        bail!(
            "digest must be 32 bytes, got {} bytes. This command refuses a text message.",
            raw.len()
        );
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&raw);
    Ok(out)
}

/// Without `--confirm` the command stops with kind `confirm_required` (exit 4).
/// `preview` is what the user was just shown; it rides in `data.preview`.
fn require_cli_confirm(confirm: bool, preview: Value) -> Result<()> {
    if confirm {
        return Ok(());
    }
    Err(CliError::new(
        ErrorKind::ConfirmRequired,
        "refusing to sign without --confirm (preview the fingerprint first, then re-run with --confirm)",
    )
    .with_data(json!({ "preview": preview }))
    .into())
}

fn not_found(message: String) -> anyhow::Error {
    CliError::new(ErrorKind::NotFound, message).into()
}

fn digest_mismatch(message: &str) -> anyhow::Error {
    CliError::new(ErrorKind::DigestMismatch, message).into()
}

fn fingerprint_json(digest: &[u8; 32]) -> Value {
    json!({
        "hex": knot_encoding::digest_hex(digest),
        "words": knot_encoding::digest_mnemonic(digest),
        "safety_number": knot_encoding::digest_safety_number(digest),
    })
}

fn signing_preview(msg: &[u8]) -> Value {
    let (hex_digest, words, safety) = bls::message_fingerprint_display(msg);
    json!({
        "msg_len": msg.len(),
        "msg_hex": format!("0x{}", hex::encode(msg)),
        "fingerprint": { "hex": hex_digest, "words": words, "safety_number": safety },
    })
}

fn proposal_status_name(status: &ProposalStatus) -> &'static str {
    match status {
        ProposalStatus::Open => "Open",
        ProposalStatus::Executed => "Executed",
        ProposalStatus::Tombstoned => "Tombstoned",
        ProposalStatus::Queued => "Queued",
        ProposalStatus::Cancelled => "Cancelled",
    }
}

fn pk_json(pk: &BlsPublicKey) -> Value {
    json!({ "pk_base58": rpc::bs58_pk(pk), "pk_hex": hex::encode(pk.to_bytes()) })
}

fn identity_json(i: &keystore::Identity) -> Value {
    let mut v = pk_json(&i.pk);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("name".into(), json!(i.name));
        obj.insert(
            "kind".into(),
            json!(if i.is_pk_only() { "pk-only" } else { "signing" }),
        );
    }
    v
}

fn identities_json(identities: &[keystore::Identity]) -> Value {
    json!({ "identities": identities.iter().map(identity_json).collect::<Vec<_>>() })
}

fn account_json(account_id: u64, view: Option<&MultisigAccountView>) -> Value {
    let Some(v) = view else {
        return json!({ "found": false, "account_id": account_id });
    };
    json!({
        "found": true,
        "account_id": account_id,
        "threshold": v.threshold,
        "nonce": v.nonce,
        "timelock_blocks": v.timelock_blocks,
        "members_len": v.members.len(),
        "pending_execute_at": v.pending.as_ref().map(|p| p.execute_at),
        "members": v.members.iter().map(pk_json).collect::<Vec<_>>(),
    })
}

/// Print the canonical intent (text mode) and return the same facts as json.
fn print_intent_json(proposal: &knot_encoding::ProposalBlob) -> Result<Value> {
    blob::print_canonical_intent(proposal)?;
    blob::canonical_intent_json(proposal)
}

fn print_signing_fingerprint(msg: &[u8]) {
    let (digest_hex, mnemonic, safety) = bls::message_fingerprint_display(msg);
    say!("=== message to sign ===");
    say!("  msg_len: {}", msg.len());
    say!("  msg_hex: 0x{}", hex::encode(msg));
    say!("=== out-of-band fingerprint (compare with co-signers) ===");
    say!("  hex: {digest_hex}");
    say!("  fingerprint words (24, digest only, not a seed): {mnemonic}");
    say!("  safety-number: {safety}");
}

fn print_identity_summary(identities: &[keystore::Identity]) {
    say!(
        "{} identit{} in store:",
        identities.len(),
        if identities.len() == 1 { "y" } else { "ies" }
    );
    for i in identities {
        let kind = if i.is_pk_only() { "pk-only" } else { "signing" };
        say!("  {} [{kind}]: pk = {}", i.name, rpc::bs58_pk(&i.pk));
    }
}

fn load_store(
    path: &std::path::Path,
) -> Result<(Vec<keystore::Identity>, zeroize::Zeroizing<String>)> {
    let password = store_password()?;
    let identities = keystore::load(path, &password).map_err(|e| {
        // keystore reports a failed decrypt with these exact phrases.
        let text = format!("{e:#}");
        if text.contains("wrong password") {
            return CliError::new(ErrorKind::SecretWrong, text).into();
        }
        e
    })?;
    Ok((identities, password))
}

fn find_identity<'a>(
    identities: &'a [keystore::Identity],
    name: &str,
) -> Result<&'a keystore::Identity> {
    identities.iter().find(|i| i.name == name).ok_or_else(|| {
        not_found(format!(
            "no identity named '{name}' — run `identity new {name}` first"
        ))
    })
}

fn msg_bytes(msg: &str, hex_flag: bool) -> Result<Vec<u8>> {
    if hex_flag {
        Ok(hex::decode(msg.trim_start_matches("0x"))?)
    } else {
        Ok(msg.as_bytes().to_vec())
    }
}

/// A write's data, plus the failure to raise once everything else is printed.
struct WriteReport {
    data: Value,
    failure: Option<CliError>,
}

impl WriteReport {
    fn with(mut self, key: &str, value: Value) -> Self {
        if let Some(obj) = self.data.as_object_mut() {
            obj.insert(key.into(), value);
        }
        self
    }

    /// Ok(data) only when the wallet log shows a known good outcome; a panic is
    /// `contract_panic` (exit 6), an unreadable log is `internal`. Both keep the
    /// write log in `data`.
    fn into_result(self) -> Result<Value> {
        match self.failure {
            None => Ok(self.data),
            Some(e) => Err(e.with_data(self.data).into()),
        }
    }
}

fn print_write_result(label: &str, r: chain::WriteResult) -> WriteReport {
    let outcome = chain::classify_write(&r.stdout);
    let tag = match outcome {
        chain::WriteOutcome::Panic => "FAIL (contract panic)",
        chain::WriteOutcome::Ok => "tx included/propagated",
        chain::WriteOutcome::Unknown => "unknown (see log)",
    };
    say!("=== {label}: {tag} ===");
    if let Some(h) = chain::extract_tx_hash(&r.stdout) {
        say!("tx_hash: {h}");
    }
    say!("tx_status: {}", chain::tx_status_label(outcome, &r.stdout));
    if let Some(p) = chain::panic_line(&r.stdout) {
        say!("outcome: {p}");
    }
    say!("--- rusk-wallet log ---");
    say!("{}", r.stdout);
    let outcome_name = match outcome {
        chain::WriteOutcome::Panic => "panic",
        chain::WriteOutcome::Ok => "ok",
        chain::WriteOutcome::Unknown => "unknown",
    };
    let panic = chain::panic_line(&r.stdout);
    let failure = match outcome {
        chain::WriteOutcome::Ok => None,
        chain::WriteOutcome::Panic => Some(CliError::new(
            ErrorKind::ContractPanic,
            panic
                .clone()
                .unwrap_or_else(|| format!("{label}: contract panic")),
        )),
        chain::WriteOutcome::Unknown => Some(CliError::new(
            ErrorKind::Internal,
            format!("{label}: the wallet log shows no known outcome (see data.log)"),
        )),
    };
    WriteReport {
        data: json!({
            "label": label,
            "outcome": outcome_name,
            "tx_hash": chain::extract_tx_hash(&r.stdout),
            "tx_status": chain::tx_status_label(outcome, &r.stdout),
            "panic": panic,
            "log": r.stdout,
        }),
        failure,
    }
}

async fn fetch_account(account_id: u64) -> Result<Option<MultisigAccountView>> {
    let bytes = chain::encode(&account_id)?;
    chain::query("account", bytes).await
}

/// Surface off-chain diagnose counters; still free-read `verify_quorum` for comparison.
async fn print_quorum_free_read(
    label: &str,
    account_id: u64,
    args: &VerifyQuorumArgs,
    local_signer_hex: &[String],
) -> Result<Value> {
    let view = fetch_account(account_id).await?;
    let d = diagnose::diagnose_quorum(view.as_ref(), args);
    say!(
        "{label} diagnose: exists={}, threshold={}, members_len={}, member_matches={}, sigs_ok={}",
        d.exists,
        d.threshold,
        d.members_len,
        d.member_matches,
        d.sigs_ok
    );
    if d.member_matches > 0 && d.sigs_ok == 0 {
        out::note_out(
            "note: signatures did not verify locally — check message bytes and signer keys.",
        );
    }
    let mut members = Vec::new();
    for (i, k) in d.member_pk_bytes.iter().enumerate() {
        let hex_k = hex::encode(k);
        let local_hit = local_signer_hex.iter().any(|p| p == &hex_k);
        say!("  member[{i}] {hex_k} local_signer_match={local_hit}");
        members.push(json!({ "index": i, "pk_hex": hex_k, "local_signer_match": local_hit }));
    }
    let bytes = chain::encode(args)?;
    let (on_chain, on_chain_error) = match chain::query::<bool>("verify_quorum", bytes).await {
        Ok(passed) => {
            say!("{label} on-chain check => {passed}");
            (Some(passed), None)
        }
        Err(e) => {
            say!("{label} on-chain check failed: {e}");
            (None, Some(e.to_string()))
        }
    };
    Ok(json!({
        "diagnose": {
            "exists": d.exists,
            "threshold": d.threshold,
            "members_len": d.members_len,
            "member_matches": d.member_matches,
            "sigs_ok": d.sigs_ok,
            "members": members,
        },
        "on_chain": on_chain,
        "on_chain_error": on_chain_error,
    }))
}

/// Dotted command name for the envelope, e.g. `proposal.status`.
fn command_name(cmd: &Cmd) -> String {
    let (group, sub): (&str, Option<&str>) = match cmd {
        Cmd::Init { .. } => ("init", None),
        Cmd::ChangePassword => ("change-password", None),
        Cmd::Identity { cmd } => (
            "identity",
            Some(match cmd {
                IdentityCmd::New { .. } => "new",
                IdentityCmd::List => "list",
                IdentityCmd::Export { .. } => "export",
                IdentityCmd::ImportPk { .. } => "import-pk",
            }),
        ),
        Cmd::Account { cmd } => (
            "account",
            Some(match cmd {
                AccountCmd::Create { .. } => "create",
                AccountCmd::Query { .. } => "query",
                AccountCmd::Meta { .. } => "meta",
                AccountCmd::Keys { .. } => "keys",
                AccountCmd::NextId => "next-id",
                AccountCmd::List { .. } => "list",
                AccountCmd::SetTimelock { .. } => "set-timelock",
                AccountCmd::ExecutePending { .. } => "execute-pending",
                AccountCmd::CancelPending { .. } => "cancel-pending",
            }),
        ),
        Cmd::Quorum { cmd } => (
            "quorum",
            Some(match cmd {
                QuorumCmd::Submit { .. } => "submit",
                QuorumCmd::Check { .. } => "check",
                QuorumCmd::Diagnose { .. } => "diagnose",
            }),
        ),
        Cmd::QuorumAgg { cmd } => (
            "quorum-agg",
            Some(match cmd {
                QuorumAggCmd::Submit { .. } => "submit",
                QuorumAggCmd::Check { .. } => "check",
            }),
        ),
        Cmd::ChangeAccount { .. } => ("change-account", Some("submit")),
        Cmd::Proposal { cmd } => (
            "proposal",
            Some(match cmd {
                ProposalCmd::InitRegistry => "init-registry",
                ProposalCmd::Create { .. } => "create",
                ProposalCmd::Approve { .. } => "approve",
                ProposalCmd::Status { .. } => "status",
                ProposalCmd::Finalize { .. } => "finalize",
                ProposalCmd::Execute { .. } => "execute",
                ProposalCmd::Cancel { .. } => "cancel",
                ProposalCmd::NextId => "next-id",
            }),
        ),
        Cmd::Blob { cmd } => (
            "blob",
            Some(match cmd {
                BlobCmd::Create { .. } => "create",
                BlobCmd::Show { .. } => "show",
                BlobCmd::Sign { .. } => "sign",
                BlobCmd::Aggregate { .. } => "aggregate",
                BlobCmd::SubmitAgg { .. } => "submit-agg",
                BlobCmd::Fingerprint { .. } => "fingerprint",
                BlobCmd::Push { .. } => "push",
                BlobCmd::Pull { .. } => "pull",
            }),
        ),
        Cmd::Party { cmd } => (
            "party",
            Some(match cmd {
                PartyCmd::List { .. } => "list",
                PartyCmd::Signup { .. } => "signup",
            }),
        ),
        Cmd::SignDigest { .. } => ("sign-digest", None),
        Cmd::Evm { cmd } => (
            "evm",
            Some(match cmd {
                EvmCmd::BootstrapSign { .. } => "bootstrap-sign",
                EvmCmd::BootstrapSubmit { .. } => "bootstrap-submit",
                EvmCmd::ActionSign { .. } => "action-sign",
                EvmCmd::ActionArgs { .. } => "action-args",
            }),
        ),
        Cmd::Serve { .. } => ("serve", None),
    };
    match sub {
        Some(sub) => format!("{group}.{sub}"),
        None => group.to_string(),
    }
}

fn main() -> std::process::ExitCode {
    // Before any thread exists: the password variables leave the environment.
    secrets::latch_env();
    let env_format = std::env::var("KNOT_FORMAT").ok();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            // Help and version are not errors; clap prints them on stdout.
            if !e.use_stderr() {
                let _ = e.print();
                return std::process::ExitCode::SUCCESS;
            }
            let args: Vec<String> = std::env::args().collect();
            if out::argv_wants_json(&args, env_format.as_deref()) {
                out::set_json(true);
                let message = out::redact_password_values(&e.render().to_string(), &args);
                out::print_envelope(&out::error_envelope(
                    None,
                    ErrorKind::Usage,
                    message.trim_end(),
                    None,
                ));
            } else {
                let _ = e.print();
            }
            return std::process::ExitCode::from(ErrorKind::Usage.exit_code());
        }
    };
    let flag = cli.format.map(|f| match f {
        FormatArg::Text => out::Format::Text,
        FormatArg::Json => out::Format::Json,
    });
    let format = match out::resolve_format(flag, cli.json, env_format.as_deref()) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Error: {e}");
            return std::process::ExitCode::from(e.kind.exit_code());
        }
    };
    out::set_json(format == out::Format::Json);
    let command = command_name(&cli.cmd);

    // Every secret flag is read now, in the order store, new, wallet, before the
    // runtime opens its own descriptors and before any command runs. A stream
    // shared by two flags therefore always hands out its lines in that order.
    let loaded = cli
        .secrets
        .sources()
        .and_then(secrets::load_sources)
        .and_then(|()| cli.chain.apply())
        .map_err(anyhow::Error::new);
    if let Err(err) = loaded {
        return finish_error(&command, &err);
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Error: cannot start the async runtime: {e}");
            return std::process::ExitCode::from(ErrorKind::Internal.exit_code());
        }
    };
    let result = runtime.block_on(run(cli));
    secrets::wipe();
    match result {
        Ok(data) => {
            if out::is_json() {
                out::print_envelope(&out::success_envelope(&command, data));
            }
            std::process::ExitCode::SUCCESS
        }
        Err(err) => finish_error(&command, &err),
    }
}

fn finish_error(command: &str, err: &anyhow::Error) -> std::process::ExitCode {
    let (kind, message, data) = out::classify(err);
    if out::is_json() {
        out::print_envelope(&out::error_envelope(Some(command), kind, &message, data));
    } else {
        eprintln!("Error: {err:?}");
    }
    std::process::ExitCode::from(kind.exit_code())
}

async fn run(cli: Cli) -> Result<Value> {
    let store_path = match cli.store.clone() {
        Some(p) => p,
        None => keystore::resolve_default_path()?,
    };

    let data = match cli.cmd {
        Cmd::Init { name } => {
            if store_path.exists() {
                let (identities, _) = load_store(&store_path)?;
                say!("identity store already exists at {}", store_path.display());
                if let Some(name) = name
                    && !identities.iter().any(|i| i.name == name)
                {
                    out::note_out(format!(
                        "note: store already initialized — run `identity new {name}` to add it"
                    ));
                }
                print_identity_summary(&identities);
                let mut data = identities_json(&identities);
                data["created"] = json!(false);
                data["store"] = json!(store_path.display().to_string());
                data
            } else {
                let password = prompt_new_password()?;
                let mut identities = Vec::new();
                if let Some(name) = &name {
                    let identity = keystore::generate(name);
                    say!("{name}: pk = {}", rpc::bs58_pk(&identity.pk));
                    identities.push(identity);
                }
                keystore::save(&store_path, &password, &identities)?;
                say!("created identity store at {}", store_path.display());
                print_identity_summary(&identities);
                let mut data = identities_json(&identities);
                data["created"] = json!(true);
                data["store"] = json!(store_path.display().to_string());
                data
            }
        }

        Cmd::ChangePassword => {
            if !store_path.exists() {
                bail!("no identity store at {}", store_path.display());
            }
            let old_password = store_password()?;
            let new_password = prompt_replacement_password()?;
            let count = keystore::change_password(&store_path, &old_password, &new_password)?;
            say!(
                "re-encrypted {} ({count} identities) under the new password; the .bak copy was rewritten too",
                store_path.display()
            );
            json!({ "identities": count, "backup_rewritten": true })
        }

        Cmd::Identity { cmd } => match cmd {
            IdentityCmd::New { name } => {
                let (mut identities, password) = load_store(&store_path)?;
                if identities.iter().any(|i| i.name == name) {
                    bail!("identity '{name}' already exists");
                }
                let identity = keystore::generate(&name);
                say!("{name}: pk = {}", rpc::bs58_pk(&identity.pk));
                let data = identity_json(&identity);
                identities.push(identity);
                keystore::save(&store_path, &password, &identities)?;
                data
            }
            IdentityCmd::List => {
                let (identities, _) = load_store(&store_path)?;
                print_identity_summary(&identities);
                identities_json(&identities)
            }
            IdentityCmd::Export { name } => {
                let (identities, _) = load_store(&store_path)?;
                let id = find_identity(&identities, &name)?;
                use dusk_bytes::Serializable;
                say!("name: {}", id.name);
                say!(
                    "kind: {}",
                    if id.is_pk_only() {
                        "pk-only"
                    } else {
                        "signing"
                    }
                );
                say!("pk_base58: {}", rpc::bs58_pk(&id.pk));
                say!("pk_hex: {}", hex::encode(id.pk.to_bytes()));
                identity_json(id)
            }
            IdentityCmd::ImportPk { name, pk } => {
                let (mut identities, password) = load_store(&store_path)?;
                if identities.iter().any(|i| i.name == name) {
                    bail!("identity '{name}' already exists");
                }
                let parsed = keystore::parse_pk(&pk)?;
                let identity = keystore::from_pk_only(&name, parsed);
                say!("{name} [pk-only]: pk = {}", rpc::bs58_pk(&identity.pk));
                let data = identity_json(&identity);
                identities.push(identity);
                keystore::save(&store_path, &password, &identities)?;
                data
            }
        },

        Cmd::Account { cmd } => match cmd {
            AccountCmd::Create { members, threshold } => {
                let (identities, _) = load_store(&store_path)?;
                let member_pks: Vec<BlsPublicKey> = members
                    .iter()
                    .map(|name| find_identity(&identities, name).map(|i| i.pk))
                    .collect::<Result<_>>()?;
                let args = CreateAccountArgs {
                    members: member_pks,
                    threshold,
                };
                let bytes = chain::encode(&args)?;
                let result = chain::submit_call("create_account", &bytes)?;
                print_write_result("create_account", result).into_result()?
            }
            AccountCmd::Query { account_id } => {
                let bytes = chain::encode(&account_id)?;
                let view: Option<MultisigAccountView> = chain::query("account", bytes).await?;
                let data = account_json(account_id, view.as_ref());
                match view {
                    Some(v) => {
                        say!(
                            "account {account_id}: threshold={}, nonce={}, timelock_blocks={}",
                            v.threshold,
                            v.nonce,
                            v.timelock_blocks
                        );
                        if let Some(pending) = &v.pending {
                            say!("  pending execute_at={}", pending.execute_at);
                        }
                        for pk in &v.members {
                            say!("  member: {}", rpc::bs58_pk(pk));
                        }
                    }
                    None => say!("account {account_id}: not found"),
                }
                data
            }
            AccountCmd::Meta { account_id } => {
                let view = fetch_account(account_id).await?;
                let data = account_json(account_id, view.as_ref());
                match view {
                    Some(v) => say!(
                        "account_meta {account_id}: threshold={}, nonce={}, members_len={}, timelock_blocks={}, pending_execute_at={}",
                        v.threshold,
                        v.nonce,
                        v.members.len(),
                        v.timelock_blocks,
                        v.pending.as_ref().map(|p| p.execute_at).unwrap_or(0)
                    ),
                    None => say!("account_meta {account_id}: not found"),
                }
                data
            }
            AccountCmd::Keys { account_id } => {
                let view = fetch_account(account_id).await?;
                let data = match &view {
                    Some(v) => json!({
                        "found": true,
                        "account_id": account_id,
                        "members": v.members.iter().enumerate()
                            .map(|(i, pk)| json!({ "index": i, "pk_hex": hex::encode(pk.to_bytes()) }))
                            .collect::<Vec<_>>(),
                    }),
                    None => json!({ "found": false, "account_id": account_id }),
                };
                match view {
                    Some(v) => {
                        say!("member_key_bytes {account_id}: {} keys", v.members.len());
                        for (i, pk) in v.members.iter().enumerate() {
                            say!("  [{i}] {}", hex::encode(pk.to_bytes()));
                        }
                    }
                    None => say!("member_key_bytes {account_id}: not found"),
                }
                data
            }
            AccountCmd::NextId => {
                let bytes = chain::encode(&())?;
                let next: u64 = chain::query("next_account_id", bytes).await?;
                say!("next_account_id => {next}");
                json!({ "next_account_id": next })
            }
            AccountCmd::List { limit } => {
                let scan = limit.clamp(1, 256);
                let bytes = chain::encode(&())?;
                let next: u64 = chain::query("next_account_id", bytes).await?;
                let end = next.min(scan);
                say!("registry accounts 0..{end} (next_account_id={next}):");
                let mut accounts = Vec::new();
                for id in 0..end {
                    let bytes = chain::encode(&id)?;
                    let view: Option<MultisigAccountView> = chain::query("account", bytes).await?;
                    match view {
                        Some(v) => {
                            say!(
                                "  [{id}] threshold={} nonce={} delay={} members={}",
                                v.threshold,
                                v.nonce,
                                v.timelock_blocks,
                                v.members.len()
                            );
                            accounts.push(json!({
                                "id": id, "found": true, "threshold": v.threshold,
                                "nonce": v.nonce, "timelock_blocks": v.timelock_blocks,
                                "members_len": v.members.len(),
                            }));
                        }
                        None => {
                            say!("  [{id}] (empty)");
                            accounts.push(json!({ "id": id, "found": false }));
                        }
                    }
                }
                json!({ "next_account_id": next, "scanned": end, "accounts": accounts })
            }
            AccountCmd::SetTimelock {
                account,
                blocks,
                signers,
                confirm,
            } => {
                let (identities, _) = load_store(&store_path)?;
                let current: Option<MultisigAccountView> =
                    chain::query("account", chain::encode(&account)?).await?;
                let current =
                    current.ok_or_else(|| not_found(format!("account {account} not found")))?;
                let registry_self_id = chain::contract_self_id_bytes(chain::Contract::Registry)?;
                let msg =
                    bls::set_timelock_message(&registry_self_id, account, current.nonce, blocks);
                ensure_cli_signers_are_members(account, &identities, &signers).await?;
                print_signing_fingerprint(&msg);
                require_cli_confirm(confirm, signing_preview(&msg))?;
                let sigs = build_sigs(&identities, &signers, &msg)?;
                let args = SetTimelockArgs {
                    account_id: account,
                    blocks,
                    sigs,
                };
                let bytes = chain::encode(&args)?;
                let result = chain::submit_call("set_timelock", &bytes)?;
                print_write_result("set_timelock", result).into_result()?
            }
            AccountCmd::ExecutePending { account } => {
                let bytes = chain::encode(&account)?;
                let result = chain::submit_call("execute_pending", &bytes)?;
                print_write_result("execute_pending", result).into_result()?
            }
            AccountCmd::CancelPending {
                account,
                signers,
                confirm,
            } => {
                let (identities, _) = load_store(&store_path)?;
                let current: Option<MultisigAccountView> =
                    chain::query("account", chain::encode(&account)?).await?;
                let current =
                    current.ok_or_else(|| not_found(format!("account {account} not found")))?;
                let pending = current
                    .pending
                    .ok_or_else(|| anyhow::anyhow!("account {account} has no pending change"))?;
                let (kind, payload) = match pending.change {
                    knot_encoding::call_types::RegistryPendingChange::ChangeAccount {
                        new_members,
                        new_threshold,
                    } => {
                        let pks: Vec<[u8; 96]> =
                            new_members.iter().map(|pk| pk.to_bytes()).collect();
                        (
                            knot_encoding::PENDING_KIND_CHANGE_ACCOUNT,
                            knot_encoding::cancel_pending_change_account_payload(
                                &pks,
                                new_threshold,
                            )
                            .expect("payload"),
                        )
                    }
                    knot_encoding::call_types::RegistryPendingChange::SetTimelock(blocks) => (
                        knot_encoding::PENDING_KIND_SET_TIMELOCK,
                        knot_encoding::cancel_pending_set_timelock_payload(blocks),
                    ),
                };
                let registry_self_id = chain::contract_self_id_bytes(chain::Contract::Registry)?;
                let msg = knot_encoding::cancel_pending_message_v1(
                    bls::digest_chain_id(),
                    &registry_self_id,
                    account,
                    pending.execute_at,
                    kind,
                    &payload,
                )
                .expect("cancel_pending encoding");
                ensure_cli_signers_are_members(account, &identities, &signers).await?;
                print_signing_fingerprint(&msg);
                require_cli_confirm(confirm, signing_preview(&msg))?;
                let sigs = build_sigs(&identities, &signers, &msg)?;
                let args = CancelPendingArgs {
                    account_id: account,
                    sigs,
                };
                let bytes = chain::encode(&args)?;
                let result = chain::submit_call("cancel_pending", &bytes)?;
                print_write_result("cancel_pending", result).into_result()?
            }
        },

        Cmd::Quorum { cmd } => match cmd {
            QuorumCmd::Submit {
                account,
                msg,
                hex,
                signers,
                confirm,
            } => {
                let (identities, _) = load_store(&store_path)?;
                ensure_cli_signers_are_members(account, &identities, &signers).await?;
                let msg_bytes = msg_bytes(&msg, hex)?;
                print_signing_fingerprint(&msg_bytes);
                if signers.len() > 1 {
                    out::note_err(
                        "note: prefer one signer identity per serve process — use separate machines when possible",
                    );
                }
                require_cli_confirm(confirm, signing_preview(&msg_bytes))?;
                let sigs = build_sigs(&identities, &signers, &msg_bytes)?;
                let local_pks = signer_pk_hexs(&identities, &signers)?;
                let args = VerifyQuorumArgs {
                    account_id: account,
                    msg: msg_bytes,
                    sigs,
                };
                let bytes = chain::encode(&args)?;
                let result = chain::submit_call("verify_quorum", &bytes)?;
                let report = print_write_result("verify_quorum", result);
                out::note_out(
                    "note: verify_quorum returns bool with no event — free-read follow-up below \
                     (may be untrusted on live testnet; see README).",
                );
                let free_read =
                    print_quorum_free_read("post-submit", account, &args, &local_pks).await?;
                report.with("free_read", free_read).into_result()?
            }
            QuorumCmd::Check {
                account,
                msg,
                hex,
                signers,
            } => {
                let (identities, _) = load_store(&store_path)?;
                ensure_cli_signers_are_members(account, &identities, &signers).await?;
                let msg_bytes = msg_bytes(&msg, hex)?;
                let sigs = build_sigs(&identities, &signers, &msg_bytes)?;
                let local_pks = signer_pk_hexs(&identities, &signers)?;
                let args = VerifyQuorumArgs {
                    account_id: account,
                    msg: msg_bytes,
                    sigs,
                };
                print_quorum_free_read("verify_quorum", account, &args, &local_pks).await?
            }
            QuorumCmd::Diagnose {
                account,
                msg,
                hex,
                signers,
            } => {
                let (identities, _) = load_store(&store_path)?;
                ensure_cli_signers_are_members(account, &identities, &signers).await?;
                let msg_bytes = msg_bytes(&msg, hex)?;
                let sigs = build_sigs(&identities, &signers, &msg_bytes)?;
                let local_pks = signer_pk_hexs(&identities, &signers)?;
                let args = VerifyQuorumArgs {
                    account_id: account,
                    msg: msg_bytes,
                    sigs,
                };
                print_quorum_free_read("diagnose_quorum", account, &args, &local_pks).await?
            }
        },

        Cmd::QuorumAgg { cmd } => match cmd {
            QuorumAggCmd::Submit {
                account,
                msg,
                hex,
                signers,
                confirm,
            } => {
                let (identities, _) = load_store(&store_path)?;
                ensure_cli_signers_are_members(account, &identities, &signers).await?;
                let msg_bytes = msg_bytes(&msg, hex)?;
                print_signing_fingerprint(&msg_bytes);
                if signers.len() > 1 {
                    out::note_err(
                        "note: prefer one signer identity per serve process — use separate machines when possible",
                    );
                }
                require_cli_confirm(confirm, signing_preview(&msg_bytes))?;
                let (signer_keys, aggregate_sig) =
                    build_aggregate(&identities, &signers, &msg_bytes)?;
                let args = VerifyQuorumAggregateArgs {
                    account_id: account,
                    msg: msg_bytes,
                    signer_keys,
                    aggregate_sig,
                };
                let bytes = chain::encode(&args)?;
                let result = chain::submit_call("verify_quorum_aggregate", &bytes)?;
                print_write_result("verify_quorum_aggregate", result).into_result()?
            }
            QuorumAggCmd::Check {
                account,
                msg,
                hex,
                signers,
            } => {
                let (identities, _) = load_store(&store_path)?;
                ensure_cli_signers_are_members(account, &identities, &signers).await?;
                let msg_bytes = msg_bytes(&msg, hex)?;
                let (signer_keys, aggregate_sig) =
                    build_aggregate(&identities, &signers, &msg_bytes)?;
                let args = VerifyQuorumAggregateArgs {
                    account_id: account,
                    msg: msg_bytes,
                    signer_keys,
                    aggregate_sig,
                };
                let bytes = chain::encode(&args)?;
                let passed: bool = chain::query("verify_quorum_aggregate", bytes).await?;
                say!("verify_quorum_aggregate(account={account}) => {passed}");
                json!({ "account_id": account, "passed": passed })
            }
        },

        Cmd::ChangeAccount { cmd } => match cmd {
            ChangeAccountCmd::Submit {
                account,
                new_members,
                new_threshold,
                signers,
                nonce,
                confirm,
            } => {
                let (identities, _) = load_store(&store_path)?;
                let new_member_pks: Vec<BlsPublicKey> = new_members
                    .iter()
                    .map(|name| find_identity(&identities, name).map(|i| i.pk))
                    .collect::<Result<_>>()?;

                let nonce = match nonce {
                    Some(n) => {
                        if !mock_ledger::DemoMode::change_account_nonce_override_allowed() {
                            bail!(
                                "change-account --nonce is refused by default (bypasses account \
                                 free-read); set KNOT_ALLOW_CHANGE_ACCOUNT_NONCE=1 for diagnostics only"
                            );
                        }
                        out::note_err(format!(
                            "warning: using --nonce {n} bypass (account free-read skipped)"
                        ));
                        n
                    }
                    None => {
                        let current: Option<MultisigAccountView> =
                            chain::query("account", chain::encode(&account)?).await?;
                        let current = current
                            .ok_or_else(|| not_found(format!("account {account} not found")))?;
                        current.nonce
                    }
                };

                let registry_self_id = chain::contract_self_id_bytes(chain::Contract::Registry)?;

                let msg = bls::change_account_message(
                    &registry_self_id,
                    account,
                    nonce,
                    &new_member_pks,
                    new_threshold,
                );
                ensure_cli_signers_are_members(account, &identities, &signers).await?;
                print_signing_fingerprint(&msg);
                if signers.len() > 1 {
                    out::note_err(
                        "note: prefer one signer identity per serve process — use separate machines when possible",
                    );
                }
                require_cli_confirm(confirm, signing_preview(&msg))?;
                let sigs = build_sigs(&identities, &signers, &msg)?;

                let args = ChangeAccountArgs {
                    account_id: account,
                    new_members: new_member_pks,
                    new_threshold,
                    sigs,
                };
                let bytes = chain::encode(&args)?;
                let result = chain::submit_call("change_account", &bytes)?;
                print_write_result("change_account", result).into_result()?
            }
        },

        Cmd::Proposal { cmd } => match cmd {
            ProposalCmd::InitRegistry => {
                let registry_hex = chain::contract_id_hex(chain::Contract::Registry)?;
                let bytes_arr: [u8; 32] = hex::decode(registry_hex.trim_start_matches("0x"))?
                    .as_slice()
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("registry contract id must be 32 bytes"))?;
                let cid = ContractId::from_bytes(bytes_arr);
                let bytes = chain::encode(&cid)?;
                let result =
                    chain::submit_call_to(chain::Contract::Proposals, "init_registry", &bytes)?;
                print_write_result("init_registry", result).into_result()?
            }
            ProposalCmd::Create {
                account,
                target,
                function,
                args_hex,
                deadline,
                nonce,
            } => {
                let target_bytes: [u8; 32] = hex::decode(target.trim_start_matches("0x"))?
                    .as_slice()
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("target must be 32-byte hex ContractId"))?;
                let call_args = if args_hex.is_empty() {
                    Vec::new()
                } else {
                    hex::decode(args_hex.trim_start_matches("0x"))?
                };
                let mut now_block = None;
                let deadline_source = if deadline == 0 { "default" } else { "explicit" };
                let deadline = if deadline == 0 {
                    let now = chain::chain_height().await?;
                    now_block = Some(now);
                    let ttl = chain::proposal_ttl().await?;
                    let chosen = knot_tool::deadline::default_proposal_deadline(now, ttl)
                        .context("proposal_ttl is 0")?;
                    let window = ttl.min(knot_tool::deadline::SENSIBLE_PROPOSAL_WINDOW);
                    say!(
                        "deadline: block {chosen} (now {now} + {window} blocks, about {}s)",
                        window * knot_tool::deadline::APPROX_BLOCK_SECONDS
                    );
                    chosen
                } else {
                    say!("deadline: block {deadline} (explicit)");
                    deadline
                };
                let nonce = blob::resolve_proposal_nonce(nonce);
                let before: u64 = chain::query_contract(
                    chain::Contract::Proposals,
                    "next_proposal_id",
                    chain::encode(&())?,
                )
                .await?;
                let args = ProposeArgs {
                    registry_account_id: account,
                    target: ContractId::from_bytes(target_bytes),
                    function_name: function,
                    call_args,
                    nonce,
                    deadline,
                };
                let bytes = chain::encode(&args)?;
                let result = chain::submit_call_to(chain::Contract::Proposals, "propose", &bytes)?;
                let report = print_write_result("propose", result);
                out::note_out(format!("hint: allocated proposal id should be {before}"));
                report
                    .with("proposal_id_hint", json!(before))
                    .with("deadline", json!(deadline))
                    .with("deadline_source", json!(deadline_source))
                    .with("now_block", json!(now_block))
                    .into_result()?
            }
            ProposalCmd::Approve {
                id,
                signer,
                expect_digest,
                confirm,
            } => {
                let (identities, _) = load_store(&store_path)?;
                let identity = find_identity(&identities, &signer)?;
                let sk = identity.require_sk()?;
                let view: Option<ProposalView> = chain::query_contract(
                    chain::Contract::Proposals,
                    "proposal",
                    chain::encode(&id)?,
                )
                .await?;
                let view = view.ok_or_else(|| not_found(format!("proposal {id} not found")))?;
                if view.status != ProposalStatus::Open {
                    bail!("proposal {id} is not Open");
                }
                let proposals_self_id = chain::contract_self_id_bytes(chain::Contract::Proposals)?;
                let intent = bls::proposal_intent_v3_from_view(
                    &view,
                    bls::digest_chain_id(),
                    &proposals_self_id,
                );
                let digest = knot_encoding::recompute_and_verify_v3(&intent, &view.signed_digest)
                    .map_err(|_| {
                    digest_mismatch(
                        "REFUSING TO SIGN: on-chain digest does not match recomputed intent",
                    )
                })?;
                if let Some(expected) = expect_digest {
                    let want = hex::decode(expected.trim_start_matches("0x"))?;
                    if want.as_slice() != digest.as_slice() {
                        return Err(digest_mismatch(
                            "REFUSING TO SIGN: digest does not match --expect-digest",
                        ));
                    }
                }
                say!("=== intent (canonical) ===");
                say!("  chain_id: {}", intent.chain_id);
                say!("  epoch: {}", intent.epoch);
                say!("  committee_id: {}", intent.committee_id);
                say!("  nonce: {}", intent.nonce);
                say!("  target: 0x{}", hex::encode(intent.target_contract_id));
                say!("  function: {}", intent.function_name);
                say!("  call_args: 0x{}", hex::encode(&intent.call_args));
                say!("  deadline: {}", intent.deadline);
                say!("  digest: 0x{}", hex::encode(digest));
                say!("=== out-of-band fingerprint (compare with co-signers) ===");
                say!("  hex: {}", knot_encoding::digest_hex(&digest));
                say!(
                    "  fingerprint words (24, digest only, not a seed): {}",
                    knot_encoding::digest_mnemonic(&digest)
                );
                say!(
                    "  safety-number: {}",
                    knot_encoding::digest_safety_number(&digest)
                );
                let preview = json!({
                    "intent": {
                        "chain_id": intent.chain_id,
                        "epoch": intent.epoch,
                        "committee_id": intent.committee_id,
                        "nonce": intent.nonce,
                        "target": format!("0x{}", hex::encode(intent.target_contract_id)),
                        "function": intent.function_name,
                        "call_args": format!("0x{}", hex::encode(&intent.call_args)),
                        "deadline": intent.deadline,
                    },
                    "digest": format!("0x{}", hex::encode(digest)),
                    "fingerprint": fingerprint_json(&digest),
                });
                require_cli_confirm(confirm, preview)?;
                ensure_cli_signers_are_members(
                    view.registry_account_id,
                    &identities,
                    std::slice::from_ref(&signer),
                )
                .await?;
                let signature = bls::sign(sk, &digest);
                let args = ApproveArgs {
                    proposal_id: id,
                    signer: identity.pk,
                    signature,
                };
                let bytes = chain::encode(&args)?;
                let result = chain::submit_call_to(chain::Contract::Proposals, "approve", &bytes)?;
                print_write_result("approve", result).into_result()?
            }
            ProposalCmd::Status { id } => {
                let view: Option<ProposalView> = chain::query_contract(
                    chain::Contract::Proposals,
                    "proposal",
                    chain::encode(&id)?,
                )
                .await?;
                let data = match &view {
                    None => json!({ "found": false, "id": id }),
                    Some(v) => json!({
                        "found": true,
                        "id": id,
                        "status": proposal_status_name(&v.status),
                        "committee": v.registry_account_id,
                        "nonce": v.nonce,
                        "function": v.function_name,
                        "digest": format!("0x{}", hex::encode(v.signed_digest)),
                        "target": format!("0x{}", hex::encode(v.target.to_bytes())),
                        "args_len": v.call_args.len(),
                        "call_args": format!("0x{}", hex::encode(&v.call_args)),
                        "deadline": v.deadline,
                        "execute_at": v.execute_at,
                        "approvals": v.approvals.iter().map(rpc::bs58_pk).collect::<Vec<_>>(),
                    }),
                };
                match view {
                    None => say!("proposal {id}: not found"),
                    Some(v) => {
                        let status = proposal_status_name(&v.status);
                        say!(
                            "proposal {id}: status={status}, committee={}, nonce={}, fn={}, digest=0x{}",
                            v.registry_account_id,
                            v.nonce,
                            v.function_name,
                            hex::encode(v.signed_digest)
                        );
                        say!(
                            "  target=0x{} args_len={} deadline={} execute_at={} approvals={}",
                            hex::encode(v.target.to_bytes()),
                            v.call_args.len(),
                            v.deadline,
                            v.execute_at,
                            v.approvals.len()
                        );
                        for pk in &v.approvals {
                            say!("  approval: {}", rpc::bs58_pk(pk));
                        }
                    }
                }
                data
            }
            ProposalCmd::Finalize { id } => {
                let bytes = chain::encode(&id)?;
                let result = chain::submit_call_to(chain::Contract::Proposals, "finalize", &bytes)?;
                print_write_result("finalize", result).into_result()?
            }
            ProposalCmd::Execute { id } => {
                let bytes = chain::encode(&id)?;
                let result = chain::submit_call_to(chain::Contract::Proposals, "execute", &bytes)?;
                print_write_result("execute", result).into_result()?
            }
            ProposalCmd::Cancel {
                id,
                signers,
                confirm,
            } => {
                let (identities, _) = load_store(&store_path)?;
                let view: Option<ProposalView> = chain::query_contract(
                    chain::Contract::Proposals,
                    "proposal",
                    chain::encode(&id)?,
                )
                .await?;
                let view = view.ok_or_else(|| not_found(format!("proposal {id} not found")))?;
                let proposals_self_id = chain::contract_self_id_bytes(chain::Contract::Proposals)?;
                let msg = bls::cancel_proposal_message(&proposals_self_id, id, &view.signed_digest);
                ensure_cli_signers_are_members(view.registry_account_id, &identities, &signers)
                    .await?;
                print_signing_fingerprint(&msg);
                require_cli_confirm(confirm, signing_preview(&msg))?;
                let sigs = build_sigs(&identities, &signers, &msg)?;
                let args = CancelProposalArgs {
                    proposal_id: id,
                    sigs,
                };
                let bytes = chain::encode(&args)?;
                let result = chain::submit_call_to(chain::Contract::Proposals, "cancel", &bytes)?;
                print_write_result("cancel", result).into_result()?
            }
            ProposalCmd::NextId => {
                let next: u64 = chain::query_contract(
                    chain::Contract::Proposals,
                    "next_proposal_id",
                    chain::encode(&())?,
                )
                .await?;
                say!("next_proposal_id => {next}");
                json!({ "next_proposal_id": next })
            }
        },

        Cmd::Blob { cmd } => match cmd {
            BlobCmd::Create {
                out,
                chain_id,
                committee_id,
                nonce,
                target,
                function,
                args_hex,
                deadline,
                threshold,
                summary,
            } => {
                let target_bytes: [u8; 32] = hex::decode(target.trim_start_matches("0x"))?
                    .as_slice()
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("target must be 32-byte hex ContractId"))?;
                let call_args = if args_hex.is_empty() {
                    Vec::new()
                } else {
                    hex::decode(args_hex.trim_start_matches("0x"))?
                };
                let nonce = blob::resolve_proposal_nonce(nonce);
                let proposal = blob::create_blob(
                    chain_id,
                    committee_id,
                    nonce,
                    target_bytes,
                    function,
                    call_args,
                    deadline,
                    threshold,
                    summary,
                )?;
                let mut data = print_intent_json(&proposal)?;
                blob::write_file(&out, &blob::BlobFile::from_proposal_blob(&proposal))?;
                say!("wrote {}", out.display());
                data["wrote"] = json!(out.display().to_string());
                data
            }
            BlobCmd::Show { file } => {
                let file_blob = blob::read_file(&file)?;
                let proposal = file_blob.to_proposal_blob()?;
                print_intent_json(&proposal)?
            }
            BlobCmd::Sign {
                file,
                signer,
                out,
                collector,
                id,
                confirm,
            } => {
                let (identities, _) = load_store(&store_path)?;
                let identity = find_identity(&identities, &signer)?;
                let sk = identity.require_sk()?;

                let use_collector =
                    collector.is_some() || std::env::var(collector_client::URL_ENV).is_ok();
                if use_collector {
                    let id = id.ok_or_else(|| {
                        anyhow::anyhow!("--id is required in collector mode (with --collector)")
                    })?;
                    if file.is_some() {
                        bail!("--file is ignored in collector mode — use --id instead");
                    }
                    let client = collector_client::CollectorClient::resolve(collector.as_deref())?;
                    let pulled = client.pull(&id).await?;
                    let mut proposal = pulled.to_proposal_blob()?;
                    let intent_json = print_intent_json(&proposal)?;
                    require_cli_confirm(confirm, intent_json)?;
                    blob::add_partial(&mut proposal, sk, &identity.pk)?;
                    let new_partial = proposal
                        .partials
                        .last()
                        .expect("add_partial just pushed one")
                        .clone();
                    let partial_file = blob::PartialFile {
                        signer_pk: format!("0x{}", hex::encode(new_partial.signer_pk)),
                        sig: format!("0x{}", hex::encode(&new_partial.sig)),
                    };
                    let updated = client.append_partial(&id, &partial_file).await?;
                    say!(
                        "added partial from {signer} via collector; partials={}/{}",
                        updated.partials.len(),
                        updated.threshold
                    );
                    let mut wrote = None;
                    if let Some(out) = out {
                        blob::write_file(&out, &updated)?;
                        say!("wrote {}", out.display());
                        wrote = Some(out.display().to_string());
                    }
                    json!({
                        "mode": "collector",
                        "signer": signer,
                        "partials": updated.partials.len(),
                        "threshold": updated.threshold,
                        "wrote": wrote,
                    })
                } else {
                    let file = file.ok_or_else(|| {
                        anyhow::anyhow!(
                            "--file is required in local mode (or use --collector/--id)"
                        )
                    })?;
                    let out = out.ok_or_else(|| {
                        anyhow::anyhow!("--out is required in local mode (with --file)")
                    })?;
                    let file_blob = blob::read_file(&file)?;
                    let mut proposal = file_blob.to_proposal_blob()?;
                    let intent_json = print_intent_json(&proposal)?;
                    require_cli_confirm(confirm, intent_json)?;
                    blob::add_partial(&mut proposal, sk, &identity.pk)?;
                    blob::write_file(&out, &blob::BlobFile::from_proposal_blob(&proposal))?;
                    say!(
                        "added partial from {signer}; partials={}/{}",
                        proposal.partials.len(),
                        proposal.threshold
                    );
                    say!("wrote {}", out.display());
                    json!({
                        "mode": "local",
                        "signer": signer,
                        "partials": proposal.partials.len(),
                        "threshold": proposal.threshold,
                        "wrote": out.display().to_string(),
                    })
                }
            }
            BlobCmd::Aggregate { file } => {
                use dusk_bytes::Serializable;
                let file_blob = blob::read_file(&file)?;
                let proposal = file_blob.to_proposal_blob()?;
                let threshold = threshold_guard_for_blob(&proposal).await;
                let (keys, agg, digest) = blob::aggregate_partials(&proposal, threshold)?;
                say!("digest: 0x{}", hex::encode(digest));
                say!("signers: {}", keys.len());
                for (i, pk) in keys.iter().enumerate() {
                    say!("  [{i}] {}", rpc::bs58_pk(pk));
                }
                say!("aggregate_sig: 0x{}", hex::encode(agg.to_bytes()));
                json!({
                    "digest": format!("0x{}", hex::encode(digest)),
                    "signers": keys.iter().map(pk_json).collect::<Vec<_>>(),
                    "aggregate_sig": format!("0x{}", hex::encode(agg.to_bytes())),
                })
            }
            BlobCmd::SubmitAgg { file, account } => {
                let file_blob = blob::read_file(&file)?;
                let proposal = file_blob.to_proposal_blob()?;
                let threshold = threshold_guard_for_blob(&proposal).await;
                let (signer_keys, aggregate_sig, digest) =
                    blob::aggregate_partials(&proposal, threshold)?;
                let args = VerifyQuorumAggregateArgs {
                    account_id: account,
                    msg: digest.to_vec(),
                    signer_keys,
                    aggregate_sig,
                };
                let bytes = chain::encode(&args)?;
                let result = chain::submit_call("verify_quorum_aggregate", &bytes)?;
                print_write_result("verify_quorum_aggregate (from blob)", result).into_result()?
            }
            BlobCmd::Fingerprint { file } => {
                let file_blob = blob::read_file(&file)?;
                let proposal = file_blob.to_proposal_blob()?;
                print_intent_json(&proposal)?
            }
            BlobCmd::Push { file, collector } => {
                let file_blob = blob::read_file(&file)?;
                // Gate locally first — refuse to push a blob whose stored
                // digest doesn't match its own intent (kind-appropriate).
                blob::gate_blob_file_for_push(&file_blob)?;
                let client = collector_client::CollectorClient::resolve(collector.as_deref())?;
                let resp = client.push(&file_blob).await?;
                say!(
                    "pushed: id={} signed_digest={}",
                    resp.id,
                    resp.signed_digest
                );
                json!({ "id": resp.id, "signed_digest": resp.signed_digest })
            }
            BlobCmd::Pull { id, out, collector } => {
                let client = collector_client::CollectorClient::resolve(collector.as_deref())?;
                let file_blob = client.pull(&id).await?;
                blob::gate_blob_file_for_push(&file_blob)?;
                blob::write_file(&out, &file_blob)?;
                say!("wrote {}", out.display());
                json!({ "id": id, "wrote": out.display().to_string() })
            }
        },

        Cmd::Party { cmd } => match cmd {
            PartyCmd::List { collector } => {
                let client = collector_client::CollectorClient::resolve(collector.as_deref())?;
                let members = client.list_party().await?;
                say!("party roster: {} member(s)", members.len());
                for m in &members {
                    let note = m.note.as_deref().unwrap_or("");
                    say!("  {} pk={} note={note}", m.name, m.pk);
                }
                json!({
                    "members": members.iter()
                        .map(|m| json!({ "name": m.name, "pk": m.pk, "note": m.note }))
                        .collect::<Vec<_>>(),
                })
            }
            PartyCmd::Signup {
                name,
                pk,
                note,
                collector,
            } => {
                let (identities, _) = load_store(&store_path)?;
                let identity = find_identity(&identities, &name)?;
                let sk = identity.require_sk()?;
                let parsed_pk = keystore::parse_pk(&pk)?;
                if identity.pk.to_bytes() != parsed_pk.to_bytes() {
                    bail!("--pk does not match identity '{name}'");
                }
                let pk_hex = format!("0x{}", hex::encode(identity.pk.to_bytes()));
                let sig = bls::party_signup_sig_hex(sk, &identity.pk, &name)?;
                let client = collector_client::CollectorClient::resolve(collector.as_deref())?;
                let member = client
                    .signup_party(&name, &pk_hex, &sig, note.as_deref())
                    .await?;
                say!("signed up: {} pk={}", member.name, member.pk);
                json!({ "name": member.name, "pk": member.pk, "note": member.note })
            }
        },

        Cmd::SignDigest {
            signer,
            digest,
            domain,
            confirm,
        } => {
            if domain.trim().is_empty() {
                bail!("domain label is required");
            }
            let digest_bytes = parse_digest32(&digest)?;
            let (identities, _) = load_store(&store_path)?;
            let identity = find_identity(&identities, &signer)?;
            let sk = identity.require_sk()?;
            say!("=== sign-digest ===");
            say!("  signer: {signer}");
            say!("  domain: {domain}");
            say!("  digest: 0x{}", hex::encode(digest_bytes));
            say!("  this signs those 32 bytes and refuses a text message");
            let digest_hex = format!("0x{}", hex::encode(digest_bytes));
            require_cli_confirm(
                confirm,
                json!({ "signer": signer, "domain": domain, "digest": digest_hex }),
            )?;
            let signature = bls::sign(sk, &digest_bytes);
            say!("  signature: 0x{}", hex::encode(signature.to_bytes()));
            json!({
                "signer": signer,
                "domain": domain,
                "digest": digest_hex,
                "signature": format!("0x{}", hex::encode(signature.to_bytes())),
            })
        }

        Cmd::Evm { cmd } => run_evm(cmd, &store_path).await?,

        Cmd::Serve { bind } => {
            let mode = mock_ledger::DemoMode::from_env().map_err(anyhow::Error::msg)?;
            eprintln!(
                "starting serve (DEMO_MODE={}) — mock skips rusk-wallet for account/proposal APIs",
                mode.as_str()
            );
            rpc::serve(&bind, store_path).await?;
            json!({ "bind": bind })
        }
    };

    Ok(data)
}

fn signer_pk_hexs(identities: &[keystore::Identity], signers: &[String]) -> Result<Vec<String>> {
    use dusk_bytes::Serializable;
    signers
        .iter()
        .map(|name| {
            let id = find_identity(identities, name)?;
            Ok(hex::encode(id.pk.to_bytes()))
        })
        .collect()
}

async fn fetch_registry_account(account_id: u64) -> Result<MultisigAccountView> {
    let view: Option<MultisigAccountView> =
        chain::query("account", chain::encode(&account_id)?).await?;
    view.ok_or_else(|| not_found(format!("account {account_id} not found")))
}

async fn ensure_cli_signers_are_members(
    account_id: u64,
    identities: &[keystore::Identity],
    signers: &[String],
) -> Result<()> {
    let view = fetch_registry_account(account_id).await?;
    let pks: Vec<BlsPublicKey> = signers
        .iter()
        .map(|name| find_identity(identities, name).map(|id| id.pk))
        .collect::<Result<_>>()?;
    membership::ensure_pks_are_members(account_id, &pks, &view).map_err(anyhow::Error::msg)
}

fn build_sigs(
    identities: &[keystore::Identity],
    signers: &[String],
    msg: &[u8],
) -> Result<Vec<SignatureEntry>> {
    signers
        .iter()
        .map(|name| {
            let id = find_identity(identities, name)?;
            let sk = id.require_sk()?;
            Ok(SignatureEntry {
                signer: id.pk,
                signature: bls::sign(sk, msg),
            })
        })
        .collect()
}

fn build_aggregate(
    identities: &[keystore::Identity],
    signers: &[String],
    msg: &[u8],
) -> Result<(
    Vec<BlsPublicKey>,
    dusk_core::signatures::bls::MultisigSignature,
)> {
    let ids: Vec<&keystore::Identity> = signers
        .iter()
        .map(|name| find_identity(identities, name))
        .collect::<Result<_>>()?;
    let mut per_signer_sigs = Vec::with_capacity(ids.len());
    for id in &ids {
        let sk = id.require_sk()?;
        per_signer_sigs.push(bls::sign_multisig(sk, &id.pk, msg));
    }
    let aggregate_sig = bls::aggregate(&per_signer_sigs).map_err(|e| anyhow::anyhow!("{e}"))?;
    let signer_keys: Vec<BlsPublicKey> = ids.iter().map(|i| i.pk).collect();
    Ok((signer_keys, aggregate_sig))
}

async fn fetch_registry_threshold(committee_id: u64) -> Result<u32> {
    let bytes = chain::encode(&committee_id)?;
    let view: Option<MultisigAccountView> = chain::query("account", bytes).await?;
    view.map(|v| v.threshold)
        .ok_or_else(|| anyhow::anyhow!("registry account {committee_id} not found"))
}

async fn threshold_guard_for_blob(proposal: &knot_encoding::ProposalBlob) -> blob::ThresholdGuard {
    let committee_id = proposal.intent.intent.committee_id;
    match fetch_registry_threshold(committee_id).await {
        Ok(t) => blob::ThresholdGuard::verified(t),
        Err(e) => {
            out::note_err(format!(
                "warning: could not fetch registry threshold for committee {committee_id}: {e}; \
                 using blob-declared threshold {} (unverified)",
                proposal.threshold
            ));
            blob::ThresholdGuard::unverified_blob(proposal.threshold)
        }
    }
}

fn require_submit_confirm(confirm: bool, preview: Value) -> Result<()> {
    if confirm {
        return Ok(());
    }
    Err(CliError::new(
        ErrorKind::ConfirmRequired,
        "preview only — re-run with --confirm to submit",
    )
    .with_data(json!({ "preview": preview }))
    .into())
}

fn evm_round_json(round: &evm::EvmSigFile) -> Value {
    let context = match &round.context {
        evm::EvmContext::Bootstrap { nonce, receiver } => json!({
            "account_nonce": nonce,
            "receiver": format!("0x{}", hex::encode(receiver)),
        }),
        evm::EvmContext::Action {
            evm_chain_id,
            root,
            rotation_nonce,
            consumer,
            digest,
        } => json!({
            "evm_chain_id": evm_chain_id,
            "root": format!("0x{}", hex::encode(root)),
            "rotation_nonce": rotation_nonce,
            "consumer": format!("0x{}", hex::encode(consumer)),
            "action_digest": format!("0x{}", hex::encode(digest)),
        }),
    };
    json!({
        "kind": round.kind(),
        "dusk_chain_id": round.dusk_chain_id,
        "registry": format!("0x{}", hex::encode(round.registry_id)),
        "account": round.account_id,
        "context": context,
        "threshold": round.threshold,
        "members": round.members.iter().map(|pk| json!({
            "pk_hex": hex::encode(pk),
            "signed": round.partials.iter().any(|p| &p.signer_pk == pk),
        })).collect::<Vec<_>>(),
        "members_root": evm::members_root(&round.members)
            .ok()
            .map(|r| format!("0x{}", hex::encode(r))),
        "partials": round.partials.len(),
    })
}

fn member_bytes(view: &MultisigAccountView) -> Vec<[u8; 96]> {
    view.members.iter().map(|pk| pk.to_bytes()).collect()
}

/// The round as the registry named by KNOT_REGISTRY_ID sees it right now.
async fn evm_round_from_chain(account: u64, context: evm::EvmContext) -> Result<evm::EvmSigFile> {
    let view = fetch_registry_account(account).await?;
    let context = match context {
        evm::EvmContext::Bootstrap { receiver, .. } => evm::EvmContext::Bootstrap {
            nonce: view.nonce,
            receiver,
        },
        other => other,
    };
    evm::EvmSigFile::new(
        bls::digest_chain_id(),
        chain::contract_self_id_bytes(chain::Contract::Registry)?,
        account,
        member_bytes(&view),
        view.threshold,
        context,
    )
}

/// Existing file merged with the fresh round, or the fresh round. Refuses any header difference.
fn evm_load_or_start(path: &std::path::Path, fresh: evm::EvmSigFile) -> Result<evm::EvmSigFile> {
    if !path.exists() {
        return Ok(fresh);
    }
    let existing = evm::read_file(path)?;
    existing.ensure_same_round(&fresh)?;
    Ok(existing)
}

fn print_evm_round(round: &evm::EvmSigFile) {
    say!(
        "=== DuskEVM {} (testnet only, not audited yet) ===",
        round.kind()
    );
    say!("  dusk_chain_id: {}", round.dusk_chain_id);
    say!("  registry: 0x{}", hex::encode(round.registry_id));
    say!("  account: {}", round.account_id);
    match &round.context {
        evm::EvmContext::Bootstrap { nonce, receiver } => {
            say!("  account nonce: {nonce}");
            say!("  receiver (KnotEvmRoot): 0x{}", hex::encode(receiver));
        }
        evm::EvmContext::Action {
            evm_chain_id,
            root,
            rotation_nonce,
            consumer,
            digest,
        } => {
            say!("  evm_chain_id: {evm_chain_id}");
            say!("  root (KnotEvmRoot): 0x{}", hex::encode(root));
            say!("  rotation nonce: {rotation_nonce}");
            say!("  consumer (msg.sender): 0x{}", hex::encode(consumer));
            say!("  action digest: 0x{}", hex::encode(digest));
        }
    }
    say!("  threshold: {}", round.threshold);
    for (i, pk) in round.members.iter().enumerate() {
        let signed = round.partials.iter().any(|p| &p.signer_pk == pk);
        say!(
            "  member[{i}] {}{}",
            evm::short_pk(pk),
            if signed { " (signed)" } else { "" }
        );
    }
    match evm::members_root(&round.members) {
        Ok(r) => say!("  members root: 0x{}", hex::encode(r)),
        Err(e) => say!("  members root: (cannot compute: {e})"),
    }
    say!("  partials: {}/{}", round.partials.len(), round.threshold);
}

async fn evm_sign(
    store_path: &std::path::Path,
    file: &std::path::Path,
    fresh: evm::EvmSigFile,
    signer: &str,
    confirm: bool,
) -> Result<Value> {
    let mut round = evm_load_or_start(file, fresh)?;
    let (identities, _) = load_store(store_path)?;
    let identity = find_identity(&identities, signer)?;
    let sk = identity.require_sk()?;
    round.ensure_can_sign(&identity.pk.to_bytes())?;
    print_evm_round(&round);
    say!(
        "  signer: {signer} {}",
        evm::short_pk(&identity.pk.to_bytes())
    );
    print_signing_fingerprint(&round.message);
    let mut preview = evm_round_json(&round);
    preview["signing"] = signing_preview(&round.message);
    require_cli_confirm(confirm, preview)?;
    round.sign_and_add(sk, &identity.pk)?;
    evm::write_file(file, &round)?;
    say!(
        "added partial from {signer}; partials={}/{}",
        round.partials.len(),
        round.threshold
    );
    say!("wrote {}", file.display());
    let mut data = evm_round_json(&round);
    data["signer"] = json!(signer);
    data["wrote"] = json!(file.display().to_string());
    Ok(data)
}

async fn run_evm(cmd: EvmCmd, store_path: &std::path::Path) -> Result<Value> {
    match cmd {
        EvmCmd::BootstrapSign {
            account,
            receiver,
            signer,
            file,
            confirm,
        } => {
            let receiver = evm::parse_hex_array::<20>(&receiver, "--receiver")?;
            if receiver == [0u8; 20] {
                bail!("--receiver must be non-zero");
            }
            let fresh =
                evm_round_from_chain(account, evm::EvmContext::Bootstrap { nonce: 0, receiver })
                    .await?;
            evm_sign(store_path, &file, fresh, &signer, confirm).await
        }
        EvmCmd::BootstrapSubmit { file, confirm } => {
            let round = evm::read_file(&file)?;
            let evm::EvmContext::Bootstrap { receiver, .. } = round.context else {
                bail!("{} is not a bootstrap file", file.display());
            };
            // Same round as the registry sees now: a change_account since signing moved the nonce.
            let fresh = evm_round_from_chain(
                round.account_id,
                evm::EvmContext::Bootstrap { nonce: 0, receiver },
            )
            .await?;
            round.ensure_same_round(&fresh)?;
            let args = round.publish_args(fresh.threshold)?;
            print_evm_round(&round);
            print_signing_fingerprint(&round.message);
            say!(
                "  {} signature(s) verified locally; receiver must equal the registry's init_evm_root_receiver",
                args.sigs.len()
            );
            let mut preview = evm_round_json(&round);
            preview["signing"] = signing_preview(&round.message);
            require_submit_confirm(confirm, preview)?;
            let bytes = chain::encode(&args)?;
            let result = chain::submit_call("publish_bootstrap_root", &bytes)?;
            print_write_result("publish_bootstrap_root", result).into_result()
        }
        EvmCmd::ActionSign {
            account,
            root,
            evm_chain,
            rotation_nonce,
            consumer,
            digest,
            signer,
            file,
            confirm,
        } => {
            let root = evm::parse_hex_array::<20>(&root, "--root")?;
            let consumer = evm::parse_hex_array::<20>(&consumer, "--consumer")?;
            let digest = parse_digest32(&digest)?;
            let evm_chain = match evm_chain {
                Some(id) => id,
                None => knot_tool::network::testnet_evm_chain_id().map_err(anyhow::Error::msg)?,
            };
            let fresh = evm_round_from_chain(
                account,
                evm::EvmContext::Action {
                    evm_chain_id: evm_chain,
                    root,
                    rotation_nonce,
                    consumer,
                    digest,
                },
            )
            .await?;
            say!(
                "check before signing: `cast call 0x{} \"membersRoot(uint64)(bytes32)\" {account}` \
                 must equal the members root below, and `rotationNonce(uint64)(uint64)` must be {rotation_nonce}",
                hex::encode(root)
            );
            evm_sign(store_path, &file, fresh, &signer, confirm).await
        }
        EvmCmd::ActionArgs { file } => {
            let round = evm::read_file(&file)?;
            let evm::EvmContext::Action { root, consumer, .. } = round.context else {
                bail!("{} is not an action file", file.display());
            };
            match fetch_registry_account(round.account_id).await {
                Ok(view) if member_bytes(&view) != round.members => out::note_err(format!(
                    "warning: DuskDS account {} members differ from the file; the root only accepts the set it holds",
                    round.account_id
                )),
                Ok(_) => {}
                Err(e) => out::note_err(format!("warning: could not re-read DuskDS account: {e}")),
            }
            let q = round.quorum(round.threshold)?;
            print_evm_round(&round);
            say!("=== checkAction arguments (aggregate verified locally) ===");
            say!("{}", q.args_line());
            say!(
                "=== send from 0x{} (it must be msg.sender) ===",
                hex::encode(consumer)
            );
            say!(
                "cast send 0x{} \"{}\" {} 0x{} \"{}\"",
                hex::encode(root),
                evm::CHECK_ACTION_SIG,
                q.account_id,
                hex::encode(q.digest),
                q.tuple()
            );
            let mut data = evm_round_json(&round);
            data["check_action_args"] = json!(q.args_line());
            data["cast_send"] = json!(format!(
                "cast send 0x{} \"{}\" {} 0x{} \"{}\"",
                hex::encode(root),
                evm::CHECK_ACTION_SIG,
                q.account_id,
                hex::encode(q.digest),
                q.tuple()
            ));
            data["sender"] = json!(format!("0x{}", hex::encode(consumer)));
            Ok(data)
        }
    }
}
