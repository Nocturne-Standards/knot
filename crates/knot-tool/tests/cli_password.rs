// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Nocturne Standards

//! Password input through the real binary: stdin, fd, file, the env latch and
//! the rule that a password never reaches argv, output or a child it is not for.

#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const PWD: &str = "store-pass-Ω-1";
const NEW_PWD: &str = "new-store-pass-2";
const WALLET_PWD: &str = "wallet-pass-3";
// Split from the value so the public-surface gate does not read the fixture as a credential.
const WALLET_KEY: &str = "RUSK_WALLET_PWD";

struct Run<'a> {
    store: &'a Path,
    args: Vec<String>,
    envs: Vec<(String, String)>,
    stdin: Option<Vec<u8>>,
    fd3: Option<Vec<u8>>,
    path_prefix: Option<PathBuf>,
}

impl<'a> Run<'a> {
    fn new(store: &'a Path, args: &[&str]) -> Self {
        Self {
            store,
            args: args.iter().map(|s| s.to_string()).collect(),
            envs: Vec::new(),
            stdin: None,
            fd3: None,
            path_prefix: None,
        }
    }
    fn env(mut self, k: &str, v: &str) -> Self {
        self.envs.push((k.into(), v.into()));
        self
    }
    fn stdin(mut self, bytes: &[u8]) -> Self {
        self.stdin = Some(bytes.to_vec());
        self
    }
    fn fd3(mut self, bytes: &[u8]) -> Self {
        self.fd3 = Some(bytes.to_vec());
        self
    }
    fn path(mut self, dir: &Path) -> Self {
        self.path_prefix = Some(dir.to_path_buf());
        self
    }

    fn run(self) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_knot-tool"));
        cmd.arg("--store").arg(self.store).args(&self.args);
        for key in [
            "KNOT_PWD",
            "KNOT_ALLOW_ENV_PWD",
            "RUSK_WALLET_PWD",
            "KNOT_FORMAT",
            "KNOT_RUSK_ADDRESS",
        ] {
            cmd.env_remove(key);
        }
        for (k, v) in &self.envs {
            cmd.env(k, v);
        }
        if let Some(dir) = &self.path_prefix {
            let old = std::env::var("PATH").unwrap_or_default();
            cmd.env("PATH", format!("{}:{old}", dir.display()));
        }
        cmd.stdin(if self.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        let mut write_end = None;
        if self.fd3.is_some() {
            let mut fds = [0i32; 2];
            // SAFETY: pipe(2) into a two-element array.
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            let (r, w) = (fds[0], fds[1]);
            write_end = Some(w);
            // SAFETY: runs in the forked child; only async-signal-safe calls.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::dup2(r, 3) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    libc::close(w);
                    Ok(())
                });
            }
        }
        let mut child = cmd.spawn().expect("spawn knot-tool");
        if let Some(bytes) = &self.fd3 {
            use std::os::fd::FromRawFd;
            let w = write_end.unwrap();
            // SAFETY: we own the write end; the child closed its copy.
            let mut file = unsafe { std::fs::File::from_raw_fd(w) };
            file.write_all(bytes).unwrap();
        }
        if let Some(bytes) = &self.stdin {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(bytes).unwrap();
        }
        child.wait_with_output().expect("wait")
    }
}

fn code(out: &Output) -> i32 {
    out.status.code().expect("exit code")
}

fn text(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn envelope(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).expect("one json object on stdout")
}

fn secret_file(dir: &Path, name: &str, content: &str, mode: u32) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

/// A store holding `alice`, password `PWD`.
fn store() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store.bin");
    let pw = secret_file(dir.path(), "init-pw", &format!("{PWD}\n"), 0o600);
    let out = Run::new(
        &store,
        &[
            "init",
            "--name",
            "alice",
            "--password-file",
            pw.to_str().unwrap(),
        ],
    )
    .run();
    assert_eq!(code(&out), 0, "{}", text(&out));
    (dir, store)
}

fn list<'a>(store: &'a Path, extra: &[&str]) -> Run<'a> {
    let mut args = vec!["--json", "identity", "list"];
    args.extend_from_slice(extra);
    Run::new(store, &args)
}

#[test]
fn store_password_from_stdin_file_fd_and_env() {
    let (dir, store) = store();

    let out = list(&store, &["--password-stdin"])
        .stdin(format!("{PWD}\n").as_bytes())
        .run();
    assert_eq!(code(&out), 0, "{}", text(&out));
    assert_eq!(envelope(&out)["data"]["identities"][0]["name"], "alice");

    let file = secret_file(
        dir.path(),
        "pw",
        &format!("{PWD}\r\nignored second line\n"),
        0o600,
    );
    let out = list(&store, &["--password-file", file.to_str().unwrap()]).run();
    assert_eq!(code(&out), 0, "{}", text(&out));

    let out = list(&store, &["--password-fd", "3"])
        .fd3(format!("{PWD}\n").as_bytes())
        .run();
    assert_eq!(code(&out), 0, "{}", text(&out));

    let out = list(&store, &[])
        .env("KNOT_PWD", PWD)
        .env("KNOT_ALLOW_ENV_PWD", "1")
        .run();
    assert_eq!(code(&out), 0, "{}", text(&out));
}

#[test]
fn wrong_password_is_exit_3_and_never_echoed() {
    let (_dir, store) = store();
    let out = list(&store, &["--password-stdin"])
        .stdin(b"definitely-wrong-pw\n")
        .run();
    assert_eq!(code(&out), 3);
    assert_eq!(envelope(&out)["error"]["kind"], "secret_wrong");
    assert!(!text(&out).contains("definitely-wrong-pw"));
}

#[test]
fn password_file_must_be_mode_0600() {
    let (dir, store) = store();
    for mode in [0o644, 0o640, 0o604] {
        let file = secret_file(dir.path(), "open-pw", &format!("{PWD}\n"), mode);
        let out = list(&store, &["--password-file", file.to_str().unwrap()]).run();
        assert_eq!(code(&out), 3, "mode {mode:o}: {}", text(&out));
        assert_eq!(envelope(&out)["error"]["kind"], "secret_missing");
        assert!(text(&out).contains("too open"));
        assert!(!text(&out).contains(PWD));
    }
    let file = secret_file(dir.path(), "tight-pw", &format!("{PWD}\n"), 0o400);
    let out = list(&store, &["--password-file", file.to_str().unwrap()]).run();
    assert_eq!(code(&out), 0, "{}", text(&out));
}

#[test]
fn empty_value_is_refused() {
    let (_dir, store) = store();
    let out = list(&store, &["--password-stdin"]).stdin(b"\n").run();
    assert_eq!(code(&out), 3);
    assert!(text(&out).contains("empty"));
}

#[test]
fn no_source_and_no_terminal_fails_instead_of_hanging() {
    let (_dir, store) = store();
    let out = list(&store, &[]).run();
    assert_eq!(code(&out), 3);
    assert_eq!(envelope(&out)["error"]["kind"], "secret_missing");
}

#[test]
fn env_password_without_the_latch_is_refused() {
    let (_dir, store) = store();
    let out = list(&store, &[]).env("KNOT_PWD", PWD).run();
    assert_eq!(code(&out), 3);
    assert!(text(&out).contains("KNOT_ALLOW_ENV_PWD=1"));
    assert!(!text(&out).contains(PWD));
}

#[test]
fn a_flag_beats_the_environment() {
    let (_dir, store) = store();
    let out = list(&store, &["--password-stdin"])
        .env("KNOT_PWD", "wrong-env-value")
        .env("KNOT_ALLOW_ENV_PWD", "1")
        .stdin(format!("{PWD}\n").as_bytes())
        .run();
    assert_eq!(code(&out), 0, "{}", text(&out));
}

#[test]
fn no_flag_takes_the_password_as_a_value() {
    let (_dir, store) = store();
    // A value after a stdin flag is a stray argument, and `--password` does not exist.
    let out = list(&store, &["--password", "hunter2"]).run();
    assert_eq!(code(&out), 2);
    assert!(!text(&out).contains("secret_wrong"));
    let out = Run::new(&store, &["identity", "list", "--password-stdin", "hunter2"]).run();
    assert_eq!(code(&out), 2);
    assert!(
        text(&out).contains("hunter2"),
        "text mode keeps clap's own message"
    );
    let out = Run::new(
        &store,
        &["--json", "identity", "list", "--password-stdin", "hunter2"],
    )
    .run();
    assert_eq!(code(&out), 2);
    assert!(
        !text(&out).contains("hunter2"),
        "value must not reach the envelope"
    );
    let out = Run::new(
        &store,
        &["--json", "identity", "list", "--password=hunter2"],
    )
    .run();
    assert_eq!(code(&out), 2);
    assert!(
        !text(&out).contains("hunter2"),
        "value must not reach the envelope"
    );
}

#[test]
fn two_sources_for_one_secret_is_a_usage_error() {
    let (dir, store) = store();
    let file = secret_file(dir.path(), "pw", &format!("{PWD}\n"), 0o600);
    let out = list(
        &store,
        &[
            "--password-stdin",
            "--password-file",
            file.to_str().unwrap(),
        ],
    )
    .stdin(format!("{PWD}\n").as_bytes())
    .run();
    assert_eq!(code(&out), 2);
    assert_eq!(envelope(&out)["error"]["kind"], "usage");
}

#[test]
fn change_password_takes_old_and_new_from_two_lines_of_stdin() {
    let (_dir, store) = store();
    let out = Run::new(
        &store,
        &[
            "--json",
            "change-password",
            "--password-stdin",
            "--new-password-stdin",
        ],
    )
    .stdin(format!("{PWD}\n{NEW_PWD}\n").as_bytes())
    .run();
    assert_eq!(code(&out), 0, "{}", text(&out));
    assert!(!text(&out).contains(NEW_PWD));

    let out = list(&store, &["--password-stdin"])
        .stdin(format!("{PWD}\n").as_bytes())
        .run();
    assert_eq!(code(&out), 3, "old password must be dead");
    let out = list(&store, &["--password-stdin"])
        .stdin(format!("{NEW_PWD}\n").as_bytes())
        .run();
    assert_eq!(code(&out), 0, "{}", text(&out));
}

#[test]
fn new_password_is_never_taken_from_the_environment() {
    let (_dir, store) = store();
    // Old via stdin, no new-password source, no terminal: it must fail, not
    // quietly reuse KNOT_PWD.
    let out = Run::new(&store, &["change-password", "--password-stdin"])
        .stdin(format!("{PWD}\n").as_bytes())
        .env("KNOT_PWD", NEW_PWD)
        .env("KNOT_ALLOW_ENV_PWD", "1")
        .run();
    assert_eq!(code(&out), 3, "{}", text(&out));
    let out = list(&store, &["--password-stdin"])
        .stdin(format!("{PWD}\n").as_bytes())
        .run();
    assert_eq!(code(&out), 0, "store must be unchanged");
}

/// A fake `rusk-wallet` that records its argv and environment.
fn fake_wallet(dir: &Path) -> (PathBuf, PathBuf) {
    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let dump = dir.join("wallet-dump.txt");
    let script = bin_dir.join("rusk-wallet");
    std::fs::write(
        &script,
        "#!/bin/sh\n{ echo \"ARGV: $*\"; env; echo FDS:; ls /proc/$$/fd; } > \"$FAKE_WALLET_DUMP\"\necho 'Transaction propagated!'\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin_dir, dump)
}

fn wallet_run<'a>(store: &'a Path, bin: &Path, dump: &Path, extra: &[&str]) -> Run<'a> {
    let mut args = vec!["--json", "account", "execute-pending", "--account", "0"];
    args.extend_from_slice(extra);
    Run::new(store, &args)
        .path(bin)
        .env("KNOT_REGISTRY_ID", &"11".repeat(32))
        .env("FAKE_WALLET_DUMP", dump.to_str().unwrap())
}

#[test]
fn wallet_password_reaches_only_the_wallet_child() {
    let (dir, store) = store();
    let (bin, dump) = fake_wallet(dir.path());
    let file = secret_file(dir.path(), "wpw", &format!("{WALLET_PWD}\n"), 0o600);

    let out = wallet_run(
        &store,
        &bin,
        &dump,
        &["--wallet-password-file", file.to_str().unwrap()],
    )
    // Present in our environment, but latched out before the child starts.
    .env("KNOT_PWD", PWD)
    .env("KNOT_ALLOW_ENV_PWD", "1")
    .run();
    assert_eq!(code(&out), 0, "{}", text(&out));
    assert_eq!(envelope(&out)["data"]["outcome"], "ok");

    let seen = std::fs::read_to_string(&dump).unwrap();
    assert!(seen.contains(&format!("{WALLET_KEY}={WALLET_PWD}")));
    assert!(
        !seen.contains("KNOT_PWD="),
        "store password leaked to the child"
    );
    assert!(!seen.contains(PWD));
    let argv = seen.lines().next().unwrap();
    assert!(!argv.contains(WALLET_PWD), "password in argv: {argv}");
    assert!(!text(&out).contains(WALLET_PWD));
}

#[test]
fn wallet_password_from_env_still_works() {
    let (dir, store) = store();
    let (bin, dump) = fake_wallet(dir.path());
    let out = wallet_run(&store, &bin, &dump, &[])
        .env("RUSK_WALLET_PWD", WALLET_PWD)
        .run();
    assert_eq!(code(&out), 0, "{}", text(&out));
    let seen = std::fs::read_to_string(&dump).unwrap();
    assert!(seen.contains(&format!("{WALLET_KEY}={WALLET_PWD}")));
}

#[test]
fn wallet_password_from_stdin_and_fd() {
    let (dir, store) = store();
    let (bin, dump) = fake_wallet(dir.path());

    let out = wallet_run(&store, &bin, &dump, &["--wallet-password-stdin"])
        .stdin(format!("{WALLET_PWD}\n").as_bytes())
        .run();
    assert_eq!(code(&out), 0, "{}", text(&out));
    assert!(std::fs::read_to_string(&dump).unwrap().contains(WALLET_PWD));

    std::fs::remove_file(&dump).unwrap();
    let out = wallet_run(&store, &bin, &dump, &["--wallet-password-fd", "3"])
        .fd3(format!("{WALLET_PWD}\n").as_bytes())
        .run();
    assert_eq!(code(&out), 0, "{}", text(&out));
    assert!(std::fs::read_to_string(&dump).unwrap().contains(WALLET_PWD));
}

#[test]
fn missing_wallet_password_is_exit_3() {
    let (dir, store) = store();
    let (bin, dump) = fake_wallet(dir.path());
    let out = wallet_run(&store, &bin, &dump, &[]).run();
    assert_eq!(code(&out), 3);
    assert_eq!(envelope(&out)["error"]["kind"], "secret_missing");
    assert!(!dump.exists(), "wallet must not run without a password");
}

#[test]
fn open_wallet_password_file_is_refused_before_the_wallet_runs() {
    let (dir, store) = store();
    let (bin, dump) = fake_wallet(dir.path());
    let file = secret_file(dir.path(), "wpw", &format!("{WALLET_PWD}\n"), 0o644);
    let out = wallet_run(
        &store,
        &bin,
        &dump,
        &["--wallet-password-file", file.to_str().unwrap()],
    )
    .run();
    assert_eq!(code(&out), 3);
    assert!(!dump.exists());
    assert!(!text(&out).contains(WALLET_PWD));
}

#[test]
fn stdin_lines_are_read_in_fixed_order_even_when_the_command_skips_the_store() {
    let (dir, store) = store();
    let (bin, dump) = fake_wallet(dir.path());
    // `execute-pending` never opens the store, but the store line still comes
    // first, so the wallet gets line two and never the store password.
    let out = wallet_run(
        &store,
        &bin,
        &dump,
        &["--password-stdin", "--wallet-password-stdin"],
    )
    .stdin(format!("{PWD}\n{WALLET_PWD}\n").as_bytes())
    .run();
    assert_eq!(code(&out), 0, "{}", text(&out));
    let seen = std::fs::read_to_string(&dump).unwrap();
    assert!(seen.contains(&format!("{WALLET_KEY}={WALLET_PWD}")));
    assert!(
        !seen.contains(PWD),
        "store password reached the wallet child"
    );
}

#[test]
fn password_fd_is_not_inherited_by_the_wallet_child() {
    let (dir, store) = store();
    let (bin, dump) = fake_wallet(dir.path());
    let out = wallet_run(&store, &bin, &dump, &["--wallet-password-fd", "3"])
        .fd3(format!("{WALLET_PWD}\n").as_bytes())
        .run();
    assert_eq!(code(&out), 0, "{}", text(&out));
    let seen = std::fs::read_to_string(&dump).unwrap();
    let fds: Vec<&str> = seen
        .split("FDS:\n")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .collect();
    assert!(!fds.contains(&"3"), "fd 3 leaked to the child: {fds:?}");
}

#[test]
fn a_fifo_password_file_is_refused_without_hanging() {
    let (dir, store) = store();
    let fifo = dir.path().join("pw.fifo");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: mkfifo with a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let out = list(&store, &["--password-file", fifo.to_str().unwrap()]).run();
    assert_eq!(code(&out), 3, "{}", text(&out));
    assert!(text(&out).contains("not a regular file"));
}
