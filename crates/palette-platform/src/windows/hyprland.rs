//! Hyprland backend: one-shot requests over the compositor's IPC socket.
//!
//! Hyprland serves `hyprctl`-style requests on a UNIX socket at
//! `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock`
//! (pre-0.40 versions used `/tmp/hypr/<sig>/...` — kept as a fallback).
//! The protocol is one request per connection: write the request bytes,
//! read the reply to EOF. Queries are `j/clients`, `j/monitors`,
//! `j/workspaces` (JSON); actions are `dispatch <dispatcher> <args>`,
//! answered with the literal string `ok` on success and an error text
//! otherwise.
//!
//! All wire facts below were verified against the Hyprland source at the
//! locally installed version (v0.55.4):
//!
//! - `setprop` is a *dispatcher* (`dispatch setprop <regex> opacity
//!   <float>`); the old `alpha <v> lock` request form is gone and the
//!   property is named `opacity`.
//! - `fullscreen [0|1]` acts on the **focused** window (`1` = maximize,
//!   anything else = real fullscreen), hence the focus-first sequences.
//! - `pin`, `setfloating`, `togglefloating` accept a window regex
//!   (`address:0x…`) and act on that window directly.
//! - `movewindowpixel`/`resizewindowpixel` take `exact <a> <b>,<regex>`.
//! - `centerwindow` takes no window argument and refuses non-floating
//!   windows ("No floating window found") — same floating-only semantics
//!   as the pixel move/resize dispatchers.
//! - clients JSON: `fullscreen` is an integer mode on current versions
//!   (0 none, 1 maximized, 2 fullscreen) but was a bool historically —
//!   both shapes decode; `monitor` is an integer id resolved to a name
//!   via `j/monitors`; `focusHistoryID` is 0 for the most recently
//!   focused window (−1 = never focused).
//!
//! Divergences from the KWin backend, chosen honest-over-wrong:
//!
//! - no minimize, keep-above, tile or swap (see [`dispatch_for`] and
//!   [`HyprlandBackend::caps`]);
//! - [`WindowAction::Float`] maps to `setfloating` — it makes the window
//!   a floating frame but does not also drop fullscreen the way KWin's
//!   Float does;
//! - [`WindowAction::SetFrame`] is two dispatches (move + resize), not
//!   one atomic call.
//!
//! Window ids are Hyprland addresses (`0x` + 1–16 lowercase hex digits).
//! [`parse_window_address`] is the injection choke point mirroring
//! `kwin::parse_window_uuid`: nothing that fails it can reach a dispatch
//! string.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use super::{
    DesktopSnapshot, OutputInfo, Rect, WindowAction, WindowBackend, WindowCaps, WindowError,
    WindowInfo,
};

/// How long one socket round trip may take before the request times out.
const REQUEST_TIMEOUT: Duration = Duration::from_millis(800);

/// Upper bound on a single IPC reply (16 MiB). A real `j/clients` reply is
/// a few KiB; this only guards against a runaway or hostile peer on the
/// socket, mirroring the sway backend's `MAX_REPLY_LEN`.
const MAX_REPLY_LEN: u64 = 16 * 1024 * 1024;

pub struct HyprlandBackend {
    socket: PathBuf,
}

impl HyprlandBackend {
    /// Resolve the IPC socket from the environment. Fails with
    /// [`WindowError::Unavailable`] when the instance signature is unset
    /// or no socket file exists — the caller treats that as "no Hyprland
    /// here", not as a hard error.
    pub fn new() -> Result<Self, WindowError> {
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
        let runtime = std::env::var("XDG_RUNTIME_DIR").ok();
        let socket = hyprland_socket_candidates(sig.as_deref(), runtime.as_deref())
            .into_iter()
            .find(|path| path.exists())
            .ok_or_else(|| {
                WindowError::Unavailable(
                    "no Hyprland IPC socket (HYPRLAND_INSTANCE_SIGNATURE unset or stale)".into(),
                )
            })?;
        tracing::debug!(socket = %socket.display(), "Hyprland IPC socket found");
        Ok(Self { socket })
    }

    /// One request → reply round trip (one connection per request, read
    /// to EOF — Hyprland closes the connection after answering). The read
    /// is capped at [`MAX_REPLY_LEN`] so a pathological or hostile peer on
    /// the socket cannot balloon memory within the timeout window; the
    /// 800 ms deadline bounds time, not bytes.
    async fn request(&self, body: &str) -> Result<String, WindowError> {
        let io = async {
            let mut stream = UnixStream::connect(&self.socket).await.map_err(|err| {
                WindowError::Unavailable(format!("connect {}: {err}", self.socket.display()))
            })?;
            stream
                .write_all(body.as_bytes())
                .await
                .map_err(|err| WindowError::Backend(format!("write request: {err}")))?;
            let mut reply = String::new();
            // `take` caps the bytes read; a reply at the cap is treated as
            // overflow (a well-behaved Hyprland reply is far smaller).
            let read = stream
                .take(MAX_REPLY_LEN + 1)
                .read_to_string(&mut reply)
                .await
                .map_err(|err| WindowError::Backend(format!("read reply: {err}")))?;
            if read as u64 > MAX_REPLY_LEN {
                return Err(WindowError::Backend(format!(
                    "Hyprland reply exceeded {MAX_REPLY_LEN} bytes"
                )));
            }
            Ok(reply)
        };
        tokio::time::timeout(REQUEST_TIMEOUT, io)
            .await
            .map_err(|_| WindowError::Timeout)?
    }

    /// Run one dispatcher command; `window_id` is only used to classify
    /// a window-vanished reply (empty for window-less dispatches).
    async fn dispatch(&self, window_id: &str, cmd: &str) -> Result<(), WindowError> {
        let reply = self.request(&format!("dispatch {cmd}")).await?;
        classify_dispatch_reply(window_id, cmd, reply.trim())
    }
}

#[async_trait::async_trait]
impl WindowBackend for HyprlandBackend {
    fn id(&self) -> &'static str {
        "hyprland"
    }

    fn caps(&self) -> WindowCaps {
        // Deliberately excluded: MINIMIZE (Hyprland has none), KEEP_ABOVE
        // (no such dispatcher), TILE (the tiling layout owns placement),
        // SWAP (`swapwindow <regex>` exists on 0.55 but swaps against the
        // *focused* window — deferred until it can be verified live).
        WindowCaps::LIST
            | WindowCaps::FOCUS
            | WindowCaps::CLOSE
            | WindowCaps::MAXIMIZE
            | WindowCaps::MOVE
            | WindowCaps::RESIZE
            | WindowCaps::MOVE_TO_OUTPUT
            | WindowCaps::FULLSCREEN
            | WindowCaps::PIN
            | WindowCaps::OPACITY
            | WindowCaps::WORKSPACES
    }

    async fn snapshot(&self) -> Result<DesktopSnapshot, WindowError> {
        let clients = self.request("j/clients").await?;
        let monitors = self.request("j/monitors").await?;
        let workspaces = self.request("j/workspaces").await?;
        parse_snapshot(&clients, &monitors, &workspaces)
    }

    async fn act(&self, window_id: &str, action: WindowAction) -> Result<(), WindowError> {
        for cmd in dispatch_for(window_id, &action)? {
            self.dispatch(window_id, &cmd).await?;
        }
        Ok(())
    }

    async fn switch_workspace(&self, index: u32) -> Result<(), WindowError> {
        if index == 0 {
            return Err(WindowError::Backend("workspace indices are 1-based".into()));
        }
        self.dispatch("", &format!("workspace {index}")).await
    }
}

/// Pure candidate computation for the IPC socket path (unit-tested; the
/// filesystem check happens in [`HyprlandBackend::new`]). Modern path
/// first, then the pre-0.40 `/tmp` location. A missing or path-unsafe
/// signature yields no candidates.
pub(super) fn hyprland_socket_candidates(
    env_sig: Option<&str>,
    runtime_dir: Option<&str>,
) -> Vec<PathBuf> {
    let Some(sig) = env_sig.filter(|sig| valid_instance_signature(sig)) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    if let Some(dir) = runtime_dir.filter(|dir| !dir.is_empty()) {
        candidates.push(
            PathBuf::from(dir)
                .join("hypr")
                .join(sig)
                .join(".socket.sock"),
        );
    }
    candidates.push(PathBuf::from("/tmp/hypr").join(sig).join(".socket.sock"));
    candidates
}

/// The signature is `<commit-hash>_<unix-time>_<random>` — alphanumerics
/// and underscores. Anything else (separators, dots) could traverse out
/// of the runtime dir, so it is refused outright.
fn valid_instance_signature(sig: &str) -> bool {
    !sig.is_empty() && sig.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Parse a window id into a canonical Hyprland address. This is the
/// injection choke point for ids (the analog of KWin's uuid parse):
/// exactly `0x` + 1–16 lowercase hex digits — the shape `j/clients`
/// emits (`"0x{:x}"`) — and nothing else ever reaches a dispatch string.
pub(super) fn parse_window_address(raw: &str) -> Result<String, WindowError> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix("0x").unwrap_or("");
    let valid = !hex.is_empty()
        && hex.len() <= 16
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if valid {
        Ok(trimmed.to_string())
    } else {
        Err(WindowError::Backend(format!("invalid window id {raw:?}")))
    }
}

/// Output connector charset, matching the KWin backend and the provider:
/// `^[A-Za-z0-9-]+$`.
fn validate_output_name(name: &str) -> Result<(), WindowError> {
    let valid = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if valid {
        Ok(())
    } else {
        Err(WindowError::Backend(format!(
            "invalid output name {name:?}"
        )))
    }
}

/// Map one [`WindowAction`] onto the dispatcher command sequence that
/// implements it (without the `dispatch ` request prefix). Pure — the
/// whole action table is unit-testable without a socket. The window id
/// is re-validated here so hostile ids can never be embedded.
///
/// `fullscreen` acts on the focused window only, hence the
/// `focuswindow`-first sequences; `pin`/`setfloating` and the pixel
/// move/resize dispatchers address the window directly.
pub(super) fn dispatch_for(
    window_id: &str,
    action: &WindowAction,
) -> Result<Vec<String>, WindowError> {
    let address = parse_window_address(window_id)?;
    let target = format!("address:{address}");
    let focus = format!("focuswindow {target}");
    Ok(match action {
        WindowAction::Focus => vec![focus],
        WindowAction::Close => vec![format!("closewindow {target}")],
        WindowAction::ToggleMinimize => {
            return Err(WindowError::Backend("Hyprland has no minimize".into()));
        }
        WindowAction::ToggleMaximize => vec![focus, "fullscreen 1".into()],
        WindowAction::ToggleFullscreen => vec![focus, "fullscreen 0".into()],
        WindowAction::Center { output } => {
            let mut cmds = vec![focus];
            if let Some(name) = output {
                validate_output_name(name)?;
                cmds.push(format!("movewindow mon:{name}"));
            }
            // `centerwindow` centers the focused window on its (possibly
            // just-changed) monitor; floating-only, like MoveTo/Resize.
            cmds.push("centerwindow".into());
            cmds
        }
        WindowAction::MoveToOutput { output } => {
            validate_output_name(output)?;
            vec![focus, format!("movewindow mon:{output}")]
        }
        WindowAction::MoveTo { x, y } => {
            vec![format!("movewindowpixel exact {x} {y},{target}")]
        }
        WindowAction::Resize { w, h } => {
            vec![format!("resizewindowpixel exact {w} {h},{target}")]
        }
        WindowAction::ToggleKeepAbove => {
            return Err(WindowError::Backend(
                "Hyprland has no keep-above state".into(),
            ));
        }
        WindowAction::Tile { .. } => {
            return Err(WindowError::Backend(
                "the tiling layout manages window placement on Hyprland — use the layout's own binds".into(),
            ));
        }
        WindowAction::Float => vec![format!("setfloating {target}")],
        WindowAction::TogglePin => vec![format!("pin {target}")],
        WindowAction::Opacity { percent } => {
            // Re-validate the provider's 10–100 bound before formatting.
            if !(10..=100).contains(percent) {
                return Err(WindowError::Backend(format!(
                    "opacity percent {percent} out of range 10–100"
                )));
            }
            let alpha = f64::from(*percent) / 100.0;
            vec![format!("setprop {target} opacity {alpha:.2}")]
        }
        // Resize FIRST, then move: `resizewindowpixel` resizes about the
        // window's center (shifting its top-left), so the move must land
        // last to fix the final position — verified live against Hyprland
        // 0.55.4 (at [50,60] + resize 720×520 drifts to [330,160]).
        WindowAction::SetFrame { x, y, w, h } => vec![
            format!("resizewindowpixel exact {w} {h},{target}"),
            format!("movewindowpixel exact {x} {y},{target}"),
        ],
        WindowAction::Swap { .. } => {
            return Err(WindowError::Backend(
                "swap is not supported on Hyprland yet".into(),
            ));
        }
        WindowAction::MoveToWorkspace { index } => {
            if *index == 0 {
                return Err(WindowError::Backend("workspace indices are 1-based".into()));
            }
            vec![format!("movetoworkspacesilent {index},{target}")]
        }
    })
}

/// Map a dispatch reply onto the error taxonomy. Success is the literal
/// `ok`; the window-vanished replies are the exact strings Hyprland's
/// dispatchers emit (v0.55.4) — anything unrecognized stays a plain
/// backend error, which is the safe default.
fn classify_dispatch_reply(window_id: &str, cmd: &str, reply: &str) -> Result<(), WindowError> {
    if reply == "ok" {
        return Ok(());
    }
    const WINDOW_GONE: [&str; 4] = [
        "No such window found",    // focuswindow
        "Window not found",        // setprop, fullscreen
        "moveWindow: no window",   // movewindowpixel
        "resizeWindow: no window", // resizewindowpixel
    ];
    if !window_id.is_empty() && WINDOW_GONE.contains(&reply) {
        return Err(WindowError::WindowGone(window_id.to_string()));
    }
    Err(WindowError::Backend(format!(
        "Hyprland dispatch '{cmd}' failed: {reply}"
    )))
}

// ---- snapshot decoding -------------------------------------------------

/// `fullscreen` in `j/clients`: an integer mode on current versions
/// (0 none, 1 maximized, 2 fullscreen) but a bool on older ones.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum WireFullscreen {
    Flag(bool),
    Mode(u8),
}

impl Default for WireFullscreen {
    fn default() -> Self {
        Self::Flag(false)
    }
}

impl WireFullscreen {
    /// True only for real fullscreen — mode 1 (maximized) maps to the
    /// same `fullscreen: false` a maximized KWin window reports.
    fn is_fullscreen(&self) -> bool {
        match self {
            Self::Flag(flag) => *flag,
            Self::Mode(mode) => *mode >= 2,
        }
    }
}

#[derive(serde::Deserialize)]
struct WireWorkspaceRef {
    id: i64,
}

#[derive(serde::Deserialize)]
struct WireClient {
    address: String,
    #[serde(default = "default_true")]
    mapped: bool,
    #[serde(default)]
    hidden: bool,
    at: [i64; 2],
    size: [i64; 2],
    #[serde(default)]
    workspace: Option<WireWorkspaceRef>,
    /// Integer monitor id (−1 = none), resolved via `j/monitors`.
    #[serde(default = "default_monitor")]
    monitor: i64,
    #[serde(default)]
    class: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    pid: i64,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    fullscreen: WireFullscreen,
    /// 0 = most recently focused; −1 = never focused. Missing on very
    /// old versions → sorted last.
    #[serde(default, rename = "focusHistoryID")]
    focus_history_id: Option<i64>,
}

fn default_true() -> bool {
    true
}

fn default_monitor() -> i64 {
    -1
}

#[derive(serde::Deserialize)]
struct WireMonitor {
    id: i64,
    name: String,
    x: i64,
    y: i64,
    /// Native pixel size — combined with `scale`/`transform` into the
    /// logical rect that matches window coordinates.
    width: i64,
    height: i64,
    #[serde(default = "default_scale")]
    scale: f64,
    /// Wayland output transform; odd values are 90°/270° rotations that
    /// swap width and height.
    #[serde(default)]
    transform: i64,
    #[serde(default)]
    focused: bool,
    #[serde(default, rename = "activeWorkspace")]
    active_workspace: Option<WireWorkspaceRef>,
}

fn default_scale() -> f64 {
    1.0
}

/// Only the id is needed: positive = a regular workspace, negative =
/// special or named.
#[derive(serde::Deserialize)]
struct WireWorkspace {
    id: i64,
}

/// Monitor pixel size → logical size: swap on 90°/270° transforms, then
/// divide by scale (matching how window geometry is reported).
fn logical_size(width: i64, height: i64, scale: f64, transform: i64) -> (i32, i32) {
    let (w, h) = if transform % 2 != 0 {
        (height, width)
    } else {
        (width, height)
    };
    let scale = if scale > 0.0 { scale } else { 1.0 };
    (
        (w as f64 / scale).round() as i32,
        (h as f64 / scale).round() as i32,
    )
}

fn coord(v: i64) -> i32 {
    i32::try_from(v).unwrap_or(0)
}

/// Assemble one [`DesktopSnapshot`] from the three query payloads. Pure
/// (fixture-testable). Unmapped/hidden windows and windows with an
/// unparseable address are skipped, never fatal; MRU order comes from
/// `focusHistoryID` ascending (never-focused windows last, stable).
fn parse_snapshot(
    clients: &str,
    monitors: &str,
    workspaces: &str,
) -> Result<DesktopSnapshot, WindowError> {
    let clients: Vec<WireClient> = serde_json::from_str(clients)
        .map_err(|err| WindowError::Backend(format!("bad clients JSON from Hyprland: {err}")))?;
    let monitors: Vec<WireMonitor> = serde_json::from_str(monitors)
        .map_err(|err| WindowError::Backend(format!("bad monitors JSON from Hyprland: {err}")))?;
    let workspaces: Vec<WireWorkspace> = serde_json::from_str(workspaces)
        .map_err(|err| WindowError::Backend(format!("bad workspaces JSON from Hyprland: {err}")))?;

    let monitor_names: HashMap<i64, String> =
        monitors.iter().map(|m| (m.id, m.name.clone())).collect();

    let mut ranked: Vec<(i64, WindowInfo)> = Vec::with_capacity(clients.len());
    for c in &clients {
        if !c.mapped || c.hidden {
            continue;
        }
        let Ok(id) = parse_window_address(&c.address) else {
            tracing::warn!(address = %c.address, "skipping window with unparseable address");
            continue;
        };
        let workspace_id = c.workspace.as_ref().map(|ws| ws.id);
        ranked.push((
            // Ascending focusHistoryID = MRU first; -1/missing sort last.
            c.focus_history_id.filter(|&r| r >= 0).unwrap_or(i64::MAX),
            WindowInfo {
                id,
                title: c.title.clone(),
                app_class: c.class.clone(),
                pid: u32::try_from(c.pid).ok().filter(|&pid| pid > 0),
                output: monitor_names.get(&c.monitor).cloned().unwrap_or_default(),
                geometry: Rect {
                    x: coord(c.at[0]),
                    y: coord(c.at[1]),
                    w: coord(c.size[0]),
                    h: coord(c.size[1]),
                },
                // Hyprland has no minimize and no keep-above.
                minimized: false,
                active: c.focus_history_id == Some(0),
                keep_above: false,
                // Pinned = on all workspaces; negative ids are special or
                // named workspaces, outside the 1-based numeric scheme.
                desktop: if c.pinned {
                    None
                } else {
                    workspace_id
                        .and_then(|id| u32::try_from(id).ok())
                        .filter(|&id| id > 0)
                },
                fullscreen: c.fullscreen.is_fullscreen(),
            },
        ));
    }
    ranked.sort_by_key(|(rank, _)| *rank);
    let windows = ranked.into_iter().map(|(_, w)| w).collect();

    let outputs = monitors
        .iter()
        .map(|m| {
            let (w, h) = logical_size(m.width, m.height, m.scale, m.transform);
            OutputInfo {
                name: m.name.clone(),
                geometry: Rect {
                    x: coord(m.x),
                    y: coord(m.y),
                    w,
                    h,
                },
                active: m.focused,
            }
        })
        .collect();

    let current_workspace = monitors
        .iter()
        .find(|m| m.focused)
        .and_then(|m| m.active_workspace.as_ref())
        .map(|ws| ws.id)
        .and_then(|id| u32::try_from(id).ok())
        .unwrap_or(0);

    Ok(DesktopSnapshot {
        windows,
        outputs,
        workspaces: workspaces.iter().filter(|ws| ws.id > 0).count() as u32,
        current_workspace,
    })
}

#[cfg(test)]
mod tests {
    use super::super::TileEdge;
    use super::*;

    const ADDR: &str = "0x55f13ea11a20";
    const ADDR2: &str = "0x60d3ff00b1c0";

    // ---- id validation -------------------------------------------------

    #[test]
    fn canonical_addresses_parse_and_trim() {
        assert_eq!(parse_window_address(ADDR).unwrap(), ADDR);
        assert_eq!(parse_window_address("0x1").unwrap(), "0x1");
        assert_eq!(parse_window_address(" 0x2a ").unwrap(), "0x2a");
        // 16 hex digits is the ceiling (a 64-bit pointer).
        assert_eq!(
            parse_window_address("0xffffffffffffffff").unwrap(),
            "0xffffffffffffffff"
        );
    }

    #[test]
    fn hostile_window_addresses_are_rejected() {
        for id in [
            "",
            "0x",
            "0xZZ",
            "1x5f",
            "0x5f;rm",
            "0X5F",                // uppercase prefix
            "0x5F",                // uppercase hex digit
            "0x5f rm",             // embedded space
            "0x1ffffffffffffffff", // 17 digits
            "5f",                  // missing prefix
            "{0x5f}",              // braces
            "0x5f\n", // trailing control char survives trim? (\n is trimmed — but then valid; see below)
            "not-a-uuid",
            "a1b2c3d4-e5f6-4890-abcd-ef0123456789", // a uuid is not an address
            "0x-5f",
            "0x5f.0",
        ] {
            // "0x5f\n" trims to a valid address — that mirrors the uuid
            // parser, which also trims. Exclude it from the hostile set.
            if id == "0x5f\n" {
                assert!(parse_window_address(id).is_ok());
                continue;
            }
            assert!(
                parse_window_address(id).is_err(),
                "{id:?} should be rejected"
            );
        }
    }

    // ---- socket path ---------------------------------------------------

    #[test]
    fn socket_candidates_prefer_runtime_dir_then_tmp() {
        let got = hyprland_socket_candidates(Some("abc123_1700000000_42"), Some("/run/user/1000"));
        assert_eq!(
            got,
            vec![
                PathBuf::from("/run/user/1000/hypr/abc123_1700000000_42/.socket.sock"),
                PathBuf::from("/tmp/hypr/abc123_1700000000_42/.socket.sock"),
            ]
        );
    }

    #[test]
    fn socket_candidates_without_runtime_dir_fall_back_to_tmp() {
        assert_eq!(
            hyprland_socket_candidates(Some("sig_1_2"), None),
            vec![PathBuf::from("/tmp/hypr/sig_1_2/.socket.sock")]
        );
        // Empty runtime dir behaves like an unset one.
        assert_eq!(
            hyprland_socket_candidates(Some("sig_1_2"), Some("")),
            vec![PathBuf::from("/tmp/hypr/sig_1_2/.socket.sock")]
        );
    }

    #[test]
    fn socket_candidates_refuse_missing_or_hostile_signatures() {
        assert!(hyprland_socket_candidates(None, Some("/run/user/1000")).is_empty());
        for sig in ["", "../escape", "a/b", "sig.sock", "sig sock", "sig\n"] {
            assert!(
                hyprland_socket_candidates(Some(sig), Some("/run/user/1000")).is_empty(),
                "{sig:?} should yield no candidates"
            );
        }
    }

    // ---- dispatch table --------------------------------------------------

    #[test]
    fn dispatch_for_single_command_actions() {
        let table: [(WindowAction, &str); 6] = [
            (WindowAction::Focus, "focuswindow address:0x55f13ea11a20"),
            (WindowAction::Close, "closewindow address:0x55f13ea11a20"),
            (
                WindowAction::MoveTo { x: -100, y: 200 },
                "movewindowpixel exact -100 200,address:0x55f13ea11a20",
            ),
            (
                WindowAction::Resize { w: 1280, h: 720 },
                "resizewindowpixel exact 1280 720,address:0x55f13ea11a20",
            ),
            (WindowAction::Float, "setfloating address:0x55f13ea11a20"),
            (WindowAction::TogglePin, "pin address:0x55f13ea11a20"),
        ];
        for (action, expected) in table {
            assert_eq!(
                dispatch_for(ADDR, &action).unwrap(),
                vec![expected.to_string()],
                "{action:?}"
            );
        }
    }

    #[test]
    fn dispatch_for_focus_prefixed_sequences() {
        assert_eq!(
            dispatch_for(ADDR, &WindowAction::ToggleMaximize).unwrap(),
            vec![
                "focuswindow address:0x55f13ea11a20".to_string(),
                "fullscreen 1".to_string(),
            ]
        );
        assert_eq!(
            dispatch_for(ADDR, &WindowAction::ToggleFullscreen).unwrap(),
            vec![
                "focuswindow address:0x55f13ea11a20".to_string(),
                "fullscreen 0".to_string(),
            ]
        );
        assert_eq!(
            dispatch_for(ADDR, &WindowAction::Center { output: None }).unwrap(),
            vec![
                "focuswindow address:0x55f13ea11a20".to_string(),
                "centerwindow".to_string(),
            ]
        );
        assert_eq!(
            dispatch_for(
                ADDR,
                &WindowAction::Center {
                    output: Some("DP-1".into())
                }
            )
            .unwrap(),
            vec![
                "focuswindow address:0x55f13ea11a20".to_string(),
                "movewindow mon:DP-1".to_string(),
                "centerwindow".to_string(),
            ]
        );
        assert_eq!(
            dispatch_for(
                ADDR,
                &WindowAction::MoveToOutput {
                    output: "HDMI-A-1".into()
                }
            )
            .unwrap(),
            vec![
                "focuswindow address:0x55f13ea11a20".to_string(),
                "movewindow mon:HDMI-A-1".to_string(),
            ]
        );
    }

    #[test]
    fn dispatch_for_set_frame_is_resize_then_move() {
        // Resize precedes move: `resizewindowpixel` resizes about the
        // center, so the move must land last to fix the final position.
        assert_eq!(
            dispatch_for(
                ADDR,
                &WindowAction::SetFrame {
                    x: 40,
                    y: -8,
                    w: 900,
                    h: 620
                }
            )
            .unwrap(),
            vec![
                "resizewindowpixel exact 900 620,address:0x55f13ea11a20".to_string(),
                "movewindowpixel exact 40 -8,address:0x55f13ea11a20".to_string(),
            ]
        );
    }

    #[test]
    fn dispatch_for_opacity_formats_two_decimals() {
        for (percent, expected) in [(10u8, "0.10"), (55, "0.55"), (100, "1.00")] {
            assert_eq!(
                dispatch_for(ADDR, &WindowAction::Opacity { percent }).unwrap(),
                vec![format!("setprop address:0x55f13ea11a20 opacity {expected}")]
            );
        }
        // The 10–100 bound is re-validated backend-side.
        for percent in [0u8, 9, 101, 255] {
            assert!(dispatch_for(ADDR, &WindowAction::Opacity { percent }).is_err());
        }
    }

    #[test]
    fn dispatch_for_move_to_workspace() {
        assert_eq!(
            dispatch_for(ADDR, &WindowAction::MoveToWorkspace { index: 3 }).unwrap(),
            vec!["movetoworkspacesilent 3,address:0x55f13ea11a20".to_string()]
        );
        assert!(dispatch_for(ADDR, &WindowAction::MoveToWorkspace { index: 0 }).is_err());
    }

    #[test]
    fn unsupported_actions_error_and_caps_exclude_them() {
        let unsupported = [
            WindowAction::ToggleMinimize,
            WindowAction::ToggleKeepAbove,
            WindowAction::Tile {
                edge: TileEdge::Left,
            },
            WindowAction::Swap {
                other_id: ADDR2.into(),
            },
        ];
        for action in unsupported {
            assert!(
                matches!(dispatch_for(ADDR, &action), Err(WindowError::Backend(_))),
                "{action:?} should be unsupported"
            );
        }
        let caps = HyprlandBackend {
            socket: PathBuf::from("/nonexistent"),
        }
        .caps();
        for missing in [
            WindowCaps::MINIMIZE,
            WindowCaps::KEEP_ABOVE,
            WindowCaps::TILE,
            WindowCaps::SWAP,
        ] {
            assert!(
                !caps.contains(missing),
                "{missing:?} must not be advertised"
            );
        }
        for present in [
            WindowCaps::LIST,
            WindowCaps::FOCUS,
            WindowCaps::CLOSE,
            WindowCaps::MAXIMIZE,
            WindowCaps::MOVE,
            WindowCaps::RESIZE,
            WindowCaps::MOVE_TO_OUTPUT,
            WindowCaps::FULLSCREEN,
            WindowCaps::PIN,
            WindowCaps::OPACITY,
            WindowCaps::WORKSPACES,
        ] {
            assert!(caps.contains(present), "{present:?} should be advertised");
        }
    }

    #[test]
    fn hostile_ids_and_output_names_never_reach_a_dispatch() {
        for id in ["0xZZ", "0x", "1x5f", "0x5f;rm", ""] {
            assert!(
                dispatch_for(id, &WindowAction::Focus).is_err(),
                "{id:?} should be rejected"
            );
        }
        for output in ["DP 1", "DP-1;rm -rf", "", "mon:déjà", "DP-1,evil"] {
            assert!(
                dispatch_for(
                    ADDR,
                    &WindowAction::MoveToOutput {
                        output: output.into()
                    }
                )
                .is_err(),
                "{output:?} should be rejected"
            );
            assert!(
                dispatch_for(
                    ADDR,
                    &WindowAction::Center {
                        output: Some(output.into())
                    }
                )
                .is_err(),
                "{output:?} should be rejected"
            );
        }
    }

    // ---- reply classification -------------------------------------------

    #[test]
    fn classify_dispatch_reply_maps_the_taxonomy() {
        assert!(classify_dispatch_reply(ADDR, "focuswindow x", "ok").is_ok());
        for gone in [
            "No such window found",
            "Window not found",
            "moveWindow: no window",
            "resizeWindow: no window",
        ] {
            let err = classify_dispatch_reply(ADDR, "cmd", gone).unwrap_err();
            assert!(
                matches!(&err, WindowError::WindowGone(id) if id == ADDR),
                "{gone:?} → {err}"
            );
        }
        // Monitor errors and unknown dispatchers are NOT window-gone.
        for other in ["Monitor DP-3 not found", "Invalid dispatcher", "not ok"] {
            let err = classify_dispatch_reply(ADDR, "cmd", other).unwrap_err();
            assert!(matches!(err, WindowError::Backend(_)), "{other:?} → {err}");
        }
        // Window-less dispatches (switch_workspace) never classify as gone.
        let err = classify_dispatch_reply("", "workspace 99", "Window not found").unwrap_err();
        assert!(matches!(err, WindowError::Backend(_)));
    }

    // ---- snapshot decoding ------------------------------------------------

    /// Field shapes copied from Hyprland v0.55.4's `HyprCtl.cpp` JSON
    /// serializers (extra fields present to prove they are ignored).
    fn clients_fixture() -> String {
        format!(
            r#"[
            {{
                "address": "{ADDR}",
                "mapped": true, "hidden": false, "visible": true,
                "at": [10, 46], "size": [1270, 668],
                "workspace": {{"id": 1, "name": "1"}},
                "floating": false, "monitor": 0,
                "class": "kitty", "title": "kitty — dev",
                "initialClass": "kitty", "initialTitle": "kitty",
                "pid": 4321, "xwayland": false, "pinned": false,
                "fullscreen": 0, "fullscreenClient": 0,
                "grouped": [], "tags": [], "swallowing": "0x0",
                "focusHistoryID": 1
            }},
            {{
                "address": "{ADDR2}",
                "mapped": true, "hidden": false,
                "at": [2560, 0], "size": [1920, 1080],
                "workspace": {{"id": 2, "name": "2"}},
                "floating": false, "monitor": 1,
                "class": "firefox", "title": "Palette — Mozilla Firefox",
                "pid": 999, "pinned": false,
                "fullscreen": 2,
                "focusHistoryID": 0
            }},
            {{
                "address": "0xaaaa0001",
                "mapped": true, "hidden": false,
                "at": [100, 100], "size": [640, 360],
                "workspace": {{"id": 1, "name": "1"}},
                "floating": true, "monitor": 0,
                "class": "mpv", "title": "video",
                "pid": -1, "pinned": true,
                "fullscreen": false,
                "focusHistoryID": 2
            }},
            {{
                "address": "0xaaaa0002",
                "mapped": true, "hidden": false,
                "at": [0, 0], "size": [800, 600],
                "workspace": {{"id": -99, "name": "special:magic"}},
                "floating": true, "monitor": 0,
                "class": "scratch", "title": "scratchpad",
                "pid": 777, "pinned": false,
                "fullscreen": 1,
                "focusHistoryID": 3
            }},
            {{
                "address": "0xaaaa0003",
                "mapped": false, "hidden": false,
                "at": [0, 0], "size": [1, 1],
                "workspace": {{"id": 1, "name": "1"}},
                "monitor": 0, "class": "ghost", "title": "unmapped",
                "pid": 1, "focusHistoryID": 4
            }},
            {{
                "address": "0xaaaa0004",
                "mapped": true, "hidden": true,
                "at": [0, 0], "size": [1, 1],
                "workspace": {{"id": 1, "name": "1"}},
                "monitor": 0, "class": "ghost", "title": "hidden",
                "pid": 1, "focusHistoryID": 5
            }},
            {{
                "address": "garbage",
                "mapped": true, "hidden": false,
                "at": [0, 0], "size": [1, 1],
                "workspace": {{"id": 1, "name": "1"}},
                "monitor": 0, "class": "evil", "title": "bad address",
                "pid": 1, "focusHistoryID": 6
            }}
        ]"#
        )
    }

    const MONITORS_FIXTURE: &str = r#"[
        {
            "id": 0, "name": "DP-1", "description": "Dell U2723QE",
            "make": "Dell", "model": "U2723QE", "serial": "X",
            "width": 2560, "height": 1440,
            "refreshRate": 144.0, "x": 0, "y": 0,
            "activeWorkspace": {"id": 1, "name": "1"},
            "specialWorkspace": {"id": 0, "name": ""},
            "reserved": [0, 30, 0, 0],
            "scale": 1.0, "transform": 0,
            "focused": true, "dpmsStatus": true, "vrr": false,
            "disabled": false
        },
        {
            "id": 1, "name": "HDMI-A-1",
            "width": 3840, "height": 2160,
            "refreshRate": 60.0, "x": 2560, "y": 0,
            "activeWorkspace": {"id": 2, "name": "2"},
            "reserved": [0, 0, 0, 0],
            "scale": 2.0, "transform": 0,
            "focused": false
        }
    ]"#;

    const WORKSPACES_FIXTURE: &str = r#"[
        {"id": 1, "name": "1", "monitor": "DP-1", "monitorID": 0, "windows": 2,
         "hasfullscreen": false, "lastwindow": "0x55f13ea11a20", "lastwindowtitle": "kitty"},
        {"id": 2, "name": "2", "monitor": "HDMI-A-1", "monitorID": 1, "windows": 1,
         "hasfullscreen": true, "lastwindow": "0x60d3ff00b1c0", "lastwindowtitle": "firefox"},
        {"id": -99, "name": "special:magic", "monitor": "DP-1", "monitorID": 0, "windows": 1,
         "hasfullscreen": false, "lastwindow": "0xaaaa0002", "lastwindowtitle": "scratchpad"}
    ]"#;

    #[test]
    fn snapshot_fixture_decodes() {
        let snap =
            parse_snapshot(&clients_fixture(), MONITORS_FIXTURE, WORKSPACES_FIXTURE).unwrap();

        // Unmapped, hidden and bad-address windows are skipped, not fatal.
        assert_eq!(snap.windows.len(), 4);

        // MRU order = focusHistoryID ascending: firefox(0) first.
        let ids: Vec<&str> = snap.windows.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, vec![ADDR2, ADDR, "0xaaaa0001", "0xaaaa0002"]);

        let firefox = &snap.windows[0];
        assert!(firefox.active);
        assert!(firefox.fullscreen); // int mode 2 = real fullscreen
        assert_eq!(firefox.desktop, Some(2));
        assert_eq!(firefox.output, "HDMI-A-1"); // monitor id 1 resolved
        assert_eq!(firefox.pid, Some(999));
        assert_eq!(
            firefox.geometry,
            Rect {
                x: 2560,
                y: 0,
                w: 1920,
                h: 1080
            }
        );

        let kitty = &snap.windows[1];
        assert!(!kitty.active && !kitty.fullscreen && !kitty.minimized && !kitty.keep_above);
        assert_eq!(kitty.desktop, Some(1));
        assert_eq!(kitty.output, "DP-1");
        assert_eq!(kitty.title, "kitty — dev");
        assert_eq!(kitty.app_class, "kitty");

        // Pinned → on all workspaces → desktop None; pid -1 → None;
        // fullscreen bool form decodes.
        let mpv = &snap.windows[2];
        assert_eq!(mpv.desktop, None);
        assert_eq!(mpv.pid, None);
        assert!(!mpv.fullscreen);

        // Special workspace (negative id) → desktop None; fullscreen
        // mode 1 = maximized, NOT fullscreen.
        let scratch = &snap.windows[3];
        assert_eq!(scratch.desktop, None);
        assert!(!scratch.fullscreen);

        // Outputs: logical size (pixel size / scale), focused flag.
        assert_eq!(snap.outputs.len(), 2);
        assert_eq!(snap.outputs[0].name, "DP-1");
        assert!(snap.outputs[0].active);
        assert_eq!(
            snap.outputs[0].geometry,
            Rect {
                x: 0,
                y: 0,
                w: 2560,
                h: 1440
            }
        );
        assert_eq!(
            snap.outputs[1].geometry,
            Rect {
                x: 2560,
                y: 0,
                w: 1920,
                h: 1080
            }
        ); // 3840x2160 @ scale 2

        // Special workspaces don't count; current = focused monitor's.
        assert_eq!(snap.workspaces, 2);
        assert_eq!(snap.current_workspace, 1);
    }

    #[test]
    fn snapshot_rejects_malformed_json() {
        assert!(parse_snapshot("", "[]", "[]").is_err());
        assert!(parse_snapshot("null", "[]", "[]").is_err());
        assert!(parse_snapshot("[]", "{}", "[]").is_err());
        assert!(parse_snapshot("[]", "[]", "3").is_err());
        // Valid but empty desktop decodes to an empty snapshot.
        let snap = parse_snapshot("[]", "[]", "[]").unwrap();
        assert!(snap.windows.is_empty() && snap.outputs.is_empty());
        assert_eq!(snap.workspaces, 0);
        assert_eq!(snap.current_workspace, 0);
    }

    #[test]
    fn logical_size_handles_scale_and_rotation() {
        assert_eq!(logical_size(2560, 1440, 1.0, 0), (2560, 1440));
        assert_eq!(logical_size(3840, 2160, 2.0, 0), (1920, 1080));
        assert_eq!(logical_size(3840, 2160, 1.6, 0), (2400, 1350));
        // 90° rotation swaps the axes before scaling.
        assert_eq!(logical_size(2560, 1440, 1.0, 1), (1440, 2560));
        assert_eq!(logical_size(2560, 1440, 1.0, 3), (1440, 2560));
        // A degenerate scale must not divide by zero.
        assert_eq!(logical_size(100, 100, 0.0, 0), (100, 100));
    }

    // ---- live mutation ------------------------------------------------------

    async fn hypr_settle() {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }

    async fn find(backend: &HyprlandBackend, id: &str) -> Option<WindowInfo> {
        backend
            .snapshot()
            .await
            .expect("snapshot")
            .windows
            .into_iter()
            .find(|w| w.id == id)
    }

    fn close_to(a: i32, b: i32, tol: i32) -> bool {
        (a - b).abs() <= tol
    }

    /// Live mutation drill against a *scratch nested* Hyprland session
    /// (`$HYPRLAND_INSTANCE_SIGNATURE`). Never point this at a real
    /// session — it moves, resizes, floats and closes the test window.
    /// Only a window we spawned (kitty/alacritty) is ever touched; skips
    /// gracefully when none is present. This is the backend's first
    /// live-run harness (it was previously only source-verified).
    #[tokio::test]
    #[ignore = "requires a scratch nested Hyprland session (HYPRLAND_INSTANCE_SIGNATURE); mutates windows"]
    async fn hyprland_live_mutation() {
        let backend = HyprlandBackend::new().expect("HYPRLAND_INSTANCE_SIGNATURE must be live");
        let snap = backend.snapshot().await.expect("snapshot");
        let Some(target) = snap
            .windows
            .iter()
            .find(|w| matches!(w.app_class.as_str(), "kitty" | "Alacritty" | "alacritty"))
            .cloned()
        else {
            println!(
                "SKIP: no kitty/alacritty test window (windows: {:?})",
                snap.windows
                    .iter()
                    .map(|w| w.app_class.as_str())
                    .collect::<Vec<_>>()
            );
            return;
        };
        let id = target.id.clone();
        println!("target {id}: {target:?}");

        // Focus.
        backend.act(&id, WindowAction::Focus).await.expect("Focus");
        hypr_settle().await;
        assert!(
            find(&backend, &id).await.expect("after Focus").active,
            "should be focused"
        );

        // Fullscreen there and back — Hyprland reports mode 2 (fullscreen).
        backend
            .act(&id, WindowAction::ToggleFullscreen)
            .await
            .expect("Fullscreen");
        hypr_settle().await;
        assert!(
            find(&backend, &id).await.expect("fs").fullscreen,
            "should be fullscreen"
        );
        backend
            .act(&id, WindowAction::ToggleFullscreen)
            .await
            .expect("Fullscreen back");
        hypr_settle().await;
        assert!(
            !find(&backend, &id).await.expect("unfs").fullscreen,
            "should exit fullscreen"
        );

        // Float, then absolute move + resize. Hyprland's `at`/`size` are
        // global frame coordinates.
        backend.act(&id, WindowAction::Float).await.expect("Float");
        hypr_settle().await;
        backend
            .act(&id, WindowAction::MoveTo { x: 50, y: 60 })
            .await
            .expect("MoveTo");
        hypr_settle().await;
        let moved = find(&backend, &id).await.expect("moved").geometry;
        println!("after MoveTo(50,60): {moved:?}");
        assert!(
            close_to(moved.x, 50, 8) && close_to(moved.y, 60, 8),
            "near (50,60): {moved:?}"
        );

        backend
            .act(&id, WindowAction::Resize { w: 720, h: 520 })
            .await
            .expect("Resize");
        hypr_settle().await;
        let resized = find(&backend, &id).await.expect("resized").geometry;
        println!("after Resize(720x520): {resized:?}");
        assert!(
            close_to(resized.w, 720, 64) && close_to(resized.h, 520, 64),
            "near 720x520: {resized:?}"
        );

        // SetFrame validates the resize-then-move order (resize recenters).
        backend
            .act(
                &id,
                WindowAction::SetFrame {
                    x: 90,
                    y: 110,
                    w: 640,
                    h: 480,
                },
            )
            .await
            .expect("SetFrame");
        hypr_settle().await;
        let framed = find(&backend, &id).await.expect("framed").geometry;
        println!("after SetFrame(90,110,640,480): {framed:?}");
        assert!(
            close_to(framed.x, 90, 8)
                && close_to(framed.y, 110, 8)
                && close_to(framed.w, 640, 64)
                && close_to(framed.h, 480, 64),
            "SetFrame should place and size: {framed:?}"
        );

        // Pin (floating window): our snapshot maps pinned → desktop None.
        backend
            .act(&id, WindowAction::TogglePin)
            .await
            .expect("Pin");
        hypr_settle().await;
        assert_eq!(
            find(&backend, &id).await.expect("pinned").desktop,
            None,
            "pinned → desktop None"
        );
        backend
            .act(&id, WindowAction::TogglePin)
            .await
            .expect("Unpin");
        hypr_settle().await;
        assert!(
            find(&backend, &id)
                .await
                .expect("unpinned")
                .desktop
                .is_some(),
            "unpinned rejoins a workspace"
        );

        // Opacity — assert Hyprland accepts the command (setprop).
        backend
            .act(&id, WindowAction::Opacity { percent: 80 })
            .await
            .expect("Opacity");
        hypr_settle().await;

        // Workspaces: move to a workspace the window isn't on, then switch.
        let current = find(&backend, &id).await.expect("w").desktop.unwrap_or(1);
        let target_ws = if current == 3 { 4 } else { 3 };
        backend
            .act(&id, WindowAction::MoveToWorkspace { index: target_ws })
            .await
            .expect("MoveToWorkspace");
        hypr_settle().await;
        assert_eq!(
            find(&backend, &id).await.expect("moved ws").desktop,
            Some(target_ws),
            "on workspace {target_ws}"
        );
        backend
            .switch_workspace(target_ws)
            .await
            .expect("switch_workspace");
        hypr_settle().await;
        assert_eq!(
            backend.snapshot().await.expect("snap").current_workspace,
            target_ws,
            "workspace {target_ws} current"
        );

        // Bogus address: focuswindow replies "No such window found" →
        // WindowGone (verified live against 0.55.4).
        match backend.act("0xdeadbeef", WindowAction::Focus).await {
            Ok(()) => panic!("focus on a bogus address should not succeed"),
            Err(err) => {
                println!("bogus-address classified as: {err:?}");
                assert!(
                    matches!(&err, WindowError::WindowGone(a) if a == "0xdeadbeef"),
                    "bogus address should be WindowGone, got {err:?}"
                );
            }
        }

        // Close.
        backend.act(&id, WindowAction::Close).await.expect("Close");
        hypr_settle().await;
        assert!(
            find(&backend, &id).await.is_none(),
            "window gone after Close"
        );
    }
}
