// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Nocturne Standards

//! Output mode, the JSON envelope, error kinds and exit codes of the CLI.
//!
//! In text mode `say!` is `println!`, so human output is unchanged. In json
//! mode `say!` prints nothing: every command returns a `data` value instead and
//! `main` prints exactly one envelope line on stdout. Warnings and hints go
//! through `note_out` / `note_err`: text mode prints them where they always
//! went, json mode collects them into the envelope's `notes`.

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

/// Envelope version. Fields may be added within a version; removing or
/// retyping one bumps it.
pub const SCHEMA: u32 = 1;

static JSON_MODE: AtomicBool = AtomicBool::new(false);
static NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn set_json(on: bool) {
    JSON_MODE.store(on, Ordering::Relaxed);
}

pub fn is_json() -> bool {
    JSON_MODE.load(Ordering::Relaxed)
}

/// Human stdout line. Silent in json mode (the data value carries the facts).
pub fn say(args: fmt::Arguments<'_>) {
    if !is_json() {
        println!("{args}");
    }
}

#[macro_export]
macro_rules! say {
    ($($t:tt)*) => { $crate::out::say(format_args!($($t)*)) };
}

fn push_note(msg: String) {
    if let Ok(mut notes) = NOTES.lock() {
        notes.push(msg);
    }
}

/// A hint or note that text mode prints on stdout.
pub fn note_out(msg: impl Into<String>) {
    let msg = msg.into();
    if is_json() {
        push_note(msg);
    } else {
        println!("{msg}");
    }
}

/// A warning that text mode prints on stderr.
pub fn note_err(msg: impl Into<String>) {
    let msg = msg.into();
    if is_json() {
        push_note(msg);
    } else {
        eprintln!("{msg}");
    }
}

fn take_notes() -> Vec<String> {
    NOTES
        .lock()
        .map(|mut n| std::mem::take(&mut *n))
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Usage,
    SecretMissing,
    SecretWrong,
    ConfirmRequired,
    NotFound,
    DigestMismatch,
    NodeUnreachable,
    ContractPanic,
    Internal,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorKind::Usage => "usage",
            ErrorKind::SecretMissing => "secret_missing",
            ErrorKind::SecretWrong => "secret_wrong",
            ErrorKind::ConfirmRequired => "confirm_required",
            ErrorKind::NotFound => "not_found",
            ErrorKind::DigestMismatch => "digest_mismatch",
            ErrorKind::NodeUnreachable => "node_unreachable",
            ErrorKind::ContractPanic => "contract_panic",
            ErrorKind::Internal => "internal",
        }
    }

    /// 0 ok, 1 internal (and not found), 2 usage, 3 secret, 4 confirm required,
    /// 5 node unreachable, 6 contract panic, 7 digest mismatch.
    pub fn exit_code(self) -> u8 {
        match self {
            ErrorKind::Internal | ErrorKind::NotFound => 1,
            ErrorKind::Usage => 2,
            ErrorKind::SecretMissing | ErrorKind::SecretWrong => 3,
            ErrorKind::ConfirmRequired => 4,
            ErrorKind::NodeUnreachable => 5,
            ErrorKind::ContractPanic => 6,
            ErrorKind::DigestMismatch => 7,
        }
    }
}

/// An error with a stable kind. `data` carries the preview or write log when
/// there is one.
#[derive(Debug)]
pub struct CliError {
    pub kind: ErrorKind,
    pub message: String,
    pub data: Option<Value>,
}

impl CliError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

/// Kind, message and data for any error. Typed errors keep their kind; a
/// failed connection to a node (or collector) is `node_unreachable`; the rest
/// is `internal`.
pub fn classify(err: &anyhow::Error) -> (ErrorKind, String, Option<Value>) {
    for cause in err.chain() {
        if let Some(cli) = cause.downcast_ref::<CliError>() {
            return (cli.kind, cli.message.clone(), cli.data.clone());
        }
    }
    for cause in err.chain() {
        if let Some(http) = cause.downcast_ref::<reqwest::Error>()
            && (http.is_connect() || http.is_timeout())
        {
            return (ErrorKind::NodeUnreachable, format!("{err:#}"), None);
        }
    }
    (ErrorKind::Internal, format!("{err:#}"), None)
}

pub fn success_envelope(command: &str, data: Value) -> Value {
    json!({
        "schema": SCHEMA,
        "ok": true,
        "command": command,
        "data": data,
        "notes": take_notes(),
    })
}

pub fn error_envelope(
    command: Option<&str>,
    kind: ErrorKind,
    message: &str,
    data: Option<Value>,
) -> Value {
    let mut env = json!({
        "schema": SCHEMA,
        "ok": false,
        "command": command,
        "error": { "kind": kind.as_str(), "message": message },
        "notes": take_notes(),
    });
    if let (Some(data), Some(obj)) = (data, env.as_object_mut()) {
        obj.insert("data".into(), data);
    }
    env
}

/// Replaces whatever follows a `--*password*` flag in argv (a stray value, or the
/// part after `=`) wherever it shows in `message`. A usage error echoes argv, so
/// a password typed as a value must not travel into the envelope.
pub fn redact_password_values(message: &str, args: &[String]) -> String {
    let mut out = message.to_string();
    let mut it = args.iter().skip(1).peekable();
    while let Some(arg) = it.next() {
        if !arg.starts_with("--") || !arg.contains("password") {
            continue;
        }
        let value = match arg.split_once('=') {
            Some((_, v)) => Some(v),
            None => it
                .peek()
                .map(|v| v.as_str())
                .filter(|v| !v.starts_with('-')),
        };
        if let Some(v) = value.filter(|v| !v.is_empty()) {
            out = out.replace(v, "<redacted>");
        }
    }
    out
}

/// One compact line on stdout.
pub fn print_envelope(env: &Value) {
    println!("{env}");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
}

/// `--format` wins over `--json`; both win over `KNOT_FORMAT`; default text.
pub fn resolve_format(
    flag: Option<Format>,
    json_alias: bool,
    env_value: Option<&str>,
) -> Result<Format, CliError> {
    if let Some(f) = flag {
        return Ok(f);
    }
    if json_alias {
        return Ok(Format::Json);
    }
    match env_value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(Format::Text),
        Some("text") => Ok(Format::Text),
        Some("json") => Ok(Format::Json),
        Some(other) => Err(CliError::new(
            ErrorKind::Usage,
            format!("KNOT_FORMAT must be `text` or `json`, got `{other}`"),
        )),
    }
}

/// True when argv or the environment ask for json. Used only to shape a clap
/// usage error, which happens before the flags are parsed.
pub fn argv_wants_json(args: &[String], env_value: Option<&str>) -> bool {
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        if a == "--" {
            break;
        }
        if a == "--json" || a == "--format=json" {
            return true;
        }
        if a == "--format" {
            return it.next().is_some_and(|v| v == "json");
        }
        if a == "--format=text" {
            return false;
        }
    }
    env_value.map(str::trim) == Some("json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_the_table() {
        let table = [
            (ErrorKind::Internal, 1),
            (ErrorKind::NotFound, 1),
            (ErrorKind::Usage, 2),
            (ErrorKind::SecretMissing, 3),
            (ErrorKind::SecretWrong, 3),
            (ErrorKind::ConfirmRequired, 4),
            (ErrorKind::NodeUnreachable, 5),
            (ErrorKind::ContractPanic, 6),
            (ErrorKind::DigestMismatch, 7),
        ];
        for (kind, code) in table {
            assert_eq!(kind.exit_code(), code, "{kind:?}");
        }
    }

    #[test]
    fn format_precedence_flag_then_alias_then_env() {
        assert_eq!(
            resolve_format(Some(Format::Text), true, Some("json")).unwrap(),
            Format::Text
        );
        assert_eq!(
            resolve_format(None, true, Some("text")).unwrap(),
            Format::Json
        );
        assert_eq!(
            resolve_format(None, false, Some("json")).unwrap(),
            Format::Json
        );
        assert_eq!(resolve_format(None, false, None).unwrap(), Format::Text);
        assert_eq!(resolve_format(None, false, Some("")).unwrap(), Format::Text);
    }

    #[test]
    fn bad_env_format_is_a_usage_error() {
        let err = resolve_format(None, false, Some("yaml")).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Usage);
    }

    #[test]
    fn typed_error_keeps_kind_through_context() {
        let err = anyhow::Error::new(CliError::new(ErrorKind::DigestMismatch, "nope"))
            .context("while approving");
        let (kind, message, _) = classify(&err);
        assert_eq!(kind, ErrorKind::DigestMismatch);
        assert_eq!(message, "nope");
    }

    #[test]
    fn plain_error_is_internal() {
        let (kind, message, data) = classify(&anyhow::anyhow!("boom"));
        assert_eq!(kind, ErrorKind::Internal);
        assert_eq!(message, "boom");
        assert!(data.is_none());
    }

    #[test]
    fn envelopes_have_the_documented_shape() {
        let ok = success_envelope("account.next-id", json!({"next_account_id": 3}));
        assert_eq!(ok["schema"], 1);
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["command"], "account.next-id");
        assert_eq!(ok["data"]["next_account_id"], 3);
        assert!(ok["notes"].as_array().unwrap().is_empty());

        let bad = error_envelope(
            Some("proposal.approve"),
            ErrorKind::ConfirmRequired,
            "preview only",
            Some(json!({"preview": {}})),
        );
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["error"]["kind"], "confirm_required");
        assert!(bad["data"]["preview"].is_object());

        let no_cmd = error_envelope(None, ErrorKind::Usage, "bad flag", None);
        assert!(no_cmd["command"].is_null());
        assert!(no_cmd.get("data").is_none());
    }

    #[test]
    fn password_values_are_redacted_from_usage_text() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let msg = "error: unexpected argument 'hunter2' found";
        let got = redact_password_values(msg, &a(&["k", "--password-stdin", "hunter2"]));
        assert!(!got.contains("hunter2"));
        let got = redact_password_values(
            "unexpected argument '--password=hunter2'",
            &a(&["k", "--password=hunter2"]),
        );
        assert!(!got.contains("hunter2"));
        // Untouched when no password flag is present.
        assert_eq!(redact_password_values(msg, &a(&["k", "x"])), msg);
    }

    #[test]
    fn argv_scan_finds_json_requests() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(argv_wants_json(&a(&["knot-tool", "--json", "x"]), None));
        assert!(argv_wants_json(
            &a(&["knot-tool", "--format", "json"]),
            None
        ));
        assert!(argv_wants_json(&a(&["knot-tool", "--format=json"]), None));
        assert!(!argv_wants_json(&a(&["knot-tool", "x"]), None));
        assert!(argv_wants_json(&a(&["knot-tool", "x"]), Some("json")));
        assert!(!argv_wants_json(
            &a(&["knot-tool", "--format=text"]),
            Some("json")
        ));
    }
}
