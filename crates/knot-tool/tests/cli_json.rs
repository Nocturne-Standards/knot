// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Nocturne Standards

//! Runs the real `knot-tool` binary for commands that need no node: the JSON
//! envelope, the exit codes and the unchanged text output.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

const PWD: &str = "correct horse battery staple";

fn knot(store: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_knot-tool"));
    cmd.arg("--store").arg(store).args(args);
    cmd.env("KNOT_PWD", PWD).env("KNOT_ALLOW_ENV_PWD", "1");
    cmd.env_remove("KNOT_FORMAT");
    cmd.output().expect("spawn knot-tool")
}

fn envelope(out: &Output) -> Value {
    let text = String::from_utf8(out.stdout.clone()).expect("utf8 stdout");
    assert_eq!(text.lines().count(), 1, "one envelope line, got: {text}");
    serde_json::from_str(&text).expect("stdout is one json object")
}

fn code(out: &Output) -> i32 {
    out.status.code().expect("exit code")
}

fn store_with(names: &[&str]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().join("store.bin");
    let out = knot(&store, &["init"]);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    for name in names {
        let out = knot(&store, &["identity", "new", name]);
        assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    }
    (dir, store)
}

#[test]
fn identity_list_json_has_the_documented_shape() {
    let (_dir, store) = store_with(&["alice"]);
    let out = knot(&store, &["--json", "identity", "list"]);
    assert_eq!(code(&out), 0);
    let env = envelope(&out);
    assert_eq!(env["schema"], 1);
    assert_eq!(env["ok"], true);
    assert_eq!(env["command"], "identity.list");
    let ids = env["data"]["identities"].as_array().unwrap();
    assert_eq!(ids.len(), 1);
    assert_eq!(ids[0]["name"], "alice");
    assert_eq!(ids[0]["kind"], "signing");
    assert_eq!(ids[0]["pk_hex"].as_str().unwrap().len(), 192);
    assert!(!ids[0]["pk_base58"].as_str().unwrap().is_empty());
    assert!(env["notes"].as_array().unwrap().is_empty());
}

#[test]
fn format_flag_env_and_alias_agree() {
    let (_dir, store) = store_with(&["alice"]);
    let by_flag = envelope(&knot(&store, &["--format", "json", "identity", "list"]));
    let by_alias = envelope(&knot(&store, &["identity", "list", "--json"]));
    assert_eq!(by_flag, by_alias);

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_knot-tool"));
    cmd.arg("--store").arg(&store).args(["identity", "list"]);
    cmd.env("KNOT_PWD", PWD)
        .env("KNOT_ALLOW_ENV_PWD", "1")
        .env("KNOT_FORMAT", "json");
    let by_env = envelope(&cmd.output().unwrap());
    assert_eq!(by_flag, by_env);

    // An explicit flag beats the environment.
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_knot-tool"));
    cmd.arg("--store")
        .arg(&store)
        .args(["--format", "text", "identity", "list"]);
    cmd.env("KNOT_PWD", PWD)
        .env("KNOT_ALLOW_ENV_PWD", "1")
        .env("KNOT_FORMAT", "json");
    let out = cmd.output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 identity in store:"));
}

#[test]
fn text_output_is_unchanged_without_the_flag() {
    let (_dir, store) = store_with(&["alice"]);
    let out = knot(&store, &["identity", "list"]);
    assert_eq!(code(&out), 0);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("1 identity in store:\n  alice [signing]: pk = "));
    assert!(serde_json::from_str::<Value>(&text).is_err());
}

#[test]
fn sign_digest_without_confirm_is_exit_4_with_the_preview() {
    let (_dir, store) = store_with(&["alice"]);
    let digest = "ab".repeat(32);
    let out = knot(
        &store,
        &[
            "--json",
            "sign-digest",
            "--signer",
            "alice",
            "--digest",
            &digest,
            "--domain",
            "test/v1",
        ],
    );
    assert_eq!(code(&out), 4);
    let env = envelope(&out);
    assert_eq!(env["ok"], false);
    assert_eq!(env["command"], "sign-digest");
    assert_eq!(env["error"]["kind"], "confirm_required");
    assert_eq!(env["data"]["preview"]["signer"], "alice");
    assert_eq!(env["data"]["preview"]["digest"], format!("0x{digest}"));
}

#[test]
fn sign_digest_with_confirm_returns_the_signature() {
    let (_dir, store) = store_with(&["alice"]);
    let digest = "ab".repeat(32);
    let out = knot(
        &store,
        &[
            "--json",
            "sign-digest",
            "--signer",
            "alice",
            "--digest",
            &digest,
            "--domain",
            "test/v1",
            "--confirm",
        ],
    );
    assert_eq!(code(&out), 0);
    let env = envelope(&out);
    assert_eq!(env["ok"], true);
    assert!(env["data"]["signature"].as_str().unwrap().starts_with("0x"));
}

#[test]
fn unknown_identity_is_not_found() {
    let (_dir, store) = store_with(&[]);
    let out = knot(&store, &["--json", "identity", "export", "ghost"]);
    assert_eq!(code(&out), 1);
    let env = envelope(&out);
    assert_eq!(env["ok"], false);
    assert_eq!(env["error"]["kind"], "not_found");
}

#[test]
fn wrong_store_password_is_exit_3() {
    let (_dir, store) = store_with(&["alice"]);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_knot-tool"));
    cmd.arg("--store")
        .arg(&store)
        .args(["--json", "identity", "list"]);
    cmd.env("KNOT_PWD", "not the password")
        .env("KNOT_ALLOW_ENV_PWD", "1");
    let out = cmd.output().unwrap();
    assert_eq!(code(&out), 3);
    let env = envelope(&out);
    assert_eq!(env["error"]["kind"], "secret_wrong");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("not the password"));
}

#[test]
fn usage_error_is_exit_2_and_json_when_asked() {
    let (_dir, store) = store_with(&[]);
    let out = knot(&store, &["--json", "account", "query"]);
    assert_eq!(code(&out), 2);
    let env = envelope(&out);
    assert_eq!(env["ok"], false);
    assert_eq!(env["error"]["kind"], "usage");
    assert!(env["command"].is_null());

    let out = knot(&store, &["account", "query"]);
    assert_eq!(code(&out), 2);
    assert!(out.stdout.is_empty());
}

#[test]
fn json_and_format_text_conflict() {
    let (_dir, store) = store_with(&[]);
    let out = knot(&store, &["--json", "--format", "text", "identity", "list"]);
    assert_eq!(code(&out), 2);
}

#[test]
fn unreachable_node_is_exit_5() {
    let (_dir, store) = store_with(&[]);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_knot-tool"));
    cmd.arg("--store")
        .arg(&store)
        .args(["--json", "account", "next-id"]);
    // Registry id is syntactically valid; the node URL comes from the network
    // data, so point the proxy at a closed port to force a connect failure.
    cmd.env("KNOT_PWD", PWD)
        .env("KNOT_ALLOW_ENV_PWD", "1")
        .env("KNOT_REGISTRY_ID", "11".repeat(32))
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("https_proxy", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("http_proxy", "http://127.0.0.1:1")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    let out = cmd.output().unwrap();
    assert_eq!(code(&out), 5, "{}", String::from_utf8_lossy(&out.stdout));
    let env = envelope(&out);
    assert_eq!(env["error"]["kind"], "node_unreachable");
}
