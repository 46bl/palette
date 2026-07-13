//! niri backend: one-shot JSON requests over the compositor's IPC socket.
//!
//! niri serves a JSON-lines protocol on a UNIX socket at `$NIRI_SOCKET`.
//! One request per connection: connect, write one line of JSON + `'\n'`,
//! shut down the write side, read one reply line. Requests are the
//! serde-serialized `niri_ipc::Request` enum — queries are bare strings
//! (`"Windows"`, `"Workspaces"`, `"Outputs"`), actions are externally
//! tagged (`{"Action":{"FocusWindow":{"id":5}}}`). The reply is a
//! serialized `Result<Response, String>`: `{"Ok":{"Windows":[...]}}` on
//! success, `{"Err":"message"}` on failure, and actions answer
//! `{"Ok":"Handled"}`.
//!
//! LICENSE NOTE: the official `niri-ipc` crate is GPL-3.0 and this
//! workspace is MIT, so it is neither a dependency nor a source of code.
//! The minimal serde structs below are hand-written against the *wire
//! format* as documented on docs.rs (niri-ipc 26.4.0):
//!
//! - `struct.Window.html` — id: u64, title/app_id: Option<String>,
//!   pid: Option<i32>, workspace_id: Option<u64>, is_focused/is_floating/
//!   is_urgent: bool, layout: WindowLayout. **No fullscreen flag exists**,
//!   so [`WindowInfo::fullscreen`] is always `false` here.
//! - `struct.WindowLayout.html` — tile_pos_in_workspace_view:
//!   Option<(f64, f64)>, window_size: (i32, i32), tile_size, …
//! - `struct.Workspace.html` — id: u64, idx: u8 (1-based per output),
//!   name/output: Option<String>, is_active/is_focused: bool,
//!   active_window_id: Option<u64>.
//! - `struct.Output.html` + `struct.LogicalOutput.html` — the Outputs
//!   reply maps connector name → Output with `logical:
//!   Option<{x, y, width, height, scale, transform}>` (already logical
//!   pixels — no scale math needed, unlike Hyprland).
//! - `enum.Action.html`, `enum.SizeChange.html`,
//!   `enum.PositionChange.html`, `enum.WorkspaceReferenceArg.html`,
//!   `enum.Response.html`, `type.Reply.html` — all plain serde derives,
//!   externally tagged (`{"SetFixed":500}`, `{"Index":3}`).
//!
//! niri's IPC evolves, so every deserialized struct tolerates unknown
//! fields (serde's default; never `deny_unknown_fields`) and optional
//! fields carry `#[serde(default)]`.
//!
//! Divergences from the KWin backend, chosen honest-over-wrong:
//!
//! - no minimize, maximize, keep-above, pin, opacity, tile or swap — all
//!   return [`WindowError::Backend`] (defense in depth: the provider
//!   caps-gates rows, but a direct or stale call still errors rather than
//!   silently no-opping);
//! - window geometry is the tile position in the current workspace
//!   *view* plus the window size — workspace-view-relative, not
//!   compositor-global. niri reports a `null` view position for windows
//!   without a current view slot (and, as of 26.04, even for the plainly
//!   on-screen focused tile), so the position falls back to (0, 0) while
//!   the always-present window size is kept;
//! - niri exposes no stacking order: the focused window sorts first, the
//!   rest keep reply order;
//! - [`WindowAction::MoveTo`] / [`WindowAction::SetFrame`] map onto
//!   `MoveFloatingWindow` — floating-only best effort; for tiled windows
//!   niri's own error is surfaced instead of being masked;
//! - [`WindowAction::SetFrame`] is three round trips (move + width +
//!   height), not one atomic call, and [`WindowAction::Resize`] is two.
//!
//! Window ids are niri's u64 window ids in decimal string form.
//! [`parse_window_id`] is the injection choke point mirroring
//! `hyprland::parse_window_address`: serde serialization makes injection
//! structurally impossible, but nothing that fails the 1–20-digit u64
//! parse ever reaches a request, as defense-in-depth and for clear
//! errors.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::{
    DesktopSnapshot, OutputInfo, Rect, WindowAction, WindowBackend, WindowCaps, WindowError,
    WindowInfo,
};

/// How long one socket round trip may take before the request times out.
const REQUEST_TIMEOUT: Duration = Duration::from_millis(800);

/// Upper bound on a single IPC reply line (16 MiB). A real Windows reply
/// is a few KiB; this only guards against a runaway or hostile peer on the
/// socket, mirroring the sway backend's `MAX_REPLY_LEN`.
const MAX_REPLY_LEN: u64 = 16 * 1024 * 1024;

/// Detect a running niri session and construct the backend: `$NIRI_SOCKET`
/// set, non-empty, and pointing at an existing socket path.
pub(super) fn detect() -> Option<Arc<dyn WindowBackend>> {
    if std::env::var_os("NIRI_SOCKET").is_none() {
        tracing::info!("NIRI_SOCKET not set; skipping the niri backend");
        return None;
    }
    match NiriBackend::new() {
        Ok(backend) => {
            tracing::debug!("window control: using the niri IPC backend");
            Some(Arc::new(backend))
        }
        Err(err) => {
            tracing::info!(%err, "NIRI_SOCKET present but the niri backend failed to initialize");
            None
        }
    }
}

pub struct NiriBackend {
    socket: PathBuf,
}

impl NiriBackend {
    /// Resolve the IPC socket from the environment. Fails with
    /// [`WindowError::Unavailable`] when `$NIRI_SOCKET` is unset, empty,
    /// or points at a path that does not exist — the caller treats that
    /// as "no niri here", not as a hard error.
    pub fn new() -> Result<Self, WindowError> {
        let socket = std::env::var_os("NIRI_SOCKET")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| WindowError::Unavailable("NIRI_SOCKET is not set or empty".into()))?;
        if !socket.exists() {
            return Err(WindowError::Unavailable(format!(
                "niri IPC socket {} does not exist (stale NIRI_SOCKET?)",
                socket.display()
            )));
        }
        tracing::debug!(socket = %socket.display(), "niri IPC socket found");
        Ok(Self { socket })
    }

    /// One request → reply round trip: one connection per request, write
    /// the request line, half-close, read exactly one reply line (niri
    /// answers line-per-request, so reading to EOF is not required and
    /// could stall on future protocol changes).
    async fn request_line(&self, line: &str) -> Result<String, WindowError> {
        let io = async {
            let mut stream = UnixStream::connect(&self.socket).await.map_err(|err| {
                WindowError::Unavailable(format!("connect {}: {err}", self.socket.display()))
            })?;
            let mut payload = String::with_capacity(line.len() + 1);
            payload.push_str(line);
            payload.push('\n');
            stream
                .write_all(payload.as_bytes())
                .await
                .map_err(|err| WindowError::Backend(format!("write request: {err}")))?;
            stream
                .shutdown()
                .await
                .map_err(|err| WindowError::Backend(format!("shutdown write side: {err}")))?;
            let mut reply = String::new();
            // Cap the line read at [`MAX_REPLY_LEN`]: the timeout bounds
            // time, not bytes, so a hostile/runaway peer on the socket
            // cannot balloon memory before it fires. A reply reaching the
            // cap is treated as overflow (real replies are far smaller).
            let read = BufReader::new(stream.take(MAX_REPLY_LEN + 1))
                .read_line(&mut reply)
                .await
                .map_err(|err| WindowError::Backend(format!("read reply: {err}")))?;
            if read as u64 > MAX_REPLY_LEN {
                return Err(WindowError::Backend(format!(
                    "niri reply exceeded {MAX_REPLY_LEN} bytes"
                )));
            }
            Ok(reply)
        };
        tokio::time::timeout(REQUEST_TIMEOUT, io)
            .await
            .map_err(|_| WindowError::Timeout)?
    }

    /// Send one query request and return the raw reply line.
    async fn query(&self, request: &Request) -> Result<String, WindowError> {
        self.request_line(&encode_request(request)?).await
    }

    /// Run one action round trip; `window_id` is only used to classify a
    /// window-vanished reply (empty for window-less actions).
    async fn action(&self, window_id: &str, action: Action) -> Result<(), WindowError> {
        let reply = self
            .request_line(&encode_request(&Request::Action(action))?)
            .await?;
        match decode_reply(window_id, &reply)? {
            WireResponse::Handled => {}
            other => {
                // Any `Ok` counts as success; niri answers actions with
                // `"Handled"` today, but a future payload is not an error.
                tracing::debug!(?other, "unexpected non-Handled reply to a niri action");
            }
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl WindowBackend for NiriBackend {
    fn id(&self) -> &'static str {
        "niri"
    }

    fn caps(&self) -> WindowCaps {
        // Deliberately excluded: MINIMIZE/MAXIMIZE (niri's scrolling
        // layout has neither), KEEP_ABOVE, PIN, OPACITY (no such IPC
        // actions), TILE (the scrolling layout owns placement), SWAP
        // (no window-to-window swap action).
        WindowCaps::LIST
            | WindowCaps::FOCUS
            | WindowCaps::CLOSE
            | WindowCaps::FULLSCREEN
            | WindowCaps::MOVE
            | WindowCaps::RESIZE
            | WindowCaps::MOVE_TO_OUTPUT
            | WindowCaps::WORKSPACES
    }

    async fn snapshot(&self) -> Result<DesktopSnapshot, WindowError> {
        let windows = self.query(&Request::Windows).await?;
        let workspaces = self.query(&Request::Workspaces).await?;
        let outputs = self.query(&Request::Outputs).await?;
        parse_snapshot(&windows, &workspaces, &outputs)
    }

    async fn act(&self, window_id: &str, action: WindowAction) -> Result<(), WindowError> {
        let id = parse_window_id(window_id)?;
        for action in actions_for(id, &action)? {
            self.action(window_id, action).await?;
        }
        Ok(())
    }

    async fn switch_workspace(&self, index: u32) -> Result<(), WindowError> {
        let reference = WorkspaceReferenceArg::Index(workspace_index(index)?);
        self.action("", Action::FocusWorkspace { reference }).await
    }
}

/// Parse a window id into niri's u64 form. This is the injection choke
/// point for ids (the analog of Hyprland's address parse): 1–20 ASCII
/// digits that parse as u64 — the shape [`build_snapshot`] emits — and
/// nothing else ever reaches a request. No trimming: whitespace means
/// the id did not come from a snapshot of ours.
pub(super) fn parse_window_id(raw: &str) -> Result<u64, WindowError> {
    let valid_shape = !raw.is_empty() && raw.len() <= 20 && raw.bytes().all(|b| b.is_ascii_digit());
    match raw.parse::<u64>() {
        Ok(id) if valid_shape => Ok(id),
        _ => Err(WindowError::Backend(format!("invalid window id {raw:?}"))),
    }
}

/// Output connector charset: `^[A-Za-z0-9._-]+$` (niri also accepts
/// make/model/serial strings for output matching, but this backend only
/// ever passes connector names through).
fn validate_output_name(name: &str) -> Result<(), WindowError> {
    let valid = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(WindowError::Backend(format!(
            "invalid output name {name:?}"
        )))
    }
}

/// Workspace indices ride niri's `WorkspaceReferenceArg::Index(u8)`:
/// 1-based, capped at 255.
fn workspace_index(index: u32) -> Result<u8, WindowError> {
    if index == 0 {
        return Err(WindowError::Backend("workspace indices are 1-based".into()));
    }
    u8::try_from(index).map_err(|_| {
        WindowError::Backend(format!(
            "workspace index {index} exceeds niri's maximum of 255"
        ))
    })
}

fn unsupported(verb: &str) -> WindowError {
    WindowError::Backend(format!("niri does not support {verb}"))
}

/// `Resize`/`SetFrame` sizes ride niri's `SizeChange::SetFixed(i32)`.
fn size_px(what: &str, value: u32) -> Result<i32, WindowError> {
    i32::try_from(value)
        .map_err(|_| WindowError::Backend(format!("{what} {value} exceeds the supported range")))
}

fn move_floating(id: u64, x: i32, y: i32) -> Action {
    Action::MoveFloatingWindow {
        id,
        x: PositionChange::SetFixed(f64::from(x)),
        y: PositionChange::SetFixed(f64::from(y)),
    }
}

/// Map one [`WindowAction`] onto the niri action sequence that implements
/// it. Pure — the whole table is unit-testable without a socket. The
/// window id arrives pre-parsed, so no string ever crosses into a
/// request unvalidated.
pub(super) fn actions_for(id: u64, action: &WindowAction) -> Result<Vec<Action>, WindowError> {
    Ok(match action {
        WindowAction::Focus => vec![Action::FocusWindow { id }],
        WindowAction::Close => vec![Action::CloseWindow { id }],
        WindowAction::ToggleMinimize => return Err(unsupported("minimize")),
        WindowAction::ToggleMaximize => return Err(unsupported("maximize")),
        // `FullscreenWindow` toggles on niri.
        WindowAction::ToggleFullscreen => vec![Action::FullscreenWindow { id }],
        WindowAction::Center { output } => {
            let mut actions = Vec::new();
            if let Some(name) = output {
                validate_output_name(name)?;
                actions.push(Action::MoveWindowToMonitor {
                    id,
                    output: name.clone(),
                });
            }
            actions.push(Action::CenterWindow { id });
            actions
        }
        WindowAction::MoveToOutput { output } => {
            validate_output_name(output)?;
            vec![Action::MoveWindowToMonitor {
                id,
                output: output.clone(),
            }]
        }
        // Floating-only: niri refuses to move tiled windows to fixed
        // coordinates and its error is surfaced, not masked.
        WindowAction::MoveTo { x, y } => vec![move_floating(id, *x, *y)],
        WindowAction::Resize { w, h } => vec![
            Action::SetWindowWidth {
                id,
                change: SizeChange::SetFixed(size_px("width", *w)?),
            },
            Action::SetWindowHeight {
                id,
                change: SizeChange::SetFixed(size_px("height", *h)?),
            },
        ],
        WindowAction::ToggleKeepAbove => return Err(unsupported("keep-above")),
        WindowAction::Tile { .. } => return Err(unsupported("tiling snap")),
        WindowAction::Float => vec![Action::MoveWindowToFloating { id }],
        WindowAction::TogglePin => return Err(unsupported("pin")),
        WindowAction::Opacity { .. } => return Err(unsupported("opacity")),
        // Floating-only best effort: move + width + height, three round
        // trips (niri has no atomic set-frame).
        WindowAction::SetFrame { x, y, w, h } => vec![
            move_floating(id, *x, *y),
            Action::SetWindowWidth {
                id,
                change: SizeChange::SetFixed(size_px("width", *w)?),
            },
            Action::SetWindowHeight {
                id,
                change: SizeChange::SetFixed(size_px("height", *h)?),
            },
        ],
        WindowAction::Swap { .. } => return Err(unsupported("swap")),
        WindowAction::MoveToWorkspace { index } => vec![Action::MoveWindowToWorkspace {
            window_id: id,
            reference: WorkspaceReferenceArg::Index(workspace_index(*index)?),
            focus: false,
        }],
    })
}

// ---- wire types: requests ------------------------------------------------

/// The subset of `niri_ipc::Request` this backend sends. Plain serde
/// derive matches the documented wire shape: unit variants serialize as
/// bare strings, `Action` is externally tagged.
#[derive(Debug, serde::Serialize)]
pub(super) enum Request {
    Windows,
    Workspaces,
    Outputs,
    Action(Action),
}

/// The subset of `niri_ipc::Action` this backend uses. Field names and
/// declaration order match the documented wire shape; ids are plain
/// `u64` even where niri accepts `Option<u64>` — a bare number
/// deserializes into `Some`, and this backend always addresses an
/// explicit window.
#[derive(Debug, serde::Serialize)]
pub(super) enum Action {
    FocusWindow {
        id: u64,
    },
    CloseWindow {
        id: u64,
    },
    FullscreenWindow {
        id: u64,
    },
    CenterWindow {
        id: u64,
    },
    MoveWindowToMonitor {
        id: u64,
        output: String,
    },
    SetWindowWidth {
        id: u64,
        change: SizeChange,
    },
    SetWindowHeight {
        id: u64,
        change: SizeChange,
    },
    MoveWindowToFloating {
        id: u64,
    },
    MoveWindowToWorkspace {
        window_id: u64,
        reference: WorkspaceReferenceArg,
        focus: bool,
    },
    FocusWorkspace {
        reference: WorkspaceReferenceArg,
    },
    MoveFloatingWindow {
        id: u64,
        x: PositionChange,
        y: PositionChange,
    },
}

/// `niri_ipc::SizeChange`, `SetFixed` only — serializes as
/// `{"SetFixed":500}`.
#[derive(Debug, serde::Serialize)]
pub(super) enum SizeChange {
    SetFixed(i32),
}

/// `niri_ipc::PositionChange`, `SetFixed` only — serializes as
/// `{"SetFixed":40.0}`.
#[derive(Debug, serde::Serialize)]
pub(super) enum PositionChange {
    SetFixed(f64),
}

/// `niri_ipc::WorkspaceReferenceArg`, `Index` only — serializes as
/// `{"Index":3}`.
#[derive(Debug, serde::Serialize)]
pub(super) enum WorkspaceReferenceArg {
    Index(u8),
}

fn encode_request(request: &Request) -> Result<String, WindowError> {
    serde_json::to_string(request)
        .map_err(|err| WindowError::Backend(format!("encode niri request: {err}")))
}

// ---- wire types: replies ---------------------------------------------------

/// `niri_ipc::Reply = Result<Response, String>` — serde serializes a
/// `Result` externally tagged, so the wire shape is `{"Ok":…}` /
/// `{"Err":"…"}`.
#[derive(Debug, serde::Deserialize)]
enum WireReply {
    Ok(WireResponse),
    Err(String),
}

/// The `niri_ipc::Response` variants this backend can receive for the
/// requests it sends. Anything else fails decoding and surfaces as a
/// backend error naming the unexpected variant.
#[derive(Debug, serde::Deserialize)]
enum WireResponse {
    Handled,
    Windows(Vec<WireWindow>),
    Workspaces(Vec<WireWorkspace>),
    Outputs(HashMap<String, WireOutput>),
}

#[derive(Debug, serde::Deserialize)]
struct WireWindow {
    id: u64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    pid: Option<i32>,
    #[serde(default)]
    workspace_id: Option<u64>,
    #[serde(default)]
    is_focused: bool,
    #[serde(default)]
    layout: WireLayout,
}

/// The slice of `niri_ipc::WindowLayout` the snapshot needs. All values
/// are logical pixels; the tile position is relative to the current
/// workspace *view* and `null` for windows without a current view slot
/// (niri 26.04 also returns `null` for the on-screen focused tile).
#[derive(Debug, Default, serde::Deserialize)]
struct WireLayout {
    #[serde(default)]
    tile_pos_in_workspace_view: Option<(f64, f64)>,
    #[serde(default)]
    window_size: (i32, i32),
}

#[derive(Debug, serde::Deserialize)]
struct WireWorkspace {
    id: u64,
    /// 1-based index of the workspace on its output.
    idx: u8,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    is_focused: bool,
}

#[derive(Debug, serde::Deserialize)]
struct WireOutput {
    /// Position and size in the compositor's logical coordinate space;
    /// `None` while the output is disabled.
    #[serde(default)]
    logical: Option<WireLogical>,
}

#[derive(Debug, serde::Deserialize)]
struct WireLogical {
    #[serde(default)]
    x: i32,
    #[serde(default)]
    y: i32,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
}

/// Decode one reply line; `window_id` is only used to classify an error
/// as window-gone (empty for window-less requests).
fn decode_reply(window_id: &str, line: &str) -> Result<WireResponse, WindowError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(WindowError::Backend("empty reply from niri".into()));
    }
    match serde_json::from_str::<WireReply>(trimmed) {
        Ok(WireReply::Ok(response)) => Ok(response),
        Ok(WireReply::Err(msg)) => Err(classify_error_reply(window_id, &msg)),
        Err(err) => Err(WindowError::Backend(format!(
            "bad reply JSON from niri: {err}"
        ))),
    }
}

/// Map an `{"Err":…}` payload onto the error taxonomy. niri's error
/// strings are not a stable API, so window-gone detection is a
/// deliberately loose contains-based heuristic — "window" plus a
/// missing-ness phrase — rather than exact string matching; anything
/// unrecognized stays a plain backend error, the safe default.
fn classify_error_reply(window_id: &str, msg: &str) -> WindowError {
    let lower = msg.to_ascii_lowercase();
    let missing = lower.contains("not found")
        || lower.contains("no such")
        || lower.contains("does not exist")
        || lower.contains("doesn't exist")
        || lower.contains("no window");
    if !window_id.is_empty() && lower.contains("window") && missing {
        return WindowError::WindowGone(window_id.to_string());
    }
    WindowError::Backend(format!("niri: {msg}"))
}

fn unexpected_reply(request: &str, got: &WireResponse) -> WindowError {
    WindowError::Backend(format!("unexpected niri reply to {request}: {got:?}"))
}

// ---- snapshot decoding -----------------------------------------------------

/// Window geometry: the window size (always reported) plus the tile
/// position in the current workspace view. Workspace-view-relative, not
/// compositor-global — niri reports no global frames. The position is
/// absent for windows without a current view slot (niri 26.04 also
/// reports `null` for the plainly on-screen focused tile); those keep
/// their real size at position (0, 0) rather than collapsing to an
/// all-zero rect, so size-based checks (fullscreen/resize) still work.
fn window_rect(layout: &WireLayout) -> Rect {
    let (x, y) = match layout.tile_pos_in_workspace_view {
        Some((x, y)) => (x.round() as i32, y.round() as i32),
        None => (0, 0),
    };
    Rect {
        x,
        y,
        w: layout.window_size.0,
        h: layout.window_size.1,
    }
}

fn dim(v: u32) -> i32 {
    i32::try_from(v).unwrap_or(0)
}

/// Assemble one [`DesktopSnapshot`] from the three reply lines. Pure
/// (fixture-testable).
fn parse_snapshot(
    windows: &str,
    workspaces: &str,
    outputs: &str,
) -> Result<DesktopSnapshot, WindowError> {
    let windows = match decode_reply("", windows)? {
        WireResponse::Windows(windows) => windows,
        other => return Err(unexpected_reply("Windows", &other)),
    };
    let workspaces = match decode_reply("", workspaces)? {
        WireResponse::Workspaces(workspaces) => workspaces,
        other => return Err(unexpected_reply("Workspaces", &other)),
    };
    let outputs = match decode_reply("", outputs)? {
        WireResponse::Outputs(outputs) => outputs,
        other => return Err(unexpected_reply("Outputs", &other)),
    };
    Ok(build_snapshot(&windows, &workspaces, &outputs))
}

/// Pure snapshot assembly. Windows resolve their output and 1-based
/// desktop index through the workspace list (empty/`None` when the
/// workspace is unknown); `minimized`, `keep_above` and `fullscreen` are
/// hard `false` — niri has no minimize or keep-above, and its `Window`
/// struct exposes no fullscreen flag.
fn build_snapshot(
    windows: &[WireWindow],
    workspaces: &[WireWorkspace],
    outputs: &HashMap<String, WireOutput>,
) -> DesktopSnapshot {
    let ws_by_id: HashMap<u64, &WireWorkspace> = workspaces.iter().map(|ws| (ws.id, ws)).collect();
    let focused_ws = workspaces.iter().find(|ws| ws.is_focused);

    let mut infos: Vec<WindowInfo> = windows
        .iter()
        .map(|w| {
            let ws = w.workspace_id.and_then(|id| ws_by_id.get(&id).copied());
            WindowInfo {
                id: w.id.to_string(),
                title: w.title.clone().unwrap_or_default(),
                app_class: w.app_id.clone().unwrap_or_default(),
                pid: w
                    .pid
                    .and_then(|pid| u32::try_from(pid).ok())
                    .filter(|&pid| pid > 0),
                output: ws.and_then(|ws| ws.output.clone()).unwrap_or_default(),
                geometry: window_rect(&w.layout),
                minimized: false,
                active: w.is_focused,
                keep_above: false,
                desktop: ws.map(|ws| u32::from(ws.idx)),
                fullscreen: false,
            }
        })
        .collect();
    // niri exposes no stacking order: the focused window sorts first
    // (stable, so the rest keep reply order).
    infos.sort_by_key(|w| !w.active);

    // The output hosting the focused workspace is the active one.
    let focused_output = focused_ws.and_then(|ws| ws.output.as_deref());
    let mut outs: Vec<OutputInfo> = outputs
        .iter()
        .map(|(name, output)| OutputInfo {
            name: name.clone(),
            geometry: output
                .logical
                .as_ref()
                .map_or_else(Rect::default, |l| Rect {
                    x: l.x,
                    y: l.y,
                    w: dim(l.width),
                    h: dim(l.height),
                }),
            active: focused_output == Some(name.as_str()),
        })
        .collect();
    // The Outputs reply is a map: sort for a deterministic order.
    outs.sort_by(|a, b| a.name.cmp(&b.name));

    DesktopSnapshot {
        windows: infos,
        outputs: outs,
        // Workspaces are per-output on niri; count the focused output's.
        workspaces: focused_ws.map_or(0, |focused| {
            workspaces
                .iter()
                .filter(|ws| ws.output == focused.output)
                .count() as u32
        }),
        current_workspace: focused_ws.map_or(0, |ws| u32::from(ws.idx)),
    }
}

#[cfg(test)]
mod tests {
    use super::super::TileEdge;
    use super::*;

    const ID: u64 = 42;

    // ---- id validation -------------------------------------------------

    #[test]
    fn canonical_window_ids_parse() {
        assert_eq!(parse_window_id("1").unwrap(), 1);
        assert_eq!(parse_window_id("42").unwrap(), 42);
        assert_eq!(parse_window_id("0").unwrap(), 0);
        // u64::MAX is 20 digits — the ceiling.
        assert_eq!(parse_window_id("18446744073709551615").unwrap(), u64::MAX);
    }

    #[test]
    fn hostile_window_ids_are_rejected() {
        for id in [
            "",
            "-1",
            "+1",
            "1e5",
            "0x1f",
            "123456789012345678901", // 21 digits
            "18446744073709551616",  // 20 digits but > u64::MAX
            "1 ",                    // trailing space — no trimming
            " 1",
            "1\n",
            "1.0",
            "١٢٣", // non-ASCII digits
            "abc",
            "42;rm",
        ] {
            assert!(parse_window_id(id).is_err(), "{id:?} should be rejected");
        }
    }

    // ---- request encoding ------------------------------------------------

    #[test]
    fn query_requests_encode_as_bare_strings() {
        assert_eq!(encode_request(&Request::Windows).unwrap(), "\"Windows\"");
        assert_eq!(
            encode_request(&Request::Workspaces).unwrap(),
            "\"Workspaces\""
        );
        assert_eq!(encode_request(&Request::Outputs).unwrap(), "\"Outputs\"");
    }

    fn encoded(action: &WindowAction) -> Vec<String> {
        actions_for(ID, action)
            .unwrap()
            .into_iter()
            .map(|a| encode_request(&Request::Action(a)).unwrap())
            .collect()
    }

    #[test]
    fn action_table_encodes_the_documented_wire_shape() {
        let table: [(WindowAction, Vec<&str>); 10] = [
            (
                WindowAction::Focus,
                vec![r#"{"Action":{"FocusWindow":{"id":42}}}"#],
            ),
            (
                WindowAction::Close,
                vec![r#"{"Action":{"CloseWindow":{"id":42}}}"#],
            ),
            (
                WindowAction::ToggleFullscreen,
                vec![r#"{"Action":{"FullscreenWindow":{"id":42}}}"#],
            ),
            (
                WindowAction::Center { output: None },
                vec![r#"{"Action":{"CenterWindow":{"id":42}}}"#],
            ),
            (
                WindowAction::Center {
                    output: Some("DP-1".into()),
                },
                vec![
                    r#"{"Action":{"MoveWindowToMonitor":{"id":42,"output":"DP-1"}}}"#,
                    r#"{"Action":{"CenterWindow":{"id":42}}}"#,
                ],
            ),
            (
                WindowAction::MoveToOutput {
                    output: "HDMI-A-1".into(),
                },
                vec![r#"{"Action":{"MoveWindowToMonitor":{"id":42,"output":"HDMI-A-1"}}}"#],
            ),
            (
                WindowAction::MoveTo { x: -100, y: 200 },
                vec![
                    r#"{"Action":{"MoveFloatingWindow":{"id":42,"x":{"SetFixed":-100.0},"y":{"SetFixed":200.0}}}}"#,
                ],
            ),
            (
                WindowAction::Resize { w: 1280, h: 720 },
                vec![
                    r#"{"Action":{"SetWindowWidth":{"id":42,"change":{"SetFixed":1280}}}}"#,
                    r#"{"Action":{"SetWindowHeight":{"id":42,"change":{"SetFixed":720}}}}"#,
                ],
            ),
            (
                WindowAction::Float,
                vec![r#"{"Action":{"MoveWindowToFloating":{"id":42}}}"#],
            ),
            (
                WindowAction::MoveToWorkspace { index: 3 },
                vec![
                    r#"{"Action":{"MoveWindowToWorkspace":{"window_id":42,"reference":{"Index":3},"focus":false}}}"#,
                ],
            ),
        ];
        for (action, expected) in table {
            assert_eq!(encoded(&action), expected, "{action:?}");
        }
    }

    #[test]
    fn set_frame_is_move_then_width_then_height() {
        assert_eq!(
            encoded(&WindowAction::SetFrame {
                x: 40,
                y: -8,
                w: 900,
                h: 620
            }),
            vec![
                r#"{"Action":{"MoveFloatingWindow":{"id":42,"x":{"SetFixed":40.0},"y":{"SetFixed":-8.0}}}}"#,
                r#"{"Action":{"SetWindowWidth":{"id":42,"change":{"SetFixed":900}}}}"#,
                r#"{"Action":{"SetWindowHeight":{"id":42,"change":{"SetFixed":620}}}}"#,
            ]
        );
    }

    #[test]
    fn focus_workspace_encodes_and_indices_are_bounded() {
        let action = Action::FocusWorkspace {
            reference: WorkspaceReferenceArg::Index(workspace_index(3).unwrap()),
        };
        assert_eq!(
            encode_request(&Request::Action(action)).unwrap(),
            r#"{"Action":{"FocusWorkspace":{"reference":{"Index":3}}}}"#
        );
        assert_eq!(workspace_index(1).unwrap(), 1);
        assert_eq!(workspace_index(255).unwrap(), 255);
        // 0 (indices are 1-based) and anything beyond u8 are refused.
        assert!(workspace_index(0).is_err());
        assert!(workspace_index(256).is_err());
        assert!(actions_for(ID, &WindowAction::MoveToWorkspace { index: 0 }).is_err());
        assert!(actions_for(ID, &WindowAction::MoveToWorkspace { index: 300 }).is_err());
    }

    // ---- unsupported verbs + caps ----------------------------------------

    #[test]
    fn unsupported_actions_error_and_caps_exclude_them() {
        let unsupported = [
            WindowAction::ToggleMinimize,
            WindowAction::ToggleMaximize,
            WindowAction::ToggleKeepAbove,
            WindowAction::TogglePin,
            WindowAction::Opacity { percent: 50 },
            WindowAction::Tile {
                edge: TileEdge::Left,
            },
            WindowAction::Swap {
                other_id: "7".into(),
            },
        ];
        for action in unsupported {
            let err = actions_for(ID, &action).unwrap_err();
            assert!(
                matches!(&err, WindowError::Backend(msg) if msg.contains("does not support")),
                "{action:?} → {err}"
            );
        }
        let caps = NiriBackend {
            socket: PathBuf::from("/nonexistent"),
        }
        .caps();
        for missing in [
            WindowCaps::MINIMIZE,
            WindowCaps::MAXIMIZE,
            WindowCaps::KEEP_ABOVE,
            WindowCaps::TILE,
            WindowCaps::PIN,
            WindowCaps::OPACITY,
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
            WindowCaps::FULLSCREEN,
            WindowCaps::MOVE,
            WindowCaps::RESIZE,
            WindowCaps::MOVE_TO_OUTPUT,
            WindowCaps::WORKSPACES,
        ] {
            assert!(caps.contains(present), "{present:?} should be advertised");
        }
    }

    #[test]
    fn hostile_output_names_never_reach_an_action() {
        for output in ["DP 1", "DP-1;rm -rf", "", "déjà", "DP-1,evil", "DP/1"] {
            assert!(
                actions_for(
                    ID,
                    &WindowAction::MoveToOutput {
                        output: output.into()
                    }
                )
                .is_err(),
                "{output:?} should be rejected"
            );
            assert!(
                actions_for(
                    ID,
                    &WindowAction::Center {
                        output: Some(output.into())
                    }
                )
                .is_err(),
                "{output:?} should be rejected"
            );
        }
        // Dots and underscores are legitimate connector-name characters.
        for output in ["DP-1", "eDP_1.ext", "HDMI-A-1"] {
            assert!(
                actions_for(
                    ID,
                    &WindowAction::MoveToOutput {
                        output: output.into()
                    }
                )
                .is_ok(),
                "{output:?} should be accepted"
            );
        }
    }

    // ---- reply decoding --------------------------------------------------

    #[test]
    fn decode_reply_maps_the_taxonomy() {
        assert!(matches!(
            decode_reply("", r#"{"Ok":"Handled"}"#).unwrap(),
            WireResponse::Handled
        ));
        // Window-gone heuristic: "window" + a missing-ness phrase.
        for gone in [
            r#"{"Err":"Window with id 42 not found"}"#,
            r#"{"Err":"no such window"}"#,
            r#"{"Err":"window 42 does not exist"}"#,
        ] {
            let err = decode_reply("42", gone).unwrap_err();
            assert!(
                matches!(&err, WindowError::WindowGone(id) if id == "42"),
                "{gone} → {err}"
            );
        }
        // Not window-gone: no window mention, or no missing-ness phrase,
        // or a window-less request.
        for backend in [
            r#"{"Err":"Output DP-3 not found"}"#,
            r#"{"Err":"cannot move a tiled window"}"#,
        ] {
            let err = decode_reply("42", backend).unwrap_err();
            assert!(matches!(err, WindowError::Backend(_)), "{backend} → {err}");
        }
        let err = decode_reply("", r#"{"Err":"Window with id 42 not found"}"#).unwrap_err();
        assert!(matches!(err, WindowError::Backend(_)));
        // Garbage and empty replies are backend errors, never panics.
        assert!(decode_reply("42", "garbage").is_err());
        assert!(decode_reply("42", "").is_err());
        assert!(decode_reply("42", "  \n").is_err());
        // An unmodeled Ok variant fails decoding loudly.
        assert!(decode_reply("", r#"{"Ok":{"Version":"25.05"}}"#).is_err());
    }

    // ---- snapshot decoding -----------------------------------------------

    /// Reply lines hand-written from the docs.rs field lists (niri-ipc
    /// 26.4.0), with extra/unknown fields present to prove they are
    /// tolerated.
    const WINDOWS_REPLY: &str = r#"{"Ok":{"Windows":[
        {"id":1,"title":"kitty — dev","app_id":"kitty","pid":4321,"workspace_id":10,
         "is_focused":false,"is_floating":false,"is_urgent":false,"focus_timestamp":null,
         "layout":{"pos_in_scrolling_layout":[1,1],"tile_size":[1272.0,672.0],
                   "window_size":[1270,668],"tile_pos_in_workspace_view":[7.6,4.4],
                   "window_offset_in_tile":[1.0,2.0]}},
        {"id":2,"title":"Palette — Mozilla Firefox","app_id":"firefox","pid":999,
         "workspace_id":11,"is_focused":true,"is_floating":false,
         "layout":{"tile_size":[1920.0,1080.0],"window_size":[1920,1080],
                   "tile_pos_in_workspace_view":[0.0,0.0]}},
        {"id":3,"title":null,"app_id":null,"pid":-1,"workspace_id":null,
         "is_focused":false,"is_floating":true,
         "layout":{"tile_size":[640.0,360.0],"window_size":[640,360],
                   "tile_pos_in_workspace_view":null}},
        {"id":4,"pid":null,"workspace_id":99,"is_focused":false,
         "layout":{"tile_size":[1.0,1.0],"window_size":[10,10],
                   "tile_pos_in_workspace_view":[100.0,50.0]},
         "some_future_field":{"nested":true}}
    ]}}"#;

    const WORKSPACES_REPLY: &str = r#"{"Ok":{"Workspaces":[
        {"id":10,"idx":1,"name":null,"output":"DP-1","is_urgent":false,
         "is_active":false,"is_focused":false,"active_window_id":1},
        {"id":11,"idx":2,"name":"web","output":"DP-1","is_active":true,
         "is_focused":true,"active_window_id":2,"some_future_field":3},
        {"id":20,"idx":1,"output":"HDMI-A-1","is_active":true,"is_focused":false,
         "active_window_id":null}
    ]}}"#;

    const OUTPUTS_REPLY: &str = r#"{"Ok":{"Outputs":{
        "DP-1":{"name":"DP-1","make":"Dell","model":"U2723QE","serial":null,
                "physical_size":[600,340],
                "modes":[{"width":2560,"height":1440,"refresh_rate":144000,"is_preferred":true}],
                "current_mode":0,"is_custom_mode":false,"vrr_supported":false,
                "vrr_enabled":false,
                "logical":{"x":0,"y":0,"width":2560,"height":1440,"scale":1.0,
                           "transform":"normal"}},
        "HDMI-A-1":{"name":"HDMI-A-1","make":"LG","model":"X",
                    "logical":{"x":2560,"y":0,"width":1920,"height":1080,"scale":2.0,
                               "transform":"90"}},
        "eDP-1":{"name":"eDP-1","make":"BOE","model":"Y","logical":null}
    }}}"#;

    #[test]
    fn snapshot_fixture_decodes() {
        let snap = parse_snapshot(WINDOWS_REPLY, WORKSPACES_REPLY, OUTPUTS_REPLY).unwrap();

        // Focused window first; the rest keep reply order (no stacking
        // order on niri).
        let ids: Vec<&str> = snap.windows.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, vec!["2", "1", "3", "4"]);

        let firefox = &snap.windows[0];
        assert!(firefox.active);
        assert_eq!(firefox.title, "Palette — Mozilla Firefox");
        assert_eq!(firefox.app_class, "firefox");
        assert_eq!(firefox.pid, Some(999));
        assert_eq!(firefox.output, "DP-1"); // via workspace 11
        assert_eq!(firefox.desktop, Some(2)); // workspace 11's idx
        assert!(!firefox.fullscreen && !firefox.minimized && !firefox.keep_above);
        assert_eq!(
            firefox.geometry,
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080
            }
        );

        // Fractional tile positions round to the nearest logical pixel.
        let kitty = &snap.windows[1];
        assert!(!kitty.active);
        assert_eq!(kitty.desktop, Some(1));
        assert_eq!(kitty.output, "DP-1");
        assert_eq!(
            kitty.geometry,
            Rect {
                x: 8,
                y: 4,
                w: 1270,
                h: 668
            }
        );

        // No workspace, no view position, null title/app_id, pid -1:
        // empty strings, None pid/desktop. The view position is absent so
        // x/y are 0, but the real window size is still reported (niri
        // returns `null` positions even for plainly on-screen tiles).
        let floating = &snap.windows[2];
        assert_eq!(floating.title, "");
        assert_eq!(floating.app_class, "");
        assert_eq!(floating.pid, None);
        assert_eq!(floating.output, "");
        assert_eq!(floating.desktop, None);
        assert_eq!(
            floating.geometry,
            Rect {
                x: 0,
                y: 0,
                w: 640,
                h: 360
            }
        );

        // A workspace id with no matching workspace degrades the same way.
        let orphan = &snap.windows[3];
        assert_eq!(orphan.output, "");
        assert_eq!(orphan.desktop, None);
        assert_eq!(
            orphan.geometry,
            Rect {
                x: 100,
                y: 50,
                w: 10,
                h: 10
            }
        );

        // Outputs: sorted by name, logical geometry used as-is (already
        // logical pixels — no scale division), the focused workspace's
        // output is active, a disabled output reports a zero rect.
        let names: Vec<&str> = snap.outputs.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, vec!["DP-1", "HDMI-A-1", "eDP-1"]);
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
        assert!(!snap.outputs[1].active);
        assert_eq!(
            snap.outputs[1].geometry,
            Rect {
                x: 2560,
                y: 0,
                w: 1920,
                h: 1080
            }
        );
        assert_eq!(snap.outputs[2].geometry, Rect::default());

        // Workspaces are per-output: two on the focused DP-1; the
        // focused workspace's idx is current.
        assert_eq!(snap.workspaces, 2);
        assert_eq!(snap.current_workspace, 2);
    }

    #[test]
    fn snapshot_rejects_malformed_or_error_replies() {
        assert!(parse_snapshot("", WORKSPACES_REPLY, OUTPUTS_REPLY).is_err());
        assert!(parse_snapshot("null", WORKSPACES_REPLY, OUTPUTS_REPLY).is_err());
        let err =
            parse_snapshot(r#"{"Err":"whoops"}"#, WORKSPACES_REPLY, OUTPUTS_REPLY).unwrap_err();
        assert!(
            matches!(&err, WindowError::Backend(msg) if msg.contains("whoops")),
            "{err}"
        );
        // A reply of the wrong variant is an error, not a mis-decode.
        assert!(parse_snapshot(r#"{"Ok":"Handled"}"#, WORKSPACES_REPLY, OUTPUTS_REPLY).is_err());
        assert!(parse_snapshot(WORKSPACES_REPLY, WORKSPACES_REPLY, OUTPUTS_REPLY).is_err());
        // Valid but empty desktop decodes to an empty snapshot.
        let snap = parse_snapshot(
            r#"{"Ok":{"Windows":[]}}"#,
            r#"{"Ok":{"Workspaces":[]}}"#,
            r#"{"Ok":{"Outputs":{}}}"#,
        )
        .unwrap();
        assert!(snap.windows.is_empty() && snap.outputs.is_empty());
        assert_eq!(snap.workspaces, 0);
        assert_eq!(snap.current_workspace, 0);
    }

    // ---- live smoke test ---------------------------------------------------

    /// Read-only live check against a running niri session; never
    /// mutates pre-existing windows. Run with:
    /// `cargo test -p palette-platform windows::niri -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "requires a running niri session (NIRI_SOCKET)"]
    async fn live_snapshot_smoke() {
        let backend = NiriBackend::new().expect("NIRI_SOCKET must point at a running niri");
        let snap = backend.snapshot().await.expect("snapshot");
        println!("{snap:#?}");
        assert!(
            snap.workspaces > 0,
            "a live niri session always has at least one workspace"
        );
    }

    // ---- live mutation test (scratch nested session only) -----------------

    /// Compositor commits are not synchronous with the IPC reply; give
    /// each mutation a moment before re-snapshotting.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    async fn find_by_id(backend: &NiriBackend, id: &str) -> Option<WindowInfo> {
        backend
            .snapshot()
            .await
            .expect("snapshot")
            .windows
            .into_iter()
            .find(|w| w.id == id)
    }

    /// Live mutation drill against a *scratch nested* niri session (the
    /// orchestrated phase launches one; never point this at a real
    /// session — it moves, resizes and closes the test window). Only a
    /// window we spawned (kitty/alacritty) is ever touched; skips
    /// gracefully when none is present.
    #[tokio::test]
    #[ignore = "requires a scratch nested niri session (NIRI_SOCKET); mutates windows"]
    async fn niri_live_mutation() {
        let backend = NiriBackend::new().expect("NIRI_SOCKET must point at a running niri");

        let snap = backend.snapshot().await.expect("snapshot");
        let Some(target) = snap
            .windows
            .iter()
            .find(|w| matches!(w.app_class.as_str(), "kitty" | "Alacritty" | "alacritty"))
            .cloned()
        else {
            println!(
                "SKIP: no kitty/alacritty test window in this session — spawn one first \
                 (windows seen: {:?})",
                snap.windows
                    .iter()
                    .map(|w| w.app_class.as_str())
                    .collect::<Vec<_>>()
            );
            return;
        };
        let id = target.id.clone();
        println!("target window {id}: {target:?}");

        // Focus.
        backend.act(&id, WindowAction::Focus).await.expect("Focus");
        settle().await;
        let win = find_by_id(&backend, &id).await.expect("window after Focus");
        assert!(win.active, "window should be focused");

        // ToggleFullscreen there and back. niri reports no fullscreen
        // flag, so verify via the frame: a fullscreen tile spans the
        // whole output while a default tile does not (gaps + column
        // width), so the geometry must change.
        let before = win.geometry;
        backend
            .act(&id, WindowAction::ToggleFullscreen)
            .await
            .expect("ToggleFullscreen");
        settle().await;
        let fullscreen = find_by_id(&backend, &id)
            .await
            .expect("window after fullscreen")
            .geometry;
        println!("fullscreen geometry: {before:?} -> {fullscreen:?}");
        assert_ne!(fullscreen, before, "fullscreen should change the frame");
        backend
            .act(&id, WindowAction::ToggleFullscreen)
            .await
            .expect("ToggleFullscreen back");
        settle().await;

        // Float, then a floating move. `MoveFloatingWindow` only affects
        // floating windows, so the position check doubles as the
        // is-floating check ([`WindowInfo`] has no floating field).
        backend.act(&id, WindowAction::Float).await.expect("Float");
        settle().await;
        backend
            .act(&id, WindowAction::MoveTo { x: 30, y: 40 })
            .await
            .expect("MoveTo");
        settle().await;
        let moved = find_by_id(&backend, &id)
            .await
            .expect("window after MoveTo")
            .geometry;
        println!("geometry after MoveTo(30, 40): {moved:?}");
        assert!(
            (moved.x - 30).abs() <= 8 && (moved.y - 40).abs() <= 8,
            "floating window should sit near (30, 40): {moved:?}"
        );

        // Resize — terminals may round to cell increments, hence the
        // tolerance.
        backend
            .act(&id, WindowAction::Resize { w: 700, h: 500 })
            .await
            .expect("Resize");
        settle().await;
        let resized = find_by_id(&backend, &id)
            .await
            .expect("window after Resize")
            .geometry;
        println!("geometry after Resize(700x500): {resized:?}");
        assert!(
            (resized.w - 700).abs() <= 64 && (resized.h - 500).abs() <= 64,
            "window should be near 700x500: {resized:?}"
        );

        // switch_workspace FIRST, while the window still occupies its
        // workspace. niri keeps a trailing empty workspace, so index 2
        // always exists; focusing it must not move the window. (This has
        // to precede MoveToWorkspace: niri garbage-collects an emptied
        // non-trailing workspace and renumbers the rest, so moving the
        // sole window off workspace 1 would shift indices out from under
        // an exact-index assertion — verified live against niri 26.04.)
        backend.switch_workspace(2).await.expect("switch_workspace");
        settle().await;
        let snap = backend.snapshot().await.expect("snapshot");
        assert_eq!(snap.current_workspace, 2, "workspace 2 should be current");
        assert!(
            find_by_id(&backend, &id)
                .await
                .is_some_and(|w| w.desktop == Some(1)),
            "focusing an empty workspace must not move the window off workspace 1"
        );
        backend
            .switch_workspace(1)
            .await
            .expect("switch_workspace back");
        settle().await;

        // MoveToWorkspace probes the explicit `focus: false` wire shape.
        // Last window op before Close: relocating the sole window empties
        // (and GCs) its old workspace, so we assert only the relocation.
        backend
            .act(&id, WindowAction::MoveToWorkspace { index: 2 })
            .await
            .expect("MoveToWorkspace");
        settle().await;
        let win = find_by_id(&backend, &id)
            .await
            .expect("window after MoveToWorkspace");
        assert_eq!(win.desktop, Some(2), "window should be on workspace 2");

        // Bogus-id probe: print the raw reply so the window-gone
        // heuristic can be checked against niri's real phrasing.
        let bogus = Action::FocusWindow { id: 999_999_999 };
        let raw = backend
            .request_line(&encode_request(&Request::Action(bogus)).unwrap())
            .await
            .expect("bogus-id round trip");
        println!("raw reply for bogus id 999999999: {}", raw.trim());
        match decode_reply("999999999", &raw) {
            Ok(response) => println!(
                "niri accepted the bogus-id action ({response:?}) — actions on missing \
                 windows are silently ignored, so WindowGone never fires from actions"
            ),
            Err(err) => {
                println!("classified as: {err:?}");
                assert!(
                    matches!(&err, WindowError::WindowGone(id) if id == "999999999"),
                    "the window-gone heuristic misclassified niri's error: {err:?}"
                );
            }
        }

        // Close, and verify the window is gone.
        backend.act(&id, WindowAction::Close).await.expect("Close");
        settle().await;
        assert!(
            find_by_id(&backend, &id).await.is_none(),
            "window should be gone after Close"
        );
    }
}
