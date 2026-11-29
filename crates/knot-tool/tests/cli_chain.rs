// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Nocturne Standards

//! Node and wallet settings through the real binary, with a fake `rusk-wallet`
//! that records its argv.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

const WALLET_PWD: &str = "wallet-pass-chain";

fn fake_wallet(dir: &Path) -> (PathBuf, PathBuf) {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let dump = dir.join("argv.txt");
    let script = bin.join("rusk-wallet");
    std::fs::write(
        &script,
        "#!/bin/sh\necho \"$@\" > \"$FAKE_WALLET_DUMP\"\necho 'Transaction propagated!'\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, dump)
}

fn knot(bin: &Path, dump: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_knot-tool"));
    cmd.args(["--json"]).args(args);
    for key in [
        "KNOT_NODE_URL",
        "KNOT_RUSK_WALLET_DIR",
        "KNOT_RUSK_ADDRESS",
        "KNOT_RUSK_GAS_LIMIT",
        "KNOT_RUSK_GAS_PRICE",
        "KNOT_FORMAT",
    ] {
        cmd.env_remove(key);
    }
    let old = std::env::var("PATH").unwrap_or_default();
    cmd.env("PATH", format!("{}:{old}", bin.display()))
        .env("FAKE_WALLET_DUMP", dump)
        .env("KNOT_REGISTRY_ID", "11".repeat(32))
        .env("RUSK_WALLET_PWD", WALLET_PWD);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn knot-tool")
}

fn argv(dump: &Path) -> String {
    std::fs::read_to_string(dump).unwrap().trim().to_string()
}

fn envelope(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).expect("one json object")
}

const WRITE: [&str; 3] = ["account", "execute-pending", "--account=0"];

#[test]
fn defaults_are_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (bin, dump) = fake_wallet(dir.path());
    let out = knot(&bin, &dump, &WRITE, &[]);
    assert_eq!(out.status.code(), Some(0));
    let line = argv(&dump);
    assert!(
        line.starts_with("--network testnet contract-call --contract-id "),
        "{line}"
    );
    for flag in [
        "--wallet-dir",
        "--state",
        "--prover",
        "--address",
        "--gas-limit",
        "--gas-price",
    ] {
        assert!(!line.contains(flag), "{flag} in {line}");
    }
}

#[test]
fn wallet_settings_from_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let (bin, dump) = fake_wallet(dir.path());
    let out = knot(
        &bin,
        &dump,
        &WRITE,
        &[
            ("KNOT_RUSK_WALLET_DIR", "/wd"),
            ("KNOT_RUSK_ADDRESS", "zoMd"),
            ("KNOT_RUSK_GAS_LIMIT", "500"),
            ("KNOT_RUSK_GAS_PRICE", "7"),
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    let line = argv(&dump);
    assert!(line.starts_with("--network testnet --wallet-dir /wd contract-call --address zoMd "));
    assert!(line.ends_with("--gas-limit 500 --gas-price 7"), "{line}");
}

#[test]
fn flags_beat_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let (bin, dump) = fake_wallet(dir.path());
    let out = knot(
        &bin,
        &dump,
        &[
            "--wallet-dir=/flag-dir",
            "--wallet-address=flagaddr",
            "--gas-limit=900",
            "--gas-price=3",
            "account",
            "execute-pending",
            "--account=0",
        ],
        &[
            ("KNOT_RUSK_WALLET_DIR", "/env-dir"),
            ("KNOT_RUSK_ADDRESS", "envaddr"),
            ("KNOT_RUSK_GAS_LIMIT", "500"),
            ("KNOT_RUSK_GAS_PRICE", "7"),
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    let line = argv(&dump);
    assert!(line.contains("--wallet-dir /flag-dir"), "{line}");
    assert!(line.contains("--address flagaddr"), "{line}");
    assert!(line.contains("--gas-limit 900 --gas-price 3"), "{line}");
    assert!(!line.contains("env"), "{line}");
}

#[test]
fn node_override_reaches_the_wallet_and_is_noted() {
    let dir = tempfile::tempdir().unwrap();
    let (bin, dump) = fake_wallet(dir.path());
    let out = knot(
        &bin,
        &dump,
        &[
            "--node-url",
            "http://127.0.0.1:18080/",
            "account",
            "execute-pending",
            "--account=0",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0));
    let line = argv(&dump);
    assert!(
        line.contains("--state http://127.0.0.1:18080 --prover http://127.0.0.1:18080"),
        "{line}"
    );
    let notes = envelope(&out)["notes"].to_string();
    assert!(notes.contains("node URL overridden"), "{notes}");
}

#[test]
fn reads_go_to_the_overridden_node() {
    let dir = tempfile::tempdir().unwrap();
    let (bin, dump) = fake_wallet(dir.path());
    // Nothing listens on port 1: a connect failure proves the read used it.
    let out = knot(
        &bin,
        &dump,
        &["account", "next-id"],
        &[("KNOT_NODE_URL", "http://127.0.0.1:1")],
    );
    assert_eq!(
        out.status.code(),
        Some(5),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let env = envelope(&out);
    assert_eq!(env["error"]["kind"], "node_unreachable");
    assert!(
        env["error"]["message"]
            .as_str()
            .unwrap()
            .contains("127.0.0.1:1")
    );
}

#[test]
fn insecure_remote_node_is_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    let (bin, dump) = fake_wallet(dir.path());
    let out = knot(
        &bin,
        &dump,
        &[
            "--node-url",
            "http://node.example.org",
            "account",
            "next-id",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(envelope(&out)["error"]["kind"], "usage");
    assert!(!dump.exists());
}

#[test]
fn contract_ids_come_from_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let (bin, dump) = fake_wallet(dir.path());
    let out = knot(
        &bin,
        &dump,
        &WRITE,
        &[("KNOT_REGISTRY_ID", &"ab".repeat(32))],
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(argv(&dump).contains(&format!("--contract-id {}", "ab".repeat(32))));

    let out = knot(&bin, &dump, &["proposal", "finalize", "--id=0"], &[]);
    assert_eq!(out.status.code(), Some(1));
    let env = envelope(&out);
    assert!(
        env["error"]["message"]
            .as_str()
            .unwrap()
            .contains("KNOT_PROPOSALS_ID")
    );
}
