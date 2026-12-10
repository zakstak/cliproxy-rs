//! Private credential writes and browser launching for device and browser login flows.

use std::path::Path;

/// Writes a credential file atomically with mode 0600 in a 0700 directory.
///
/// Go uses `os.Create` (0666 before umask) and an in-place write; a private temp file and
/// rename is the deliberate, safer choice here (contracts review).
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)?;
    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix).map_err(std::io::Error::other)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("credential");
    let temporary = directory.join(format!(
        ".{name}.{}.tmp",
        suffix.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        std::fs::File::open(directory)?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// The refusal of a login whose credential file belongs to another account
/// ([`other_account_file`]).
pub(crate) const OTHER_ACCOUNT_FILE: &str = "credential file belongs to another account";

/// Whether the credential file at `path` stores another account than the login about to
/// replace it: its `email` (in any case) or one of the `ids` (stored key and signed-in
/// value, ASCII case-insensitive) differs where both sides are set. A missing or
/// unreadable file belongs to no one.
///
/// Deliberate difference from Go, which replaces the file whoever it belonged to: a
/// Claude or Codex file name holds only eight hex digits of the organization or account
/// ID, so two accounts with one email can share a name. A login is then refused instead
/// of merging into and replacing the other account's file.
pub(crate) fn other_account_file(path: &Path, email: &str, ids: &[(&str, &str)]) -> bool {
    use crate::text::GoStr;
    let Some(stored) = std::fs::read(path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&raw).ok())
    else {
        return false;
    };
    let field = |key: &str| {
        stored
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map_or("", str::trim)
    };
    let both = |stored: &str, signed_in: &str| !stored.is_empty() && !signed_in.is_empty();
    let email = email.trim();
    (both(field("email"), email) && !field("email").go_eq_fold(email))
        || ids.iter().any(|&(key, signed_in)| {
            let signed_in = signed_in.trim();
            both(field(key), signed_in) && !field(key).eq_ignore_ascii_case(signed_in)
        })
}

/// Opens `url` in the desktop browser with `xdg-open`; returns whether it started.
pub(crate) fn open_browser(url: &str) -> bool {
    std::process::Command::new("xdg-open")
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}
