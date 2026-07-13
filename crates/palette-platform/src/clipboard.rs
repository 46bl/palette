//! Clipboard writes and multi-backend clipboard history.
//!
//! # Writes
//!
//! On Wayland the normal `wl_data_device` path needs a recent input serial,
//! which a just-hidden overlay does not have. arboard's
//! `wayland-data-control` backend speaks the wlr/ext data-control protocols
//! instead (both supported by KWin on Plasma 6.7), which have no such
//! requirement. The offer is served by a thread that lives as long as this
//! process — fine for a resident daemon — and on KDE, klipper re-owns the
//! offer immediately, so contents even survive a daemon restart. On
//! compositors without a clipboard manager, copied content dies with the
//! daemon; that is a Wayland design constraint, not a bug here.
//!
//! # History backends
//!
//! Two clipboard-history managers are supported, detected once per process
//! (see [`history_backend`]):
//!
//! - **klipper** (KDE): history is read over the session bus
//!   (`org.kde.klipper`). Selected when that name has a bus owner.
//! - **cliphist** (Hyprland/niri/sway setups): history is read by spawning
//!   `cliphist list` / `cliphist decode` (argv only, never a shell).
//!   Selected when the `cliphist` binary is in `$PATH` — its database
//!   (`~/.cache/cliphist/db`) need not exist yet; a fresh install has none
//!   until the user's `wl-paste --watch cliphist store` loop records the
//!   first copy, so a missing/empty db is simply an empty history.
//!
//! A config override ([`set_history_backend_override`], wired from
//! `[backends] clipboard_history`) can force either backend, disable
//! history entirely (`"none"`), or leave it on auto-detection.
//!
//! # The truncation problem, or: why history entries are opaque tokens
//!
//! `cliphist list` emits `id\tpreview` lines where the preview is a ~100
//! char *truncation* of the original entry — setting that preview as the
//! clipboard content would corrupt the user's data. klipper's history menu
//! strings are similarly lossy. So [`history`] returns [`HistoryEntry`]
//! values pairing a display `preview` with a backend-opaque `token`, and
//! [`set_history_item`] re-fetches the FULL original text by token before
//! touching the clipboard:
//!
//! - klipper token: the history index in decimal; the full text comes from
//!   `getClipboardHistoryItem(index)` and is re-copied via klipper's own
//!   `setClipboardContents` (keeps klipper's history consistent).
//! - cliphist token: the original `id\tpreview` line, exactly what
//!   `cliphist decode` expects on stdin; the decoded full text is copied
//!   via the arboard data-control path ([`set_text`]). The user's
//!   `wl-paste --watch cliphist store` loop then re-records it as the
//!   most-recent entry — promotion falls out of the watch loop for free.
//!
//! Tokens are validated at this choke point before any spawn/DBus call:
//! klipper tokens must be pure ASCII digits; cliphist tokens must start
//! with ASCII digits + `'\t'` and contain no NUL or newline. Error values
//! and log lines never carry clipboard contents (cliphist tokens embed the
//! preview text, so tokens themselves are never logged either).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use arboard::Clipboard;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::OnceCell;

/// klipper's session-bus coordinates. Reading history and re-copying both go
/// through this KDE service so klipper's own popup stays consistent with what
/// the palette shows.
const KLIPPER_SERVICE: &str = "org.kde.klipper";
const KLIPPER_PATH: &str = "/klipper";
const KLIPPER_IFACE: &str = "org.kde.klipper.klipper";

/// The cliphist binary, resolved via `$PATH` at spawn time.
const CLIPHIST_BIN: &str = "cliphist";

/// Previews are capped at this many chars (display is further truncated by
/// the provider). The full text is never needed here: execute re-fetches it
/// by token, so a huge entry never rides along in every query response.
const PREVIEW_CAP: usize = 200;

/// Hard cap on captured `cliphist list` stdout. A ~100-char preview per
/// entry means 1 MiB is thousands of entries — far beyond any query limit.
const CLIPHIST_LIST_MAX_BYTES: usize = 1024 * 1024;

/// Hard cap on `cliphist decode` output. Rather than silently truncating a
/// pathological entry (which would corrupt it on re-copy), oversize entries
/// error out.
const CLIPHIST_DECODE_MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ClipboardError {
    #[error("clipboard unavailable: {0}")]
    Unavailable(String),
    #[error("clipboard write failed: {0}")]
    Write(String),
    /// A history token failed backend validation. Deliberately carries no
    /// payload: cliphist tokens embed preview text, which must never appear
    /// in error messages or logs.
    #[error("invalid clipboard history token")]
    InvalidToken,
}

pub fn set_text(text: &str) -> Result<(), ClipboardError> {
    let mut clipboard = Clipboard::new().map_err(|e| ClipboardError::Unavailable(e.to_string()))?;
    clipboard
        .set_text(text.to_string())
        .map_err(|e| ClipboardError::Write(e.to_string()))
}

// ---------------------------------------------------------------------------
// Backend selection
// ---------------------------------------------------------------------------

/// Which clipboard-history manager serves [`history`] and
/// [`set_history_item`]. Detected once per process; `None` (from
/// [`history_backend`]) means history is disabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryBackend {
    Klipper,
    Cliphist,
}

impl HistoryBackend {
    pub fn name(self) -> &'static str {
        match self {
            HistoryBackend::Klipper => "klipper",
            HistoryBackend::Cliphist => "cliphist",
        }
    }
}

/// Config-file history-backend override, installed once at startup before
/// any provider can query history (mirrors the terminal override).
static HISTORY_OVERRIDE: OnceLock<Option<String>> = OnceLock::new();

/// Install the `[backends] clipboard_history` config value. Call once at
/// startup, before the first history query; later calls are ignored.
/// Accepted values (case-insensitive): `"auto"`/empty/absent → detect,
/// `"klipper"`/`"cliphist"` → force, `"none"` → disable, anything else →
/// warn and detect.
pub fn set_history_backend_override(value: Option<String>) {
    let _ = HISTORY_OVERRIDE.set(value);
}

fn history_override() -> Option<String> {
    HISTORY_OVERRIDE.get().cloned().flatten()
}

/// Parsed override value. Pure so the mapping is unit-testable; logging of
/// the `Unknown` case happens at the detection site (once).
#[derive(Clone, Debug, PartialEq, Eq)]
enum OverrideChoice {
    Auto,
    Force(HistoryBackend),
    Disabled,
    Unknown(String),
}

fn parse_override(value: Option<&str>) -> OverrideChoice {
    let lowered = value.map(str::to_ascii_lowercase);
    match lowered.as_deref() {
        None | Some("") | Some("auto") => OverrideChoice::Auto,
        Some("klipper") => OverrideChoice::Force(HistoryBackend::Klipper),
        Some("cliphist") => OverrideChoice::Force(HistoryBackend::Cliphist),
        Some("none") => OverrideChoice::Disabled,
        Some(other) => OverrideChoice::Unknown(other.to_string()),
    }
}

/// The selected history backend, detected exactly once per process (so each
/// outcome is logged exactly once). `None` = history disabled: no backend
/// found, or forced off by config.
pub async fn history_backend() -> Option<HistoryBackend> {
    static BACKEND: OnceCell<Option<HistoryBackend>> = OnceCell::const_new();
    *BACKEND.get_or_init(detect_backend).await
}

async fn detect_backend() -> Option<HistoryBackend> {
    match parse_override(history_override().as_deref()) {
        OverrideChoice::Auto => {}
        OverrideChoice::Force(backend) => {
            tracing::info!(
                backend = backend.name(),
                "clipboard history backend forced by config"
            );
            return Some(backend);
        }
        OverrideChoice::Disabled => {
            tracing::info!("clipboard history disabled by config");
            return None;
        }
        OverrideChoice::Unknown(value) => {
            tracing::warn!(
                value,
                "unknown [backends] clipboard_history value; using auto"
            );
        }
    }
    if klipper_has_owner().await {
        tracing::info!(
            "clipboard history: org.kde.klipper has a session-bus owner; using the klipper backend"
        );
        return Some(HistoryBackend::Klipper);
    }
    if find_in_path(CLIPHIST_BIN).is_some() {
        tracing::info!(
            "clipboard history: cliphist found in PATH (klipper not on the bus); \
             using the cliphist backend"
        );
        return Some(HistoryBackend::Cliphist);
    }
    tracing::info!(
        "clipboard history: neither klipper (session bus) nor cliphist (PATH) found; \
         history disabled"
    );
    None
}

/// Does `org.kde.klipper` currently have an owner on the session bus?
/// Mirrors the KWin backend detection: every failure path logs why and
/// counts as "no".
async fn klipper_has_owner() -> bool {
    let conn = match zbus::Connection::session().await {
        Ok(conn) => conn,
        Err(err) => {
            tracing::info!(%err, "no session bus; klipper history unavailable");
            return false;
        }
    };
    let dbus = match zbus::fdo::DBusProxy::new(&conn).await {
        Ok(proxy) => proxy,
        Err(err) => {
            tracing::info!(%err, "cannot reach the bus daemon; klipper history unavailable");
            return false;
        }
    };
    let name = zbus::names::BusName::try_from(KLIPPER_SERVICE).expect("static bus name is valid");
    match dbus.name_has_owner(name).await {
        Ok(true) => true,
        Ok(false) => {
            tracing::info!("org.kde.klipper has no owner on the session bus");
            false
        }
        Err(err) => {
            tracing::info!(%err, "NameHasOwner(org.kde.klipper) failed");
            false
        }
    }
}

/// Minimal `which`: first `$PATH` entry containing an executable `program`.
fn find_in_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// History API
// ---------------------------------------------------------------------------

/// One clipboard-history entry: a display `preview` (capped at
/// [`PREVIEW_CAP`] chars, possibly truncated by the backend itself before
/// that) plus a backend-opaque `token` that [`set_history_item`] /
/// [`fetch_history_item`] resolve back to the FULL original text.
///
/// The token may embed preview text (cliphist), so callers must never log
/// it, persist it, or put it in item ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub token: String,
    pub preview: String,
}

/// Fetch clipboard history from the detected backend, most-recent first,
/// capped at `limit` entries. Errors with [`ClipboardError::Unavailable`]
/// when history is disabled or the backend stopped answering, so the caller
/// can degrade gracefully rather than crash. An empty vec is a real,
/// reachable backend with nothing recorded yet (e.g. cliphist before its
/// first `store`).
pub async fn history(limit: usize) -> Result<Vec<HistoryEntry>, ClipboardError> {
    match history_backend().await {
        None => Err(ClipboardError::Unavailable(
            "clipboard history is disabled".into(),
        )),
        Some(HistoryBackend::Klipper) => klipper_history(limit).await,
        Some(HistoryBackend::Cliphist) => cliphist_history(limit).await,
    }
}

/// Resolve a token to the FULL original entry text (never the preview).
pub async fn fetch_history_item(token: &str) -> Result<String, ClipboardError> {
    match history_backend().await {
        None => Err(ClipboardError::Unavailable(
            "clipboard history is disabled".into(),
        )),
        Some(HistoryBackend::Klipper) => {
            let index = parse_klipper_token(token)?;
            klipper_fetch(index).await
        }
        Some(HistoryBackend::Cliphist) => {
            validate_cliphist_token(token)?;
            cliphist_decode(token).await
        }
    }
}

/// Re-copy the entry behind `token` to the clipboard, resolving the full
/// text first so a truncated preview is never what lands on the clipboard.
///
/// klipper: full text via `getClipboardHistoryItem`, then klipper's own
/// `setClipboardContents` (keeps its history consistent — the entry moves
/// to the top rather than duplicating), with an arboard fallback if klipper
/// stopped answering between the two calls.
///
/// cliphist: full text via `cliphist decode`, then the arboard
/// data-control path; the user's `wl-paste --watch cliphist store` loop
/// observes that copy and re-records the entry as most-recent.
pub async fn set_history_item(token: &str) -> Result<(), ClipboardError> {
    match history_backend().await {
        None => Err(ClipboardError::Unavailable(
            "clipboard history is disabled".into(),
        )),
        Some(HistoryBackend::Klipper) => {
            let index = parse_klipper_token(token)?;
            let text = klipper_fetch(index).await?;
            klipper_set(&text).await
        }
        Some(HistoryBackend::Cliphist) => {
            validate_cliphist_token(token)?;
            let text = cliphist_decode(token).await?;
            set_text(&text)
        }
    }
}

// ---------------------------------------------------------------------------
// Token validation (the choke point — everything IO passes through these)
// ---------------------------------------------------------------------------

/// klipper tokens are history indices: pure ASCII digits, nothing else.
fn parse_klipper_token(token: &str) -> Result<i32, ClipboardError> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ClipboardError::InvalidToken);
    }
    token
        .parse::<i32>()
        .map_err(|_| ClipboardError::InvalidToken)
}

/// cliphist tokens are `id\tpreview` lines: ASCII digits, then a tab, and
/// no NUL or newline anywhere (a newline would smuggle a second record into
/// `cliphist decode`'s stdin).
fn validate_cliphist_token(token: &str) -> Result<(), ClipboardError> {
    let Some((id, _preview)) = token.split_once('\t') else {
        return Err(ClipboardError::InvalidToken);
    };
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ClipboardError::InvalidToken);
    }
    if token.bytes().any(|b| b == 0 || b == b'\n') {
        return Err(ClipboardError::InvalidToken);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared pure helpers
// ---------------------------------------------------------------------------

/// Cap a preview at [`PREVIEW_CAP`] chars (char boundaries — multi-byte
/// text is never sliced mid-character), appending an ellipsis when cut.
fn cap_preview(s: &str) -> String {
    let mut chars = s.chars();
    let mut capped: String = chars.by_ref().take(PREVIEW_CAP).collect();
    if chars.next().is_some() {
        capped.push('…');
    }
    capped
}

// ---------------------------------------------------------------------------
// klipper backend
// ---------------------------------------------------------------------------

/// Pure mapping from klipper's history-menu strings to entries: token = the
/// history index in decimal, preview = the (already display-oriented, maybe
/// klipper-truncated) menu string capped at [`PREVIEW_CAP`]. The full text
/// is re-fetched by index on execute, so lossy previews are fine here.
fn klipper_entries(menu: &[String], limit: usize) -> Vec<HistoryEntry> {
    menu.iter()
        .take(limit)
        .enumerate()
        .map(|(index, text)| HistoryEntry {
            token: index.to_string(),
            preview: cap_preview(text),
        })
        .collect()
}

async fn klipper_history(limit: usize) -> Result<Vec<HistoryEntry>, ClipboardError> {
    let connection = zbus::Connection::session()
        .await
        .map_err(|e| ClipboardError::Unavailable(e.to_string()))?;
    let menu: Vec<String> = connection
        .call_method(
            Some(KLIPPER_SERVICE),
            KLIPPER_PATH,
            Some(KLIPPER_IFACE),
            "getClipboardHistoryMenu",
            &(),
        )
        .await
        .map_err(|e| ClipboardError::Unavailable(format!("klipper unavailable: {e}")))?
        .body()
        .deserialize::<Vec<String>>()
        .map_err(|e| ClipboardError::Unavailable(e.to_string()))?;
    Ok(klipper_entries(&menu, limit))
}

/// Full text of one klipper history slot via `getClipboardHistoryItem`.
async fn klipper_fetch(index: i32) -> Result<String, ClipboardError> {
    let connection = zbus::Connection::session()
        .await
        .map_err(|e| ClipboardError::Unavailable(e.to_string()))?;
    connection
        .call_method(
            Some(KLIPPER_SERVICE),
            KLIPPER_PATH,
            Some(KLIPPER_IFACE),
            "getClipboardHistoryItem",
            &(index,),
        )
        .await
        .map_err(|e| ClipboardError::Unavailable(e.to_string()))?
        .body()
        .deserialize::<String>()
        .map_err(|e| ClipboardError::Unavailable(e.to_string()))
}

/// Re-copy `text` via klipper's `setClipboardContents`; falls back to the
/// arboard data-control path if klipper does not answer.
async fn klipper_set(text: &str) -> Result<(), ClipboardError> {
    let via_klipper = async {
        let connection = zbus::Connection::session()
            .await
            .map_err(|e| ClipboardError::Unavailable(e.to_string()))?;
        connection
            .call_method(
                Some(KLIPPER_SERVICE),
                KLIPPER_PATH,
                Some(KLIPPER_IFACE),
                "setClipboardContents",
                &(text,),
            )
            .await
            .map_err(|e| ClipboardError::Write(e.to_string()))?;
        Ok::<(), ClipboardError>(())
    };

    match via_klipper.await {
        Ok(()) => Ok(()),
        // klipper absent or refused: still honour the copy via arboard.
        Err(_) => set_text(text),
    }
}

// ---------------------------------------------------------------------------
// cliphist backend
// ---------------------------------------------------------------------------

/// argv for listing history. Pure so the exact shape is unit-tested; the
/// spawn sites never build command strings any other way (argv only, no
/// shell anywhere).
fn cliphist_list_argv() -> [&'static str; 2] {
    [CLIPHIST_BIN, "list"]
}

/// argv for decoding one entry (the token line goes to stdin). Pure and
/// tested like [`cliphist_list_argv`].
fn cliphist_decode_argv() -> [&'static str; 2] {
    [CLIPHIST_BIN, "decode"]
}

/// Does this preview look like cliphist's placeholder for a binary entry
/// (`[[ binary data 1.2 KiB png ]]`)? Matched defensively by prefix +
/// suffix so size/type variations never leak binary rows into the UI.
fn is_binary_placeholder(preview: &str) -> bool {
    let trimmed = preview.trim();
    trimmed.starts_with("[[ binary data") && trimmed.ends_with("]]")
}

/// Parse `cliphist list` output (`id\tpreview` per line) into entries,
/// capped at `limit`. Operates on raw bytes because binary blobs piped
/// straight into `cliphist store` (without MIME info from `wl-paste`) show
/// up as raw non-UTF-8 garbage in the listing — only entries recorded via
/// `wl-paste` get the `[[ binary data … ]]` placeholder.
///
/// A line survives only if ALL of:
/// - it splits on a first tab into `id` (non-empty, pure ASCII digits) and
///   a preview (which may itself contain further tabs — real text entries
///   can contain tabs, and cliphist previews keep them);
/// - the whole line is valid UTF-8 (raw binary garbage is not);
/// - the preview contains no ASCII control characters other than tab
///   (catches binary garbage that happens to be UTF-8-valid);
/// - the preview is not the `[[ binary data … ]]` placeholder.
///
/// Tolerates CRLF line endings (`\r` is stripped before the checks, so it
/// never ends up inside a token). The token is the surviving line exactly
/// as `cliphist decode` expects it; the preview is additionally capped at
/// [`PREVIEW_CAP`] chars for display.
fn parse_cliphist_list(raw: &[u8], limit: usize) -> Vec<HistoryEntry> {
    let mut entries = Vec::new();
    for line in raw.split(|&b| b == b'\n') {
        if entries.len() >= limit {
            break;
        }
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let Some(tab) = line.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let id = &line[..tab];
        if id.is_empty() || !id.iter().all(u8::is_ascii_digit) {
            continue;
        }
        let Ok(line_str) = std::str::from_utf8(line) else {
            continue; // raw binary garbage stored without MIME info
        };
        // '\t' is ASCII, so `tab` is a char boundary in `line_str`.
        let preview = &line_str[tab + 1..];
        if preview.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            continue; // control chars ⇒ not displayable text
        }
        if is_binary_placeholder(preview) {
            continue;
        }
        entries.push(HistoryEntry {
            token: line_str.to_string(),
            preview: cap_preview(preview),
        });
    }
    entries
}

async fn cliphist_history(limit: usize) -> Result<Vec<HistoryEntry>, ClipboardError> {
    let raw = cliphist_list_output().await?;
    Ok(parse_cliphist_list(&raw, limit))
}

/// Run `cliphist list` and capture stdout, hard-capped at
/// [`CLIPHIST_LIST_MAX_BYTES`]. On overflow the capture is cut back to the
/// last complete line (a warning is logged) and the child is killed so it
/// cannot block forever on a full pipe. A nonzero exit is treated as an
/// empty history — a fresh cliphist install has no db until the first
/// `store`, and `list` fails on it.
async fn cliphist_list_output() -> Result<Vec<u8>, ClipboardError> {
    let [bin, arg] = cliphist_list_argv();
    let mut child = tokio::process::Command::new(bin)
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| ClipboardError::Unavailable(format!("failed to spawn cliphist: {e}")))?;
    let mut stdout = child.stdout.take().expect("stdout was piped");

    let mut buf = Vec::new();
    let read = (&mut stdout)
        .take(CLIPHIST_LIST_MAX_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .await;
    if let Err(e) = read {
        let _ = child.kill().await; // kill() also reaps the child
        return Err(ClipboardError::Unavailable(format!(
            "reading cliphist list failed: {e}"
        )));
    }

    if buf.len() > CLIPHIST_LIST_MAX_BYTES {
        tracing::warn!(
            cap_bytes = CLIPHIST_LIST_MAX_BYTES,
            "cliphist list output exceeded the cap; truncating at the last complete line"
        );
        buf.truncate(CLIPHIST_LIST_MAX_BYTES);
        match buf.iter().rposition(|&b| b == b'\n') {
            Some(pos) => buf.truncate(pos + 1),
            None => buf.clear(),
        }
        // The child may be blocked writing the rest; kill it rather than
        // waiting on output nobody will read.
        let _ = child.kill().await;
        return Ok(buf);
    }

    match child.wait().await {
        Ok(status) if status.success() => Ok(buf),
        Ok(status) => {
            tracing::debug!(
                %status,
                "cliphist list exited nonzero (no db yet?); treating history as empty"
            );
            Ok(Vec::new())
        }
        Err(e) => Err(ClipboardError::Unavailable(format!(
            "waiting for cliphist list failed: {e}"
        ))),
    }
}

/// Resolve one cliphist token to its FULL original text by piping the token
/// line into `cliphist decode`. The token is written before stdout is read;
/// it is tiny (≤ a preview line), so the write cannot deadlock against a
/// full stdout pipe — decode reads all of stdin before answering.
async fn cliphist_decode(token: &str) -> Result<String, ClipboardError> {
    let [bin, arg] = cliphist_decode_argv();
    let mut child = tokio::process::Command::new(bin)
        .arg(arg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| ClipboardError::Unavailable(format!("failed to spawn cliphist: {e}")))?;

    {
        let mut stdin = child.stdin.take().expect("stdin was piped");
        if let Err(e) = stdin.write_all(token.as_bytes()).await {
            let _ = child.kill().await;
            return Err(ClipboardError::Unavailable(format!(
                "writing to cliphist decode failed: {e}"
            )));
        }
        // stdin drops here → EOF, decode can answer.
    }

    let mut stdout = child.stdout.take().expect("stdout was piped");
    let mut buf = Vec::new();
    if let Err(e) = (&mut stdout)
        .take(CLIPHIST_DECODE_MAX_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .await
    {
        let _ = child.kill().await;
        return Err(ClipboardError::Unavailable(format!(
            "reading cliphist decode failed: {e}"
        )));
    }
    if buf.len() > CLIPHIST_DECODE_MAX_BYTES {
        // Truncating would corrupt the entry on re-copy; refuse instead.
        let _ = child.kill().await;
        return Err(ClipboardError::Unavailable(
            "clipboard entry exceeds the decode size cap".into(),
        ));
    }

    match child.wait().await {
        Ok(status) if status.success() => {}
        Ok(status) => {
            return Err(ClipboardError::Unavailable(format!(
                "cliphist decode exited with {status}"
            )));
        }
        Err(e) => {
            return Err(ClipboardError::Unavailable(format!(
                "waiting for cliphist decode failed: {e}"
            )));
        }
    }

    // Binary entries are filtered out of listings, so decode output should
    // be text; refuse rather than lossy-mangle if it is not.
    String::from_utf8(buf)
        .map_err(|_| ClipboardError::Unavailable("clipboard entry is not valid UTF-8 text".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- override parsing ---------------------------------------------------

    #[test]
    fn override_auto_forms_all_detect() {
        assert_eq!(parse_override(None), OverrideChoice::Auto);
        assert_eq!(parse_override(Some("")), OverrideChoice::Auto);
        assert_eq!(parse_override(Some("auto")), OverrideChoice::Auto);
        assert_eq!(parse_override(Some("AUTO")), OverrideChoice::Auto);
    }

    #[test]
    fn override_forces_backends_case_insensitively() {
        assert_eq!(
            parse_override(Some("klipper")),
            OverrideChoice::Force(HistoryBackend::Klipper)
        );
        assert_eq!(
            parse_override(Some("Klipper")),
            OverrideChoice::Force(HistoryBackend::Klipper)
        );
        assert_eq!(
            parse_override(Some("cliphist")),
            OverrideChoice::Force(HistoryBackend::Cliphist)
        );
        assert_eq!(
            parse_override(Some("CLIPHIST")),
            OverrideChoice::Force(HistoryBackend::Cliphist)
        );
    }

    #[test]
    fn override_none_disables_and_unknown_is_reported() {
        assert_eq!(parse_override(Some("none")), OverrideChoice::Disabled);
        assert_eq!(
            parse_override(Some("wl-clipboard")),
            OverrideChoice::Unknown("wl-clipboard".into())
        );
    }

    // -- cliphist list parsing ----------------------------------------------

    #[test]
    fn cliphist_list_parses_id_tab_preview_lines() {
        let raw = b"12\thello world\n7\tsecond entry\n";
        let entries = parse_cliphist_list(raw, 50);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].token, "12\thello world");
        assert_eq!(entries[0].preview, "hello world");
        assert_eq!(entries[1].token, "7\tsecond entry");
        assert_eq!(entries[1].preview, "second entry");
    }

    #[test]
    fn cliphist_preview_keeps_tabs_after_the_first() {
        // Only the FIRST tab separates id from preview; entries whose text
        // contains tabs keep them in both preview and token.
        let raw = b"3\tcol1\tcol2\tcol3\n";
        let entries = parse_cliphist_list(raw, 50);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].token, "3\tcol1\tcol2\tcol3");
        assert_eq!(entries[0].preview, "col1\tcol2\tcol3");
    }

    #[test]
    fn cliphist_binary_placeholder_entries_are_filtered() {
        let raw =
            b"1\t[[ binary data 1.2 KiB png ]]\n2\tkept text\n3\t  [[ binary data 4 MiB jpg ]]  \n";
        let entries = parse_cliphist_list(raw, 50);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].preview, "kept text");
    }

    #[test]
    fn cliphist_raw_non_utf8_garbage_lines_are_filtered() {
        // Binary piped straight into `cliphist store` (no MIME info) lists
        // as raw bytes, not as the placeholder. Invalid UTF-8 ⇒ skipped.
        let mut raw: Vec<u8> = Vec::new();
        raw.extend_from_slice(b"5\t");
        raw.extend_from_slice(&[0xff, 0xfe, 0x01, 0x9c, 0x00, 0xde]);
        raw.extend_from_slice(b"\n6\tlegit entry\n");
        let entries = parse_cliphist_list(&raw, 50);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].token, "6\tlegit entry");
    }

    #[test]
    fn cliphist_utf8_valid_control_char_garbage_is_filtered() {
        // Garbage that happens to be UTF-8-valid but contains control
        // bytes (ESC, BEL, backspace…) is still not displayable text.
        let raw = b"9\t\x1b[31mred\x07\x08\n10\tclean\n";
        let entries = parse_cliphist_list(raw, 50);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].preview, "clean");
    }

    #[test]
    fn cliphist_non_numeric_or_malformed_id_lines_are_skipped() {
        let raw = b"abc\tno digits\n12x\ttrailing junk\n\tno id\nnotabline\n-3\tnegative\n 4\tspaced id\n8\tok\n";
        let entries = parse_cliphist_list(raw, 50);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].token, "8\tok");
    }

    #[test]
    fn cliphist_empty_output_yields_no_entries() {
        assert!(parse_cliphist_list(b"", 50).is_empty());
        assert!(parse_cliphist_list(b"\n\n", 50).is_empty());
    }

    #[test]
    fn cliphist_tolerates_crlf_line_endings() {
        let raw = b"1\tfirst\r\n2\tsecond\r\n";
        let entries = parse_cliphist_list(raw, 50);
        assert_eq!(entries.len(), 2);
        // The \r never reaches the token or the preview.
        assert_eq!(entries[0].token, "1\tfirst");
        assert_eq!(entries[0].preview, "first");
    }

    #[test]
    fn cliphist_list_respects_limit() {
        let raw = b"1\ta\n2\tb\n3\tc\n";
        let entries = parse_cliphist_list(raw, 2);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].token, "2\tb");
    }

    #[test]
    fn cliphist_preview_is_capped_but_token_keeps_the_full_line() {
        let long = "x".repeat(PREVIEW_CAP + 50);
        let raw = format!("42\t{long}\n");
        let entries = parse_cliphist_list(raw.as_bytes(), 50);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].preview.chars().count(), PREVIEW_CAP + 1);
        assert!(entries[0].preview.ends_with('…'));
        // The token is what decode gets; it must stay byte-exact.
        assert_eq!(entries[0].token, format!("42\t{long}"));
    }

    // -- binary placeholder shape --------------------------------------------

    #[test]
    fn binary_placeholder_matches_defensively() {
        assert!(is_binary_placeholder("[[ binary data 1.2 KiB png ]]"));
        assert!(is_binary_placeholder("[[ binary data 512 B bin ]]"));
        assert!(is_binary_placeholder("  [[ binary data 4 MiB jpg ]] "));
        assert!(!is_binary_placeholder("[[ binary data missing suffix"));
        assert!(!is_binary_placeholder("plain text ]]"));
        assert!(!is_binary_placeholder("binary data 1.2 KiB png"));
    }

    // -- preview capping ------------------------------------------------------

    #[test]
    fn cap_preview_leaves_short_strings_alone() {
        let exact = "y".repeat(PREVIEW_CAP);
        assert_eq!(cap_preview(&exact), exact);
        assert_eq!(cap_preview("short"), "short");
        assert_eq!(cap_preview(""), "");
    }

    #[test]
    fn cap_preview_cuts_on_char_boundaries() {
        let long = "é".repeat(PREVIEW_CAP + 10);
        let capped = cap_preview(&long);
        assert_eq!(capped.chars().count(), PREVIEW_CAP + 1);
        assert!(capped.ends_with('…'));
        assert!(capped.starts_with(&"é".repeat(PREVIEW_CAP)));

        let emoji = "🦀".repeat(PREVIEW_CAP + 5);
        assert_eq!(cap_preview(&emoji).chars().count(), PREVIEW_CAP + 1);
    }

    // -- klipper entry building ------------------------------------------------

    #[test]
    fn klipper_entries_use_index_tokens_and_capped_previews() {
        let menu = vec![
            "most recent".to_string(),
            "z".repeat(PREVIEW_CAP + 30),
            "third".to_string(),
        ];
        let entries = klipper_entries(&menu, 50);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].token, "0");
        assert_eq!(entries[0].preview, "most recent");
        assert_eq!(entries[1].token, "1");
        assert_eq!(entries[1].preview.chars().count(), PREVIEW_CAP + 1);
        assert_eq!(entries[2].token, "2");

        let capped = klipper_entries(&menu, 2);
        assert_eq!(capped.len(), 2);
    }

    // -- token validation --------------------------------------------------------

    #[test]
    fn klipper_tokens_must_be_pure_ascii_digits() {
        assert_eq!(parse_klipper_token("0").unwrap(), 0);
        assert_eq!(parse_klipper_token("42").unwrap(), 42);
        for hostile in [
            "", "abc", "1\ntwo", "1;x", "-1", " 1", "1 ", "1.0", "0x1",
            "１２", // fullwidth digits
            "1\t2",
        ] {
            assert!(
                matches!(
                    parse_klipper_token(hostile),
                    Err(ClipboardError::InvalidToken)
                ),
                "{hostile:?} must be rejected"
            );
        }
        // Digits that overflow i32 are invalid, not a panic.
        assert!(matches!(
            parse_klipper_token("99999999999999999999"),
            Err(ClipboardError::InvalidToken)
        ));
    }

    #[test]
    fn cliphist_tokens_must_be_digits_tab_then_sane_text() {
        assert!(validate_cliphist_token("1\tpreview text").is_ok());
        assert!(validate_cliphist_token("123\twith\tmore\ttabs").is_ok());
        assert!(validate_cliphist_token("7\t").is_ok()); // empty preview is fine
        for hostile in [
            "",
            "1",            // no tab at all
            "abc",          // no digits, no tab
            "1;x",          // shell metachars, no tab
            "abc\tpreview", // non-numeric id
            "\tpreview",    // empty id
            "1\ntwo",       // newline instead of tab
            "1\ta\nb",      // embedded newline would smuggle a second record
            "1\ta\0b",      // embedded NUL
            " 1\tpreview",  // padded id
        ] {
            assert!(
                matches!(
                    validate_cliphist_token(hostile),
                    Err(ClipboardError::InvalidToken)
                ),
                "{hostile:?} must be rejected"
            );
        }
    }

    // -- argv shapes ---------------------------------------------------------------

    #[test]
    fn cliphist_argvs_are_fixed_and_shell_free() {
        assert_eq!(cliphist_list_argv(), ["cliphist", "list"]);
        assert_eq!(cliphist_decode_argv(), ["cliphist", "decode"]);
    }

    // -- live (opt-in) ---------------------------------------------------------------

    /// End-to-end against a real cliphist install. Read-only: lists and
    /// decodes, never writes the clipboard or the cliphist db. The dev
    /// fixture db contains a "palette-live-test-entry" text entry and one
    /// raw-binary-garbage entry; the latter must be filtered from the
    /// parsed listing while the former survives and round-trips through
    /// decode.
    #[tokio::test]
    #[ignore = "spawns the real cliphist against the user's db; run with --ignored"]
    async fn live_cliphist_list_filters_garbage_and_decode_round_trips() {
        let raw = cliphist_list_output().await.expect("cliphist list runs");
        let entries = parse_cliphist_list(&raw, 50);
        // Every surviving entry is displayable text (the garbage fixture
        // entry must have been dropped by the parse filters).
        for entry in &entries {
            assert!(
                !entry
                    .preview
                    .bytes()
                    .any(|b| b.is_ascii_control() && b != b'\t')
            );
        }
        let Some(fixture) = entries
            .iter()
            .find(|e| e.preview.contains("palette-live-test-entry"))
        else {
            // Fixture entry not present on this machine; nothing to assert.
            return;
        };
        let full = cliphist_decode(&fixture.token).await.expect("decode runs");
        assert!(full.contains("palette-live-test-entry"));
    }
}
