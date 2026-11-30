// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Nocturne Standards

//! Where the CLI's passwords come from.
//!
//! Each secret takes at most one source: stdin, an open file descriptor
//! (Unix only), a file, or the environment. No flag takes the secret as its
//! value, so a password never reaches argv. Errors name the source, never the
//! value.
//!
//! The environment is latched once, before any thread starts: the values move
//! into `Zeroizing` and are removed from the process environment, so no child
//! process inherits them. The wallet password reaches `rusk-wallet` only through
//! `Command::env` on that one child. (`/proc/<pid>/environ` still shows the
//! original block of the running process; that is an OS limit.)

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use zeroize::Zeroizing;

use crate::out::{CliError, ErrorKind};

/// Longest accepted password line, in bytes. A longer line is almost certainly
/// the wrong file.
const MAX_SECRET_LEN: usize = 4096;

pub const STORE_ENV: &str = "KNOT_PWD";
pub const STORE_ENV_GATE: &str = "KNOT_ALLOW_ENV_PWD";
pub const WALLET_ENV: &str = "RUSK_WALLET_PWD";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Stdin,
    /// Unix only. Must be 3 or higher; stdin has its own flag.
    Fd(i32),
    File(PathBuf),
}

impl Source {
    fn describe(&self) -> String {
        match self {
            Source::Stdin => "stdin".to_string(),
            Source::Fd(n) => format!("fd {n}"),
            Source::File(p) => format!("file {}", p.display()),
        }
    }

    /// Reads one line from this source. Stdin, fds and files are read one byte
    /// at a time so nothing past the line is consumed: two secrets can share
    /// one stream, in the order they are asked for.
    pub fn read(&self) -> Result<Zeroizing<String>, CliError> {
        let missing = |why: String| {
            CliError::new(
                ErrorKind::SecretMissing,
                format!("cannot read a password from {}: {why}", self.describe()),
            )
        };
        match self {
            Source::Stdin => read_stdin_line().map_err(|e| missing(e.to_string())),
            Source::Fd(n) => read_fd_line(*n).map_err(|e| missing(e.to_string())),
            Source::File(path) => read_file_line(path).map_err(|e| missing(e.to_string())),
        }
    }
}

#[cfg(unix)]
fn read_stdin_line() -> Result<Zeroizing<String>, SecretReadError> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return Err(SecretReadError::Other(
            "stdin is a terminal and the typed password would echo; omit the flag to be prompted"
                .into(),
        ));
    }
    // Not `std::io::stdin()`: its buffer would swallow bytes past the line.
    read_fd_unchecked(0)
}

#[cfg(not(unix))]
fn read_stdin_line() -> Result<Zeroizing<String>, SecretReadError> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return Err(SecretReadError::Other(
            "stdin is a terminal and the typed password would echo; omit the flag to be prompted"
                .into(),
        ));
    }
    take_line(&mut std::io::stdin().lock())
}

#[cfg(unix)]
fn read_fd_line(fd: i32) -> Result<Zeroizing<String>, SecretReadError> {
    if fd < 3 {
        return Err(SecretReadError::Other(
            "the fd must be 3 or higher; use the stdin flag for stdin".into(),
        ));
    }
    // SAFETY: fcntl with F_GETFD only inspects the descriptor.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
        return Err(SecretReadError::Other("the fd is not open".into()));
    }
    // SAFETY: isatty only inspects the descriptor.
    if unsafe { libc::isatty(fd) } == 1 {
        return Err(SecretReadError::Other(
            "the fd is a terminal and the typed password would echo; omit the flag to be prompted"
                .into(),
        ));
    }
    // The wallet child and the browser opener must not inherit this stream.
    // SAFETY: fcntl on a descriptor we just checked is open.
    let cloexec_ok = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        flags != -1 && libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) != -1
    };
    if !cloexec_ok {
        return Err(SecretReadError::Other(
            "cannot mark the fd close-on-exec".into(),
        ));
    }
    read_fd_unchecked(fd)
}

#[cfg(unix)]
fn read_fd_unchecked(fd: i32) -> Result<Zeroizing<String>, SecretReadError> {
    use std::mem::ManuallyDrop;
    use std::os::fd::FromRawFd;
    // SAFETY: the caller named this fd for us to read. ManuallyDrop keeps it
    // open, so a second secret can continue on the same stream.
    let mut file = ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    take_line(&mut *file)
}

#[cfg(not(unix))]
fn read_fd_line(_fd: i32) -> Result<Zeroizing<String>, SecretReadError> {
    Err(SecretReadError::Other(
        "fd input is Unix only; use stdin or a file".into(),
    ))
}

fn read_file_line(path: &Path) -> Result<Zeroizing<String>, SecretReadError> {
    let mut file = open_password_file(path)?;
    // fstat on the open handle, so the file cannot change between check and read.
    let meta = file
        .metadata()
        .map_err(|e| SecretReadError::Other(e.to_string()))?;
    if !meta.is_file() {
        return Err(SecretReadError::Other("not a regular file".into()));
    }
    check_file_mode(&meta)?;
    take_line(&mut file)
}

/// Non-blocking, so a FIFO with no writer or a device node cannot hang us before
/// the regular-file check; close-on-exec, so no child inherits it.
#[cfg(unix)]
fn open_password_file(path: &Path) -> Result<std::fs::File, SecretReadError> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY)
        .open(path)
        .map_err(|e| SecretReadError::Other(e.to_string()))
}

#[cfg(not(unix))]
fn open_password_file(path: &Path) -> Result<std::fs::File, SecretReadError> {
    std::fs::File::open(path).map_err(|e| SecretReadError::Other(e.to_string()))
}

#[cfg(unix)]
fn check_file_mode(meta: &std::fs::Metadata) -> Result<(), SecretReadError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // SAFETY: geteuid has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(SecretReadError::Other(
            "the file is owned by another user".into(),
        ));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(SecretReadError::Other(format!(
            "mode {mode:o} is too open; run chmod 600"
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_file_mode(_meta: &std::fs::Metadata) -> Result<(), SecretReadError> {
    // No mode bits to check here; keep the file in a private folder.
    Ok(())
}

#[derive(Debug)]
pub enum SecretReadError {
    Empty,
    TooLong,
    NotUtf8,
    Other(String),
}

impl std::fmt::Display for SecretReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretReadError::Empty => f.write_str("the password line is empty"),
            SecretReadError::TooLong => write!(f, "the line is longer than {MAX_SECRET_LEN} bytes"),
            SecretReadError::NotUtf8 => f.write_str("the line is not UTF-8"),
            SecretReadError::Other(m) => f.write_str(m),
        }
    }
}

/// One line, byte by byte. Strips one trailing `\n` or `\r\n` and nothing
/// else. An empty line is refused.
pub fn take_line<R: Read>(reader: &mut R) -> Result<Zeroizing<String>, SecretReadError> {
    // Full capacity up front: a growing Vec would free old copies unzeroed.
    let mut buf: Zeroizing<Vec<u8>> = Zeroizing::new(Vec::with_capacity(MAX_SECRET_LEN + 1));
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if buf.len() >= MAX_SECRET_LEN {
                    return Err(SecretReadError::TooLong);
                }
                buf.push(byte[0]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(SecretReadError::Other(e.to_string())),
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    if buf.is_empty() {
        return Err(SecretReadError::Empty);
    }
    let bytes = std::mem::take(&mut *buf);
    match String::from_utf8(bytes) {
        Ok(s) => Ok(Zeroizing::new(s)),
        Err(e) => {
            let mut raw = e.into_bytes();
            zeroize::Zeroize::zeroize(&mut raw);
            Err(SecretReadError::NotUtf8)
        }
    }
}

/// The three secrets a command may ask for, each with at most one flag source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sources {
    pub store: Option<Source>,
    pub new: Option<Source>,
    pub wallet: Option<Source>,
}

/// Builds a source from one flag trio; two of them is a usage error.
pub fn source_from_flags(
    secret: &str,
    stdin: bool,
    fd: Option<i32>,
    file: Option<&Path>,
) -> Result<Option<Source>, CliError> {
    let given = usize::from(stdin) + usize::from(fd.is_some()) + usize::from(file.is_some());
    if given > 1 {
        return Err(CliError::new(
            ErrorKind::Usage,
            format!("give the {secret} password from one source only (stdin, fd or file)"),
        ));
    }
    if stdin {
        return Ok(Some(Source::Stdin));
    }
    if let Some(n) = fd {
        return Ok(Some(Source::Fd(n)));
    }
    Ok(file.map(|p| Source::File(p.to_path_buf())))
}

/// Secrets read from flag sources at startup, plus the latched environment.
struct State {
    store: Option<Zeroizing<String>>,
    new: Option<Zeroizing<String>>,
    wallet: Option<Zeroizing<String>>,
    /// `KNOT_PWD`, kept only when `KNOT_ALLOW_ENV_PWD=1`.
    env_store: Option<Zeroizing<String>>,
    /// `KNOT_PWD` was set but the latch variable was not.
    env_store_refused: bool,
    env_wallet: Option<Zeroizing<String>>,
}

static STATE: Mutex<State> = Mutex::new(State {
    store: None,
    new: None,
    wallet: None,
    env_store: None,
    env_store_refused: false,
    env_wallet: None,
});

fn non_empty(v: Option<String>) -> Option<Zeroizing<String>> {
    v.filter(|s| !s.is_empty()).map(Zeroizing::new)
}

/// Takes the password variables out of the environment. Call first in `main`,
/// while the process has one thread.
pub fn latch_env() {
    latch_from(|k| std::env::var(k).ok());
    for key in [STORE_ENV, WALLET_ENV] {
        // SAFETY: called at the top of `main` before any thread exists, so no
        // other thread can read the environment while it changes.
        unsafe { std::env::remove_var(key) };
    }
}

fn latch_from(get: impl Fn(&str) -> Option<String>) {
    let allowed = get(STORE_ENV_GATE).as_deref() == Some("1");
    let store = non_empty(get(STORE_ENV));
    let wallet = non_empty(get(WALLET_ENV));
    if let Ok(mut st) = STATE.lock() {
        st.env_store_refused = store.is_some() && !allowed;
        st.env_store = if allowed { store } else { None };
        st.env_wallet = wallet;
    }
}

/// Reads every flag source now, in the fixed order store, new, wallet, so two
/// secrets on one stream always get their lines in that order, whatever the
/// command does later. A flag the command never uses is still read.
pub fn load_sources(sources: Sources) -> Result<(), CliError> {
    let store = sources.store.map(|s| s.read()).transpose()?;
    let new = sources.new.map(|s| s.read()).transpose()?;
    let wallet = sources.wallet.map(|s| s.read()).transpose()?;
    let mut st = STATE.lock().map_err(|_| poisoned())?;
    st.store = store;
    st.new = new;
    st.wallet = wallet;
    Ok(())
}

/// The store password from its flag source, else the latched env value.
/// `Ok(None)` means ask on the terminal.
pub fn store_password() -> Result<Option<Zeroizing<String>>, CliError> {
    let st = STATE.lock().map_err(|_| poisoned())?;
    if let Some(p) = &st.store {
        return Ok(Some(p.clone()));
    }
    drop(st);
    env_store_password()
}

/// Like `store_password`, but hands the value over and leaves no copy here, for
/// the one caller that keeps it for the whole process (`serve`). Without a flag
/// or env value it returns `Ok(None)`: ask on the terminal.
pub fn take_store_password() -> Result<Option<Zeroizing<String>>, CliError> {
    let mut st = STATE.lock().map_err(|_| poisoned())?;
    if let Some(p) = st.store.take() {
        return Ok(Some(p));
    }
    if st.env_store_refused {
        drop(st);
        return env_store_password();
    }
    Ok(st.env_store.take())
}

/// Drops every held secret, which zeroizes it. Call before the process ends.
pub fn wipe() {
    if let Ok(mut st) = STATE.lock() {
        st.store = None;
        st.new = None;
        st.wallet = None;
        st.env_store = None;
        st.env_wallet = None;
    }
}

fn env_store_password() -> Result<Option<Zeroizing<String>>, CliError> {
    let st = STATE.lock().map_err(|_| poisoned())?;
    if st.env_store_refused {
        return Err(CliError::new(
            ErrorKind::SecretMissing,
            format!(
                "{STORE_ENV} is set but {STORE_ENV_GATE}=1 is required to honor it \
                 (refusing env password to reduce casual leakage — set both for scripting, \
                 or use --password-stdin / --password-fd / --password-file)"
            ),
        ));
    }
    Ok(st.env_store.clone())
}

/// A new password from its flag source. Never from the environment.
/// `Ok(None)` means ask on the terminal, twice.
pub fn new_password() -> Result<Option<Zeroizing<String>>, CliError> {
    let st = STATE.lock().map_err(|_| poisoned())?;
    Ok(st.new.clone())
}

/// The password of the first store: the new-password flag, else the store
/// flag, else `KNOT_PWD` as latched. `init` has always taken `KNOT_PWD` here.
pub fn first_store_password() -> Result<Option<Zeroizing<String>>, CliError> {
    if let Some(p) = new_password()? {
        return Ok(Some(p));
    }
    store_password()
}

/// The `rusk-wallet` password: its flag source, else `RUSK_WALLET_PWD` as
/// latched. Never prompted.
pub fn wallet_password() -> Result<Zeroizing<String>, CliError> {
    let st = STATE.lock().map_err(|_| poisoned())?;
    st.wallet
        .clone()
        .or_else(|| st.env_wallet.clone())
        .ok_or_else(|| {
            CliError::new(
                ErrorKind::SecretMissing,
                format!(
                    "no wallet password: set {WALLET_ENV} or pass --wallet-password-stdin, \
                 --wallet-password-fd or --wallet-password-file \
                 (the rusk-wallet keystore password, for gas-paying testnet writes)"
                ),
            )
        })
}

fn poisoned() -> CliError {
    CliError::new(ErrorKind::Internal, "secret state is poisoned")
}

/// The error for a command that needs a password and cannot prompt.
pub fn no_tty_error(what: &str) -> CliError {
    CliError::new(
        ErrorKind::SecretMissing,
        format!(
            "no {what} password: stdin is not a terminal and no source was given \
             (use --password-stdin, --password-fd, --password-file, or {STORE_ENV} with {STORE_ENV_GATE}=1)"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Tests that touch the global `STATE` run one at a time.
    static STATE_TESTS: Mutex<()> = Mutex::new(());

    fn line(input: &[u8]) -> Result<String, SecretReadError> {
        take_line(&mut Cursor::new(input.to_vec())).map(|z| z.to_string())
    }

    #[test]
    fn strips_one_newline_or_crlf_and_nothing_else() {
        assert_eq!(line(b"hunter2\n").unwrap(), "hunter2");
        assert_eq!(line(b"hunter2\r\n").unwrap(), "hunter2");
        assert_eq!(line(b"hunter2").unwrap(), "hunter2");
        assert_eq!(line(b" pad \n").unwrap(), " pad ");
        assert_eq!(line(b"a\n\n").unwrap(), "a");
        // Only one trailing CR goes.
        assert_eq!(line(b"a\r\r\n").unwrap(), "a\r");
    }

    #[test]
    fn reads_exactly_one_line_and_leaves_the_rest() {
        let mut cur = Cursor::new(b"first\nsecond\nthird\n".to_vec());
        assert_eq!(&*take_line(&mut cur).unwrap(), "first");
        assert_eq!(&*take_line(&mut cur).unwrap(), "second");
        assert_eq!(&*take_line(&mut cur).unwrap(), "third");
        assert!(matches!(take_line(&mut cur), Err(SecretReadError::Empty)));
    }

    #[test]
    fn refuses_empty_oversized_and_non_utf8() {
        assert!(matches!(line(b"\n"), Err(SecretReadError::Empty)));
        assert!(matches!(line(b""), Err(SecretReadError::Empty)));
        assert!(matches!(line(b"\r\n"), Err(SecretReadError::Empty)));
        assert!(matches!(
            line(&vec![b'x'; MAX_SECRET_LEN + 1]),
            Err(SecretReadError::TooLong)
        ));
        assert!(matches!(
            line(&[0xff, 0xfe, b'\n']),
            Err(SecretReadError::NotUtf8)
        ));
    }

    #[test]
    fn two_sources_for_one_secret_is_a_usage_error() {
        let err = source_from_flags("store", true, Some(3), None).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Usage);
        let err = source_from_flags("store", false, Some(3), Some(Path::new("/x"))).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Usage);
        assert_eq!(source_from_flags("store", false, None, None).unwrap(), None);
        assert_eq!(
            source_from_flags("store", false, Some(4), None).unwrap(),
            Some(Source::Fd(4))
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_must_be_private_and_regular() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pw");
        std::fs::write(&path, "s3cret-value\n").unwrap();

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = Source::File(path.clone()).read().unwrap_err();
        assert_eq!(err.kind, ErrorKind::SecretMissing);
        assert!(err.message.contains("too open"));
        assert!(!err.message.contains("s3cret-value"));

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(&*Source::File(path.clone()).read().unwrap(), "s3cret-value");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert_eq!(&*Source::File(path).read().unwrap(), "s3cret-value");

        let err = Source::File(dir.path().to_path_buf()).read().unwrap_err();
        assert!(err.message.contains("not a regular file"));
    }

    #[cfg(unix)]
    #[test]
    fn fd_source_reads_lines_in_order_and_refuses_low_or_closed_fds() {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        let mut fds = [0i32; 2];
        // SAFETY: plain pipe(2) into a two-element array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let mut writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        writer.write_all(b"one\ntwo\n").unwrap();
        drop(writer);
        let src = Source::Fd(fds[0]);
        assert_eq!(&*src.read().unwrap(), "one");
        assert_eq!(&*src.read().unwrap(), "two");
        // SAFETY: closing the read end we created.
        unsafe { libc::close(fds[0]) };

        let err = Source::Fd(1).read().unwrap_err();
        assert!(err.message.contains("3 or higher"));
        // A high number no parallel test is likely to hold; a just-closed fd could be reused.
        let err = Source::Fd(987).read().unwrap_err();
        assert!(err.message.contains("not open"));
    }

    #[test]
    fn take_leaves_no_copy_and_wipe_clears_the_rest() {
        let _guard = STATE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut st = STATE.lock().unwrap();
            st.store = Some(Zeroizing::new("flag-store".into()));
            st.wallet = Some(Zeroizing::new("flag-wallet".into()));
        }
        assert_eq!(&*take_store_password().unwrap().unwrap(), "flag-store");
        assert!(STATE.lock().unwrap().store.is_none());
        assert_eq!(&*wallet_password().unwrap(), "flag-wallet");
        wipe();
        assert!(STATE.lock().unwrap().wallet.is_none());
        assert!(wallet_password().is_err());
    }

    #[test]
    fn env_latch_honours_the_gate_and_never_leaks_the_value_in_errors() {
        let _guard = STATE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        latch_from(|k| match k {
            STORE_ENV => Some("env-store-secret".into()),
            WALLET_ENV => Some("env-wallet-secret".into()),
            _ => None,
        });
        let err = env_store_password().unwrap_err();
        assert_eq!(err.kind, ErrorKind::SecretMissing);
        assert!(!err.message.contains("env-store-secret"));

        latch_from(|k| match k {
            STORE_ENV => Some("env-store-secret".into()),
            STORE_ENV_GATE => Some("1".into()),
            _ => None,
        });
        assert_eq!(&*env_store_password().unwrap().unwrap(), "env-store-secret");

        latch_from(|k| (k == STORE_ENV).then(|| String::new()));
        assert!(env_store_password().unwrap().is_none());
        latch_from(|_| None);
    }
}
