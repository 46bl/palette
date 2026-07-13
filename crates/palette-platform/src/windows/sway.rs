//! sway backend: hand-rolled i3-IPC over the compositor's UNIX socket.
//!
//! sway serves the i3 IPC protocol on the socket named by `$SWAYSOCK`.
//! Every message is framed as `b"i3-ipc"` + payload length + message
//! type (both u32; the protocol says "native byte order", which is
//! little-endian on every target palette supports — encoded explicitly
//! as LE here) + JSON payload. Replies use the same framing. One
//! connection per request keeps the client stateless, mirroring the
//! Hyprland backend; reply bodies are bounded to [`MAX_REPLY_LEN`] so a
//! pathological GET_TREE cannot balloon memory. The swayipc crates are
//! deliberately not used: they would drag a second async reactor in
//! beside tokio and take the framing out of our control.
//!
//! Wire facts verified against sway-ipc(7) and sway(5):
//!
//! - RUN_COMMAND (0) answers a JSON array with one `{success, error?}`
//!   entry per (comma-chained) command.
//! - GET_TREE (4) returns the container tree; view nodes are the ones
//!   with a non-null `app_id` (Wayland) or a `window_properties` object
//!   (Xwayland).
//! - GET_OUTPUTS (3) rects are already in logical layout coordinates,
//!   so no scale/transform math is needed (unlike the Hyprland backend).
//! - GET_WORKSPACES (1) excludes the `__i3_scratch` scratchpad
//!   workspace.
//! - Comma-separated commands share one criteria prefix; a semicolon
//!   would reset it, so [`WindowAction::SetFrame`] chains with a comma.
//!
//! Model choices, chosen honest-over-wrong:
//!
//! - Scratchpad windows are listed with `minimized = false` and output
//!   `"__i3"` (sway parents the scratchpad under that phantom output).
//!   Scratchpad is not minimization in our model, and palette does not
//!   manage it — hiding those windows would make them unreachable.
//! - `desktop` is the workspace `num` when positive. Named workspaces
//!   (`num` is −1 or absent) and the scratchpad map to `None`, which our
//!   model reads as "shown on all desktops" — an accepted ambiguity
//!   rather than inventing indices for names. Sticky windows also report
//!   `None`, where that reading is exactly right.
//! - Window order is the focused window first, then tree (reply) order.
//!   True MRU needs walking the per-container `focus` arrays across the
//!   whole tree; not worth it when the provider only relies on the
//!   active window sorting first.
//! - [`WindowAction::MoveTo`] and `SetFrame` use `move absolute
//!   position`: our `Rect` contract is compositor-global logical pixels
//!   (layout apply feeds `SetFrame` coordinates captured from
//!   snapshots), and the non-absolute form is workspace-relative, which
//!   would misplace windows on multi-monitor. `Center` keeps the plain
//!   `move position center`. All position moves are honored for
//!   floating containers only — for a tiled window sway's own error is
//!   surfaced (and a tiled window honors only the `resize` half of
//!   `SetFrame`).
//! - Minimize, maximize, keep-above and edge tiling do not exist in
//!   sway; those verbs return [`WindowError::Backend`] instead of
//!   silently doing nothing (defense in depth — the provider also
//!   caps-gates the rows, but a direct or stale call still errors).
//!
//! Window ids are container ids: the tree's `id` field (a u64) in
//! decimal. [`parse_con_id`] is the injection choke point mirroring
//! `hyprland::parse_window_address`: nothing that fails it reaches a
//! command string, and the re-formatted integer — never the raw input —
//! is what lands in a `[con_id=N]` criteria block. Output names are
//! restricted to `[A-Za-z0-9._-]` (connector names like `DP-1`;
//! make/model/serial output aliases contain spaces and are unsupported).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use super::{
    DesktopSnapshot, OutputInfo, Rect, WindowAction, WindowBackend, WindowCaps, WindowError,
    WindowInfo,
};

/// How long one socket round trip may take before the request times out.
const REQUEST_TIMEOUT: Duration = Duration::from_millis(800);

/// The i3-IPC frame magic; every request and reply starts with it.
const IPC_MAGIC: &[u8; 6] = b"i3-ipc";

/// Frame header: magic + u32 payload length + u32 message type.
const HEADER_LEN: usize = IPC_MAGIC.len() + 4 + 4;

/// Upper bound on an accepted reply body. GET_TREE grows with the number
/// of windows but a well-behaved session stays in the kilobytes; 16 MiB
/// is generous headroom while still refusing an absurd length prefix.
const MAX_REPLY_LEN: u32 = 16 * 1024 * 1024;

// i3-IPC message types (sway-ipc(7)); the reply echoes the request type.
const RUN_COMMAND: u32 = 0;
const GET_WORKSPACES: u32 = 1;
const GET_OUTPUTS: u32 = 3;
const GET_TREE: u32 = 4;

/// Detect a running sway session and construct the backend: `$SWAYSOCK`
/// set, non-empty, and pointing at an existing path.
pub(super) fn detect() -> Option<Arc<dyn WindowBackend>> {
    if std::env::var_os("SWAYSOCK").is_none_or(|sock| sock.is_empty()) {
        tracing::info!("SWAYSOCK not set; skipping the sway backend");
        return None;
    }
    match SwayBackend::new() {
        Ok(backend) => {
            tracing::debug!("window control: using the sway IPC backend");
            Some(Arc::new(backend))
        }
        Err(err) => {
            tracing::info!(%err, "SWAYSOCK present but the sway backend failed to initialize");
            None
        }
    }
}

pub struct SwayBackend {
    socket: PathBuf,
}

impl SwayBackend {
    /// Resolve the IPC socket from `$SWAYSOCK`. Fails with
    /// [`WindowError::Unavailable`] when the variable is unset, empty,
    /// or names a path that does not exist — the caller treats that as
    /// "no sway here", not as a hard error.
    pub fn new() -> Result<Self, WindowError> {
        let socket = std::env::var_os("SWAYSOCK")
            .filter(|sock| !sock.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| WindowError::Unavailable("SWAYSOCK unset or empty".into()))?;
        if !socket.exists() {
            return Err(WindowError::Unavailable(format!(
                "SWAYSOCK points at {}, which does not exist",
                socket.display()
            )));
        }
        tracing::debug!(socket = %socket.display(), "sway IPC socket found");
        Ok(Self { socket })
    }

    /// One framed request → framed reply round trip (one connection per
    /// request). The reply's message type must echo the request's — we
    /// never SUBSCRIBE, so no event frame can legitimately interleave.
    async fn request(&self, msg_type: u32, payload: &str) -> Result<String, WindowError> {
        let io = async {
            let mut stream = UnixStream::connect(&self.socket).await.map_err(|err| {
                WindowError::Unavailable(format!("connect {}: {err}", self.socket.display()))
            })?;
            stream
                .write_all(&encode_frame(msg_type, payload.as_bytes()))
                .await
                .map_err(|err| WindowError::Backend(format!("write request: {err}")))?;
            let mut header = [0u8; HEADER_LEN];
            stream
                .read_exact(&mut header)
                .await
                .map_err(|err| WindowError::Backend(format!("read reply header: {err}")))?;
            let (reply_type, len) = decode_frame_header(&header)?;
            if reply_type != msg_type {
                return Err(WindowError::Backend(format!(
                    "sway answered message type {msg_type} with type {reply_type}"
                )));
            }
            let mut body = vec![0u8; len as usize];
            stream
                .read_exact(&mut body)
                .await
                .map_err(|err| WindowError::Backend(format!("read reply body: {err}")))?;
            String::from_utf8(body)
                .map_err(|err| WindowError::Backend(format!("non-UTF-8 reply from sway: {err}")))
        };
        tokio::time::timeout(REQUEST_TIMEOUT, io)
            .await
            .map_err(|_| WindowError::Timeout)?
    }

    /// Run one command string; `window_id` is only used to classify a
    /// window-vanished reply (empty for window-less commands).
    async fn run_command(&self, window_id: &str, cmd: &str) -> Result<(), WindowError> {
        let reply = self.request(RUN_COMMAND, cmd).await?;
        classify_command_reply(window_id, cmd, &reply)
    }
}

#[async_trait::async_trait]
impl WindowBackend for SwayBackend {
    fn id(&self) -> &'static str {
        "sway"
    }

    fn caps(&self) -> WindowCaps {
        // Deliberately excluded: MINIMIZE and KEEP_ABOVE (no such state
        // in sway), MAXIMIZE (fullscreen is the closest and is its own
        // verb), TILE (sway's tiling layout owns placement).
        WindowCaps::LIST
            | WindowCaps::FOCUS
            | WindowCaps::CLOSE
            | WindowCaps::FULLSCREEN
            | WindowCaps::MOVE
            | WindowCaps::RESIZE
            | WindowCaps::MOVE_TO_OUTPUT
            | WindowCaps::WORKSPACES
            | WindowCaps::PIN
            | WindowCaps::OPACITY
            | WindowCaps::SWAP
    }

    async fn snapshot(&self) -> Result<DesktopSnapshot, WindowError> {
        let tree = self.request(GET_TREE, "").await?;
        let outputs = self.request(GET_OUTPUTS, "").await?;
        let workspaces = self.request(GET_WORKSPACES, "").await?;
        parse_snapshot(&tree, &outputs, &workspaces)
    }

    async fn act(&self, window_id: &str, action: WindowAction) -> Result<(), WindowError> {
        for cmd in commands_for(window_id, &action)? {
            self.run_command(window_id, &cmd).await?;
        }
        Ok(())
    }

    async fn switch_workspace(&self, index: u32) -> Result<(), WindowError> {
        if index == 0 {
            return Err(WindowError::Backend("workspace indices are 1-based".into()));
        }
        self.run_command("", &format!("workspace number {index}"))
            .await
    }
}

// ---- framing -----------------------------------------------------------

/// Encode one i3-IPC frame: magic + LE length + LE type + payload. Pure,
/// so the wire layout unit-tests without a socket.
fn encode_frame(msg_type: u32, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).expect("IPC payloads are far below 4 GiB");
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
    frame.extend_from_slice(IPC_MAGIC);
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(&msg_type.to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// Decode a reply frame header into `(message type, payload length)`.
/// Rejects a wrong magic (not a sway socket / protocol desync) and any
/// length above [`MAX_REPLY_LEN`] before a single body byte is read.
fn decode_frame_header(header: &[u8; HEADER_LEN]) -> Result<(u32, u32), WindowError> {
    if &header[..IPC_MAGIC.len()] != IPC_MAGIC {
        return Err(WindowError::Backend(
            "reply lacks the i3-ipc magic — not a sway IPC socket?".into(),
        ));
    }
    let len = u32::from_le_bytes(header[6..10].try_into().expect("4-byte slice"));
    let msg_type = u32::from_le_bytes(header[10..14].try_into().expect("4-byte slice"));
    if len > MAX_REPLY_LEN {
        return Err(WindowError::Backend(format!(
            "sway reply claims {len} bytes, over the {MAX_REPLY_LEN}-byte bound"
        )));
    }
    Ok((msg_type, len))
}

// ---- command construction ----------------------------------------------

/// Parse a window id into a container id. This is the injection choke
/// point for ids (the analog of Hyprland's address parse): exactly 1–20
/// ASCII digits that parse as a u64 — the shape GET_TREE emits — and
/// nothing else. No trimming: a stray space is hostile, not sloppy.
pub(super) fn parse_con_id(raw: &str) -> Result<u64, WindowError> {
    let plausible = !raw.is_empty() && raw.len() <= 20 && raw.bytes().all(|b| b.is_ascii_digit());
    if !plausible {
        return Err(WindowError::Backend(format!("invalid window id {raw:?}")));
    }
    // 20 digits can still overflow u64 (max 18446744073709551615).
    raw.parse::<u64>()
        .map_err(|_| WindowError::Backend(format!("invalid window id {raw:?}")))
}

/// Output connector charset: `^[A-Za-z0-9._-]+$` (e.g. `DP-1`, `eDP-1`,
/// DP-MST names with dots). sway also accepts "make model serial"
/// aliases, but those contain spaces and are deliberately unsupported —
/// no free-form string may enter a command.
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

/// Map one [`WindowAction`] onto the RUN_COMMAND payload sequence that
/// implements it (each element is one round trip). Pure — the whole
/// table unit-tests without a socket. The window id is re-validated
/// here, and the canonical parsed integer is what gets embedded; the
/// only other interpolated values are typed integers and allowlisted
/// output names.
pub(super) fn commands_for(
    window_id: &str,
    action: &WindowAction,
) -> Result<Vec<String>, WindowError> {
    let id = parse_con_id(window_id)?;
    let target = format!("[con_id={id}]");
    Ok(match action {
        WindowAction::Focus => vec![format!("{target} focus")],
        WindowAction::Close => vec![format!("{target} kill")],
        WindowAction::ToggleMinimize => {
            return Err(WindowError::Backend(
                "sway does not support minimize".into(),
            ));
        }
        WindowAction::ToggleMaximize => {
            return Err(WindowError::Backend(
                "sway does not support maximize".into(),
            ));
        }
        WindowAction::ToggleFullscreen => vec![format!("{target} fullscreen toggle")],
        // `move position center` centers on the window's current output;
        // centering on another output is two round trips (move first, so
        // the second command centers within the new output).
        WindowAction::Center { output: None } => vec![format!("{target} move position center")],
        WindowAction::Center {
            output: Some(output),
        } => {
            validate_output_name(output)?;
            vec![
                format!("{target} move to output {output}"),
                format!("{target} move position center"),
            ]
        }
        WindowAction::MoveToOutput { output } => {
            validate_output_name(output)?;
            vec![format!("{target} move to output {output}")]
        }
        // `absolute` = compositor-global coordinates, matching the Rect
        // contract (the plain form is workspace-relative). Floating-only
        // in sway; a tiled window surfaces sway's error.
        WindowAction::MoveTo { x, y } => {
            vec![format!("{target} move absolute position {x} px {y} px")]
        }
        WindowAction::Resize { w, h } => {
            vec![format!("{target} resize set width {w} px height {h} px")]
        }
        WindowAction::ToggleKeepAbove => {
            return Err(WindowError::Backend(
                "sway does not support keep-above".into(),
            ));
        }
        WindowAction::Tile { .. } => {
            return Err(WindowError::Backend(
                "sway does not support edge tiling — the tiling layout owns placement".into(),
            ));
        }
        // Our Float semantic is "make it a floating frame".
        WindowAction::Float => vec![format!("{target} floating enable")],
        WindowAction::TogglePin => vec![format!("{target} sticky toggle")],
        WindowAction::Opacity { percent } => {
            // The provider pre-bounds percent to 10–100; clamp anyway so
            // this backend can never format an invisible-window opacity.
            let percent = (*percent).clamp(10, 100);
            let alpha = f64::from(percent) / 100.0;
            vec![format!("{target} opacity set {alpha:.2}")]
        }
        // `absolute` for the same reason as MoveTo. The comma chains the
        // second command under the same criteria (a semicolon would
        // reset them). Resize FIRST, then move: `resize set` resizes
        // about the window's center (shifting its top-left), so the move
        // must come last to fix the final position — verified live
        // against sway 1.12. Tiled windows only honor the resize half;
        // floating windows honor both.
        WindowAction::SetFrame { x, y, w, h } => vec![format!(
            "{target} resize set width {w} px height {h} px, move absolute position {x} px {y} px"
        )],
        WindowAction::Swap { other_id } => {
            // The other window's id passes the same choke point.
            let other = parse_con_id(other_id)?;
            vec![format!("{target} swap container with con_id {other}")]
        }
        WindowAction::MoveToWorkspace { index } => {
            if *index == 0 {
                return Err(WindowError::Backend("workspace indices are 1-based".into()));
            }
            vec![format!("{target} move to workspace number {index}")]
        }
    })
}

/// One entry of a RUN_COMMAND reply array (one per chained command).
#[derive(serde::Deserialize)]
struct CommandStatus {
    success: bool,
    #[serde(default)]
    error: Option<String>,
}

/// Map a RUN_COMMAND reply onto the error taxonomy. Every entry must
/// report success. sway has no structured "no such window" error, so the
/// gone-window mapping is a heuristic on the error text: criteria that
/// match nothing produce messages mentioning the criteria or "no
/// matching" containers. Anything unrecognized stays a plain backend
/// error, the safe default.
fn classify_command_reply(window_id: &str, cmd: &str, reply: &str) -> Result<(), WindowError> {
    let statuses: Vec<CommandStatus> = serde_json::from_str(reply)
        .map_err(|err| WindowError::Backend(format!("bad RUN_COMMAND reply from sway: {err}")))?;
    if statuses.is_empty() {
        return Err(WindowError::Backend(format!(
            "sway returned no status for '{cmd}'"
        )));
    }
    for status in &statuses {
        if status.success {
            continue;
        }
        let error = status.error.as_deref().unwrap_or("unknown error");
        let lower = error.to_ascii_lowercase();
        if !window_id.is_empty() && (lower.contains("criteria") || lower.contains("no matching")) {
            return Err(WindowError::WindowGone(window_id.to_string()));
        }
        return Err(WindowError::Backend(format!(
            "sway command '{cmd}' failed: {error}"
        )));
    }
    Ok(())
}

// ---- snapshot decoding ---------------------------------------------------

#[derive(Default, serde::Deserialize)]
struct WireRect {
    #[serde(default)]
    x: i64,
    #[serde(default)]
    y: i64,
    #[serde(default)]
    width: i64,
    #[serde(default)]
    height: i64,
}

impl WireRect {
    fn to_rect(&self) -> Rect {
        Rect {
            x: coord(self.x),
            y: coord(self.y),
            w: coord(self.width),
            h: coord(self.height),
        }
    }
}

fn coord(v: i64) -> i32 {
    i32::try_from(v).unwrap_or(0)
}

/// Xwayland metadata; presence of the object (even with a null class)
/// marks the node as a view.
#[derive(serde::Deserialize)]
struct WireWindowProperties {
    #[serde(default)]
    class: Option<String>,
}

/// One GET_TREE node. The same struct decodes every node type; only the
/// fields relevant to a level are populated there (`num` on workspaces,
/// `app_id`/`window_properties`/`pid` on views, …).
#[derive(serde::Deserialize)]
struct WireNode {
    id: u64,
    #[serde(default, rename = "type")]
    node_type: String,
    #[serde(default)]
    name: Option<String>,
    /// Workspace ordinal; −1 (or absent) on named workspaces and the
    /// scratchpad.
    #[serde(default)]
    num: Option<i64>,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    window_properties: Option<WireWindowProperties>,
    #[serde(default)]
    pid: Option<i64>,
    /// The window's content area (excludes the title bar).
    #[serde(default)]
    rect: WireRect,
    /// The decoration (title bar) rectangle. Its `height` is the title-bar
    /// thickness sitting *above* `rect`; 0 when the window is undecorated.
    #[serde(default)]
    deco_rect: WireRect,
    #[serde(default)]
    focused: bool,
    #[serde(default)]
    sticky: bool,
    /// 0 none, 1 fullscreen on its output, 2 global fullscreen.
    #[serde(default)]
    fullscreen_mode: u8,
    #[serde(default)]
    nodes: Vec<WireNode>,
    #[serde(default)]
    floating_nodes: Vec<WireNode>,
}

impl WireNode {
    /// A node is a window (view) when `app_id` is a non-null string
    /// (Wayland) or `window_properties` is present (Xwayland). Layout
    /// containers have neither.
    fn is_window(&self) -> bool {
        self.app_id.is_some() || self.window_properties.is_some()
    }

    /// The window's *frame* rectangle: its content `rect` grown upward by
    /// the title-bar height. sway's `rect` reports only the content, but
    /// `move absolute position` and `resize set` operate on the whole
    /// decorated frame — so reporting the frame keeps a snapshot →
    /// `SetFrame` → snapshot round trip stable (used by saved layouts).
    /// Verified live against sway 1.12 (title bar = 27 px).
    fn frame_rect(&self) -> Rect {
        let deco_h = self.deco_rect.height.max(0);
        Rect {
            x: coord(self.rect.x),
            y: coord(self.rect.y - deco_h),
            w: coord(self.rect.width),
            h: coord(self.rect.height + deco_h),
        }
    }
}

/// DFS over `nodes` and `floating_nodes`, tracking the nearest ancestor
/// output name and workspace `num` so each view knows where it lives.
/// Scratchpad views (workspace `__i3_scratch` under the phantom output
/// `__i3`) are included: scratchpad is not minimization in our model,
/// and hiding them would make them unreachable from the picker.
fn collect_windows(
    node: &WireNode,
    output: Option<&str>,
    workspace_num: Option<i64>,
    out: &mut Vec<WindowInfo>,
) {
    let output = if node.node_type == "output" {
        node.name.as_deref().or(output)
    } else {
        output
    };
    let workspace_num = if node.node_type == "workspace" {
        node.num
    } else {
        workspace_num
    };
    if node.is_window() {
        out.push(WindowInfo {
            id: node.id.to_string(),
            title: node.name.clone().unwrap_or_default(),
            app_class: node
                .app_id
                .clone()
                .or_else(|| {
                    node.window_properties
                        .as_ref()
                        .and_then(|props| props.class.clone())
                })
                .unwrap_or_default(),
            pid: node
                .pid
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|&pid| pid > 0),
            output: output.unwrap_or_default().to_string(),
            geometry: node.frame_rect(),
            // sway has no minimize and no keep-above.
            minimized: false,
            active: node.focused,
            keep_above: false,
            // Sticky = shown on all workspaces. Named workspaces (num
            // −1) also map to None — the documented ambiguity.
            desktop: if node.sticky {
                None
            } else {
                workspace_num
                    .and_then(|num| u32::try_from(num).ok())
                    .filter(|&num| num > 0)
            },
            fullscreen: node.fullscreen_mode != 0,
        });
    }
    for child in node.nodes.iter().chain(node.floating_nodes.iter()) {
        collect_windows(child, output, workspace_num, out);
    }
}

#[derive(serde::Deserialize)]
struct WireOutput {
    name: String,
    /// Layout rect — already logical coordinates, no scale math needed.
    #[serde(default)]
    rect: WireRect,
    #[serde(default)]
    focused: bool,
}

#[derive(serde::Deserialize)]
struct WireWorkspace {
    /// −1 for named workspaces (the scratchpad never appears here).
    #[serde(default = "default_workspace_num")]
    num: i64,
    #[serde(default)]
    focused: bool,
}

fn default_workspace_num() -> i64 {
    -1
}

/// Assemble one [`DesktopSnapshot`] from the three query payloads. Pure
/// (fixture-testable). Window order is the focused window first, then
/// tree order — full MRU would need focus-array walking.
fn parse_snapshot(
    tree: &str,
    outputs: &str,
    workspaces: &str,
) -> Result<DesktopSnapshot, WindowError> {
    let root: WireNode = serde_json::from_str(tree)
        .map_err(|err| WindowError::Backend(format!("bad tree JSON from sway: {err}")))?;
    let outputs: Vec<WireOutput> = serde_json::from_str(outputs)
        .map_err(|err| WindowError::Backend(format!("bad outputs JSON from sway: {err}")))?;
    let workspaces: Vec<WireWorkspace> = serde_json::from_str(workspaces)
        .map_err(|err| WindowError::Backend(format!("bad workspaces JSON from sway: {err}")))?;

    let mut windows = Vec::new();
    collect_windows(&root, None, None, &mut windows);
    if let Some(pos) = windows.iter().position(|w| w.active)
        && pos > 0
    {
        let focused = windows.remove(pos);
        windows.insert(0, focused);
    }

    let outputs = outputs
        .iter()
        .map(|o| OutputInfo {
            name: o.name.clone(),
            geometry: o.rect.to_rect(),
            active: o.focused,
        })
        .collect();

    let current_workspace = workspaces
        .iter()
        .find(|ws| ws.focused)
        .and_then(|ws| u32::try_from(ws.num).ok())
        .filter(|&num| num > 0)
        .unwrap_or(0);

    Ok(DesktopSnapshot {
        windows,
        outputs,
        workspaces: workspaces.len() as u32,
        current_workspace,
    })
}

#[cfg(test)]
mod tests {
    use super::super::TileEdge;
    use super::*;

    const ID: &str = "42";

    // ---- framing ---------------------------------------------------------

    #[test]
    fn frame_encoding_matches_the_documented_example() {
        // sway-ipc(7)'s hexdump of RUN_COMMAND "exit":
        // 69 33 2d 69 70 63 04 00 00 00 00 00 00 00 65 78 69 74
        assert_eq!(
            encode_frame(RUN_COMMAND, b"exit").as_slice(),
            b"i3-ipc\x04\x00\x00\x00\x00\x00\x00\x00exit"
        );
    }

    #[test]
    fn frame_header_round_trips() {
        for (msg_type, payload) in [
            (RUN_COMMAND, "[con_id=42] focus"),
            (GET_WORKSPACES, ""),
            (GET_OUTPUTS, ""),
            (GET_TREE, ""),
        ] {
            let frame = encode_frame(msg_type, payload.as_bytes());
            assert_eq!(frame.len(), HEADER_LEN + payload.len());
            assert_eq!(&frame[HEADER_LEN..], payload.as_bytes());
            let header: [u8; HEADER_LEN] = frame[..HEADER_LEN].try_into().unwrap();
            assert_eq!(
                decode_frame_header(&header).unwrap(),
                (msg_type, payload.len() as u32)
            );
        }
    }

    #[test]
    fn frame_header_rejects_bad_magic() {
        let mut header = [0u8; HEADER_LEN];
        header[..6].copy_from_slice(b"x3-ipc");
        assert!(decode_frame_header(&header).is_err());
        // An all-zero header is not a frame either.
        assert!(decode_frame_header(&[0u8; HEADER_LEN]).is_err());
    }

    #[test]
    fn frame_header_bounds_the_reply_length() {
        let mut header = [0u8; HEADER_LEN];
        header[..6].copy_from_slice(IPC_MAGIC);
        header[6..10].copy_from_slice(&(MAX_REPLY_LEN + 1).to_le_bytes());
        assert!(decode_frame_header(&header).is_err());
        // Exactly at the bound is still accepted.
        header[6..10].copy_from_slice(&MAX_REPLY_LEN.to_le_bytes());
        assert_eq!(
            decode_frame_header(&header).unwrap(),
            (RUN_COMMAND, MAX_REPLY_LEN)
        );
    }

    // ---- id validation -----------------------------------------------------

    #[test]
    fn canonical_con_ids_parse() {
        assert_eq!(parse_con_id("1").unwrap(), 1);
        assert_eq!(parse_con_id("42").unwrap(), 42);
        // 20 digits at the u64 ceiling.
        assert_eq!(parse_con_id("18446744073709551615").unwrap(), u64::MAX);
        // Leading zeros parse; the canonical integer is what gets
        // embedded, so "007" can only ever reach a command as "7".
        assert_eq!(parse_con_id("007").unwrap(), 7);
    }

    #[test]
    fn hostile_con_ids_are_rejected() {
        for id in [
            "",
            "-1",
            "1e5",
            "0x1f",
            "111111111111111111111", // 21 digits
            "18446744073709551616",  // 20 digits but > u64::MAX
            "1 ",                    // trailing space — no trimming
            " 1",
            "1;exec rm",
            "1; exec rm",
            "1\n",
            "١٢٣", // non-ASCII digits
            "1.0",
            "[con_id=1]",
        ] {
            assert!(parse_con_id(id).is_err(), "{id:?} should be rejected");
        }
    }

    // ---- command table -----------------------------------------------------

    #[test]
    fn commands_for_single_command_actions() {
        let table: [(WindowAction, &str); 13] = [
            (WindowAction::Focus, "[con_id=42] focus"),
            (WindowAction::Close, "[con_id=42] kill"),
            (
                WindowAction::ToggleFullscreen,
                "[con_id=42] fullscreen toggle",
            ),
            (WindowAction::Float, "[con_id=42] floating enable"),
            (WindowAction::TogglePin, "[con_id=42] sticky toggle"),
            (
                WindowAction::MoveTo { x: -100, y: 200 },
                "[con_id=42] move absolute position -100 px 200 px",
            ),
            (
                WindowAction::Resize { w: 1280, h: 720 },
                "[con_id=42] resize set width 1280 px height 720 px",
            ),
            (
                WindowAction::SetFrame {
                    x: 40,
                    y: -8,
                    w: 900,
                    h: 620,
                },
                "[con_id=42] resize set width 900 px height 620 px, move absolute position 40 px -8 px",
            ),
            (
                WindowAction::Center { output: None },
                "[con_id=42] move position center",
            ),
            (
                WindowAction::MoveToOutput {
                    output: "HDMI-A-1".into(),
                },
                "[con_id=42] move to output HDMI-A-1",
            ),
            (
                WindowAction::MoveToWorkspace { index: 3 },
                "[con_id=42] move to workspace number 3",
            ),
            (
                WindowAction::Swap {
                    other_id: "7".into(),
                },
                "[con_id=42] swap container with con_id 7",
            ),
            (
                WindowAction::Opacity { percent: 55 },
                "[con_id=42] opacity set 0.55",
            ),
        ];
        for (action, expected) in table {
            assert_eq!(
                commands_for(ID, &action).unwrap(),
                vec![expected.to_string()],
                "{action:?}"
            );
        }
    }

    #[test]
    fn commands_for_center_on_a_named_output_is_two_round_trips() {
        assert_eq!(
            commands_for(
                ID,
                &WindowAction::Center {
                    output: Some("DP-1".into())
                }
            )
            .unwrap(),
            vec![
                "[con_id=42] move to output DP-1".to_string(),
                "[con_id=42] move position center".to_string(),
            ]
        );
    }

    #[test]
    fn commands_for_opacity_clamps_and_formats_two_decimals() {
        for (percent, expected) in [
            (10u8, "0.10"),
            (55, "0.55"),
            (100, "1.00"),
            // Out-of-bound values clamp rather than error: the provider
            // pre-bounds them, so this is a belt-and-braces floor/ceiling.
            (0, "0.10"),
            (9, "0.10"),
            (101, "1.00"),
            (255, "1.00"),
        ] {
            assert_eq!(
                commands_for(ID, &WindowAction::Opacity { percent }).unwrap(),
                vec![format!("[con_id=42] opacity set {expected}")],
                "percent {percent}"
            );
        }
    }

    #[test]
    fn commands_for_move_to_workspace_rejects_index_zero() {
        assert!(commands_for(ID, &WindowAction::MoveToWorkspace { index: 0 }).is_err());
    }

    #[test]
    fn unsupported_actions_error_and_caps_exclude_them() {
        let unsupported = [
            WindowAction::ToggleMinimize,
            WindowAction::ToggleMaximize,
            WindowAction::ToggleKeepAbove,
            WindowAction::Tile {
                edge: TileEdge::Left,
            },
        ];
        for action in unsupported {
            assert!(
                matches!(commands_for(ID, &action), Err(WindowError::Backend(_))),
                "{action:?} should be unsupported"
            );
        }
        let caps = SwayBackend {
            socket: PathBuf::from("/nonexistent"),
        }
        .caps();
        for missing in [
            WindowCaps::MINIMIZE,
            WindowCaps::MAXIMIZE,
            WindowCaps::KEEP_ABOVE,
            WindowCaps::TILE,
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
            WindowCaps::PIN,
            WindowCaps::OPACITY,
            WindowCaps::SWAP,
        ] {
            assert!(caps.contains(present), "{present:?} should be advertised");
        }
    }

    #[test]
    fn hostile_ids_and_output_names_never_reach_a_command() {
        for id in ["", "-1", "0x1f", "1 ", "1;exec rm"] {
            assert!(
                commands_for(id, &WindowAction::Focus).is_err(),
                "{id:?} should be rejected"
            );
            // The secondary id in Swap passes the same choke point.
            assert!(
                commands_for(
                    ID,
                    &WindowAction::Swap {
                        other_id: id.into()
                    }
                )
                .is_err(),
                "swap with {id:?} should be rejected"
            );
        }
        for output in ["DP 1", "DP-1;exec rm", "", "déjà-1", "DP-1,evil", "DP\t1"] {
            assert!(
                commands_for(
                    ID,
                    &WindowAction::MoveToOutput {
                        output: output.into()
                    }
                )
                .is_err(),
                "{output:?} should be rejected"
            );
            assert!(
                commands_for(
                    ID,
                    &WindowAction::Center {
                        output: Some(output.into())
                    }
                )
                .is_err(),
                "{output:?} should be rejected"
            );
        }
        // Dots and underscores are legal connector-name characters.
        for output in ["DP-1", "eDP-1", "DP-1.8", "HDMI_A_1"] {
            assert!(
                commands_for(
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

    // ---- reply classification ---------------------------------------------

    #[test]
    fn classify_command_reply_maps_the_taxonomy() {
        assert!(classify_command_reply(ID, "cmd", r#"[{"success": true}]"#).is_ok());
        // Comma-chained commands answer one status per command.
        assert!(
            classify_command_reply(ID, "cmd", r#"[{"success": true}, {"success": true}]"#).is_ok()
        );
        // Any failed entry fails the whole command.
        let err = classify_command_reply(
            ID,
            "cmd",
            r#"[{"success": true}, {"success": false, "error": "Cannot move a tiled window"}]"#,
        )
        .unwrap_err();
        assert!(matches!(err, WindowError::Backend(_)));
        // The gone-window heuristic: criteria that matched nothing.
        for error in [
            "No matching node found",
            "Criteria matched no containers",
            "no matching con_id",
        ] {
            let reply = format!(r#"[{{"success": false, "error": "{error}"}}]"#);
            let err = classify_command_reply(ID, "cmd", &reply).unwrap_err();
            assert!(
                matches!(&err, WindowError::WindowGone(id) if id == ID),
                "{error:?} → {err}"
            );
        }
        // Window-less commands (switch_workspace) never classify as gone.
        let err = classify_command_reply(
            "",
            "workspace number 3",
            r#"[{"success": false, "error": "no matching node"}]"#,
        )
        .unwrap_err();
        assert!(matches!(err, WindowError::Backend(_)));
        // The documented parse-error shape stays a backend error.
        let err = classify_command_reply(
            ID,
            "cmd",
            r#"[{"success": false, "parse_error": true, "error": "Invalid/unknown command"}]"#,
        )
        .unwrap_err();
        assert!(matches!(err, WindowError::Backend(_)));
        // Malformed and empty replies are backend errors, never Ok.
        assert!(classify_command_reply(ID, "cmd", "not json").is_err());
        assert!(classify_command_reply(ID, "cmd", "{}").is_err());
        assert!(classify_command_reply(ID, "cmd", "[]").is_err());
    }

    // ---- snapshot decoding --------------------------------------------------

    /// Hand-written GET_TREE fixture shaped after sway-ipc(7): the
    /// scratchpad under the phantom `__i3` output, nested split
    /// containers, a floating view, an Xwayland view (null `app_id`,
    /// `window_properties` present), a sticky view, a view on a named
    /// workspace, and extra fields to prove they are ignored.
    const TREE_FIXTURE: &str = r#"{
        "id": 1, "type": "root", "name": "root",
        "rect": {"x": 0, "y": 0, "width": 4480, "height": 1440},
        "nodes": [
            {
                "id": 2147483647, "type": "output", "name": "__i3",
                "rect": {"x": 0, "y": 0, "width": 2560, "height": 1440},
                "nodes": [
                    {
                        "id": 3, "type": "workspace", "name": "__i3_scratch", "num": -1,
                        "rect": {"x": 0, "y": 0, "width": 2560, "height": 1440},
                        "nodes": [],
                        "floating_nodes": [
                            {
                                "id": 60, "type": "floating_con", "name": "scratch terminal",
                                "app_id": "scratchterm", "pid": 4242,
                                "rect": {"x": 640, "y": 360, "width": 1280, "height": 720},
                                "focused": false, "sticky": false, "fullscreen_mode": 0,
                                "visible": false, "urgent": false,
                                "nodes": [], "floating_nodes": []
                            }
                        ]
                    }
                ]
            },
            {
                "id": 10, "type": "output", "name": "DP-1",
                "rect": {"x": 0, "y": 0, "width": 2560, "height": 1440},
                "nodes": [
                    {
                        "id": 11, "type": "workspace", "name": "1", "num": 1,
                        "rect": {"x": 0, "y": 23, "width": 2560, "height": 1417},
                        "nodes": [
                            {
                                "id": 12, "type": "con", "name": null, "layout": "splith",
                                "rect": {"x": 0, "y": 23, "width": 2560, "height": 1417},
                                "app_id": null,
                                "nodes": [
                                    {
                                        "id": 20, "type": "con", "name": "kitty — dev",
                                        "app_id": "kitty", "pid": 4321,
                                        "rect": {"x": 0, "y": 23, "width": 1280, "height": 1417},
                                        "focused": false, "sticky": false, "fullscreen_mode": 0,
                                        "border": "pixel", "shell": "xdg_shell",
                                        "nodes": [], "floating_nodes": []
                                    },
                                    {
                                        "id": 21, "type": "con", "name": "Steam",
                                        "app_id": null,
                                        "window_properties": {
                                            "class": "Steam", "instance": "Steam", "title": "Steam"
                                        },
                                        "window": 8388614, "pid": 999,
                                        "rect": {"x": 1280, "y": 23, "width": 1280, "height": 1417},
                                        "focused": false, "sticky": false, "fullscreen_mode": 0,
                                        "shell": "xwayland",
                                        "nodes": [], "floating_nodes": []
                                    }
                                ],
                                "floating_nodes": []
                            }
                        ],
                        "floating_nodes": [
                            {
                                "id": 22, "type": "floating_con", "name": "Picture-in-Picture",
                                "app_id": "mpv", "pid": -1,
                                "rect": {"x": 100, "y": 100, "width": 640, "height": 360},
                                "focused": false, "sticky": true, "fullscreen_mode": 0,
                                "nodes": [], "floating_nodes": []
                            }
                        ]
                    },
                    {
                        "id": 13, "type": "workspace", "name": "mail", "num": -1,
                        "rect": {"x": 0, "y": 23, "width": 2560, "height": 1417},
                        "nodes": [
                            {
                                "id": 23, "type": "con", "name": "Inbox",
                                "app_id": "thunderbird", "pid": 777,
                                "rect": {"x": 0, "y": 23, "width": 2560, "height": 1417},
                                "focused": false, "sticky": false, "fullscreen_mode": 0,
                                "nodes": [], "floating_nodes": []
                            }
                        ],
                        "floating_nodes": []
                    }
                ]
            },
            {
                "id": 30, "type": "output", "name": "HDMI-A-1",
                "rect": {"x": 2560, "y": 0, "width": 1920, "height": 1080},
                "nodes": [
                    {
                        "id": 31, "type": "workspace", "name": "2", "num": 2,
                        "rect": {"x": 2560, "y": 0, "width": 1920, "height": 1080},
                        "nodes": [
                            {
                                "id": 40, "type": "con", "name": "Palette — Mozilla Firefox",
                                "app_id": "firefox", "pid": 1234,
                                "rect": {"x": 2560, "y": 0, "width": 1920, "height": 1080},
                                "focused": true, "sticky": false, "fullscreen_mode": 1,
                                "nodes": [], "floating_nodes": []
                            }
                        ],
                        "floating_nodes": []
                    }
                ]
            }
        ],
        "floating_nodes": []
    }"#;

    const OUTPUTS_FIXTURE: &str = r#"[
        {
            "name": "DP-1", "make": "Dell Inc.", "model": "U2723QE", "serial": "ABC",
            "active": true, "dpms": true, "power": true, "primary": false,
            "scale": 1.0, "transform": "normal", "current_workspace": "1",
            "modes": [], "current_mode": {"width": 2560, "height": 1440, "refresh": 143998},
            "rect": {"x": 0, "y": 0, "width": 2560, "height": 1440},
            "focused": true
        },
        {
            "name": "HDMI-A-1", "active": true, "scale": 2.0, "current_workspace": "2",
            "rect": {"x": 2560, "y": 0, "width": 1920, "height": 1080},
            "focused": false
        }
    ]"#;

    const WORKSPACES_FIXTURE: &str = r#"[
        {"num": 1, "name": "1", "visible": true, "focused": false, "urgent": false,
         "rect": {"x": 0, "y": 23, "width": 2560, "height": 1417}, "output": "DP-1"},
        {"num": 2, "name": "2", "visible": true, "focused": true, "urgent": false,
         "rect": {"x": 2560, "y": 0, "width": 1920, "height": 1080}, "output": "HDMI-A-1"},
        {"num": -1, "name": "mail", "visible": false, "focused": false, "urgent": false,
         "rect": {"x": 0, "y": 23, "width": 2560, "height": 1417}, "output": "DP-1"}
    ]"#;

    #[test]
    fn snapshot_fixture_decodes() {
        let snap = parse_snapshot(TREE_FIXTURE, OUTPUTS_FIXTURE, WORKSPACES_FIXTURE).unwrap();

        // Six views: the layout container (id 12, null app_id, no
        // window_properties) is not one; the scratchpad view is.
        assert_eq!(snap.windows.len(), 6);

        // Focused window first, then tree order.
        let ids: Vec<&str> = snap.windows.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, vec!["40", "60", "20", "21", "22", "23"]);

        let firefox = &snap.windows[0];
        assert!(firefox.active);
        assert!(firefox.fullscreen); // fullscreen_mode 1
        assert_eq!(firefox.desktop, Some(2));
        assert_eq!(firefox.output, "HDMI-A-1");
        assert_eq!(firefox.pid, Some(1234));
        assert_eq!(firefox.app_class, "firefox");

        // Scratchpad: kept, not minimized, phantom "__i3" output kept
        // verbatim, no numeric workspace.
        let scratch = &snap.windows[1];
        assert_eq!(scratch.title, "scratch terminal");
        assert_eq!(scratch.app_class, "scratchterm");
        assert!(!scratch.minimized);
        assert_eq!(scratch.output, "__i3");
        assert_eq!(scratch.desktop, None);

        let kitty = &snap.windows[2];
        assert_eq!(kitty.title, "kitty — dev");
        assert_eq!(kitty.desktop, Some(1));
        assert_eq!(kitty.output, "DP-1");
        assert_eq!(kitty.pid, Some(4321));
        assert!(!kitty.active && !kitty.fullscreen && !kitty.minimized && !kitty.keep_above);
        assert_eq!(
            kitty.geometry,
            Rect {
                x: 0,
                y: 23,
                w: 1280,
                h: 1417
            }
        );

        // Xwayland: null app_id, class from window_properties.
        let steam = &snap.windows[3];
        assert_eq!(steam.app_class, "Steam");
        assert_eq!(steam.pid, Some(999));

        // Floating + sticky: found via floating_nodes; sticky → shown
        // everywhere → desktop None; pid −1 → None.
        let mpv = &snap.windows[4];
        assert_eq!(mpv.title, "Picture-in-Picture");
        assert_eq!(mpv.desktop, None);
        assert_eq!(mpv.pid, None);

        // Named workspace (num −1) → desktop None, output still known.
        let mail = &snap.windows[5];
        assert_eq!(mail.desktop, None);
        assert_eq!(mail.output, "DP-1");

        // Outputs come from GET_OUTPUTS: layout rects, focused flag.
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

        // All GET_WORKSPACES entries count (named ones included); the
        // current workspace is the focused one's positive num.
        assert_eq!(snap.workspaces, 3);
        assert_eq!(snap.current_workspace, 2);
    }

    #[test]
    fn snapshot_focused_named_workspace_reports_current_zero() {
        let workspaces = r#"[
            {"num": 1, "name": "1", "focused": false},
            {"num": -1, "name": "mail", "focused": true}
        ]"#;
        let snap = parse_snapshot(r#"{"id": 1, "type": "root"}"#, "[]", workspaces).unwrap();
        assert_eq!(snap.current_workspace, 0);
        assert_eq!(snap.workspaces, 2);
    }

    #[test]
    fn snapshot_rejects_malformed_json() {
        assert!(parse_snapshot("", "[]", "[]").is_err());
        assert!(parse_snapshot("null", "[]", "[]").is_err());
        assert!(parse_snapshot("[]", "[]", "[]").is_err()); // tree is an object
        assert!(parse_snapshot(r#"{"id": 1}"#, "{}", "[]").is_err());
        assert!(parse_snapshot(r#"{"id": 1}"#, "[]", "3").is_err());
        // A bare root decodes to an empty snapshot.
        let snap = parse_snapshot(r#"{"id": 1, "type": "root"}"#, "[]", "[]").unwrap();
        assert!(snap.windows.is_empty() && snap.outputs.is_empty());
        assert_eq!(snap.workspaces, 0);
        assert_eq!(snap.current_workspace, 0);
    }

    // ---- live smoke test ----------------------------------------------------

    /// Read-only smoke test against a live sway session ($SWAYSOCK).
    /// Snapshot + print only — mutation testing happens in a later
    /// orchestrated phase inside a scratch nested session.
    ///
    /// Run with:
    /// `cargo test -p palette-platform windows::sway -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "requires a running sway session"]
    async fn live_snapshot_smoke() {
        let backend = match SwayBackend::new() {
            Ok(backend) => backend,
            Err(err) => {
                eprintln!("skipping live smoke test: {err}");
                return;
            }
        };
        let snap = backend.snapshot().await.expect("snapshot");
        println!(
            "sway snapshot: {} windows, {} outputs, {} workspaces (current {})",
            snap.windows.len(),
            snap.outputs.len(),
            snap.workspaces,
            snap.current_workspace
        );
        for output in &snap.outputs {
            println!(
                "  output {} {:?} active={}",
                output.name, output.geometry, output.active
            );
        }
        for w in &snap.windows {
            println!(
                "  [{}] {:?} ({}) output={:?} desktop={:?} active={} fullscreen={}",
                w.id, w.title, w.app_class, w.output, w.desktop, w.active, w.fullscreen
            );
        }
    }

    async fn sway_settle() {
        tokio::time::sleep(Duration::from_millis(450)).await;
    }

    fn is_terminal(w: &WindowInfo) -> bool {
        matches!(w.app_class.as_str(), "kitty" | "Alacritty" | "alacritty")
    }

    async fn win(backend: &SwayBackend, id: &str) -> Option<WindowInfo> {
        backend
            .snapshot()
            .await
            .expect("snapshot")
            .windows
            .into_iter()
            .find(|w| w.id == id)
    }

    fn near(a: i32, b: i32, tol: i32) -> bool {
        (a - b).abs() <= tol
    }

    /// Live mutation drill against a *scratch nested* sway session
    /// (`$SWAYSOCK`). Never point this at a real session — it moves,
    /// resizes, restacks and closes the test windows. Only windows we
    /// spawned (kitty/alacritty) are ever touched; skips gracefully when
    /// fewer than two are present. Needs two windows for the swap check.
    #[tokio::test]
    #[ignore = "requires a scratch nested sway session (SWAYSOCK); mutates windows"]
    async fn sway_live_mutation() {
        let backend = SwayBackend::new().expect("SWAYSOCK must point at a running sway");
        let snap = backend.snapshot().await.expect("snapshot");
        let terms: Vec<WindowInfo> = snap
            .windows
            .iter()
            .filter(|w| is_terminal(w))
            .cloned()
            .collect();
        if terms.len() < 2 {
            println!(
                "SKIP: need two kitty/alacritty test windows, saw {} (windows: {:?})",
                terms.len(),
                snap.windows
                    .iter()
                    .map(|w| w.app_class.as_str())
                    .collect::<Vec<_>>()
            );
            return;
        }
        let a = terms[0].id.clone();
        let b = terms[1].id.clone();
        println!("targets a={a} b={b}");

        // Focus.
        backend.act(&a, WindowAction::Focus).await.expect("Focus");
        sway_settle().await;
        assert!(
            win(&backend, &a).await.expect("a after Focus").active,
            "a should be focused"
        );

        // Fullscreen there and back — sway exposes fullscreen_mode.
        backend
            .act(&a, WindowAction::ToggleFullscreen)
            .await
            .expect("Fullscreen");
        sway_settle().await;
        assert!(
            win(&backend, &a).await.expect("a").fullscreen,
            "a should be fullscreen"
        );
        backend
            .act(&a, WindowAction::ToggleFullscreen)
            .await
            .expect("Fullscreen back");
        sway_settle().await;
        assert!(
            !win(&backend, &a).await.expect("a").fullscreen,
            "a should not be fullscreen"
        );

        // Swap the two tiled windows: their frames exchange.
        let ra = win(&backend, &a).await.expect("a").geometry;
        let rb = win(&backend, &b).await.expect("b").geometry;
        println!("before swap: a={ra:?} b={rb:?}");
        backend
            .act(
                &a,
                WindowAction::Swap {
                    other_id: b.clone(),
                },
            )
            .await
            .expect("Swap");
        sway_settle().await;
        let ra2 = win(&backend, &a).await.expect("a").geometry;
        let rb2 = win(&backend, &b).await.expect("b").geometry;
        println!("after swap:  a={ra2:?} b={rb2:?}");
        assert!(
            near(ra2.x, rb.x, 4)
                && near(ra2.y, rb.y, 4)
                && near(rb2.x, ra.x, 4)
                && near(rb2.y, ra.y, 4),
            "swap should exchange the two frames"
        );

        // Float a, then absolute move — validates `move absolute position`
        // (global coordinates, not workspace-relative).
        backend.act(&a, WindowAction::Float).await.expect("Float");
        sway_settle().await;
        backend
            .act(&a, WindowAction::MoveTo { x: 60, y: 80 })
            .await
            .expect("MoveTo");
        sway_settle().await;
        let moved = win(&backend, &a).await.expect("a").geometry;
        println!("after MoveTo(60,80): {moved:?}");
        assert!(
            near(moved.x, 60, 8) && near(moved.y, 80, 8),
            "floating window should sit near (60,80): {moved:?}"
        );

        // Resize.
        backend
            .act(&a, WindowAction::Resize { w: 700, h: 500 })
            .await
            .expect("Resize");
        sway_settle().await;
        let resized = win(&backend, &a).await.expect("a").geometry;
        println!("after Resize(700x500): {resized:?}");
        assert!(
            near(resized.w, 700, 64) && near(resized.h, 500, 64),
            "window near 700x500: {resized:?}"
        );

        // SetFrame — atomic move+resize.
        backend
            .act(
                &a,
                WindowAction::SetFrame {
                    x: 100,
                    y: 120,
                    w: 640,
                    h: 480,
                },
            )
            .await
            .expect("SetFrame");
        sway_settle().await;
        let framed = win(&backend, &a).await.expect("a").geometry;
        println!("after SetFrame(100,120,640,480): {framed:?}");
        assert!(
            near(framed.x, 100, 8)
                && near(framed.y, 120, 8)
                && near(framed.w, 640, 64)
                && near(framed.h, 480, 64),
            "SetFrame should place and size the window: {framed:?}"
        );

        // Pin (sticky): our snapshot maps sticky → desktop None. Toggle back.
        backend.act(&a, WindowAction::TogglePin).await.expect("Pin");
        sway_settle().await;
        assert_eq!(
            win(&backend, &a).await.expect("a").desktop,
            None,
            "sticky window reports desktop None"
        );
        backend
            .act(&a, WindowAction::TogglePin)
            .await
            .expect("Unpin");
        sway_settle().await;
        assert!(
            win(&backend, &a).await.expect("a").desktop.is_some(),
            "unsticky window rejoins a workspace"
        );

        // Opacity is not exposed in GET_TREE — assert only that sway
        // accepts the command.
        backend
            .act(&a, WindowAction::Opacity { percent: 80 })
            .await
            .expect("Opacity");
        sway_settle().await;

        // Workspaces: b stays behind so workspace 1 is never emptied
        // (sway also GCs empty workspaces). Move a to 2, switch to 2.
        backend
            .act(&a, WindowAction::MoveToWorkspace { index: 2 })
            .await
            .expect("MoveToWorkspace");
        sway_settle().await;
        assert_eq!(
            win(&backend, &a).await.expect("a").desktop,
            Some(2),
            "a should be on workspace 2"
        );
        backend.switch_workspace(2).await.expect("switch_workspace");
        sway_settle().await;
        assert_eq!(
            backend
                .snapshot()
                .await
                .expect("snapshot")
                .current_workspace,
            2,
            "workspace 2 current"
        );

        // Bogus con_id: print sway's real reply and check classification.
        let raw = backend
            .request(RUN_COMMAND, "[con_id=999999999] focus")
            .await
            .expect("bogus round trip");
        println!("raw reply for bogus con_id: {}", raw.trim());
        match backend.act("999999999", WindowAction::Focus).await {
            Ok(()) => println!("sway accepted the bogus-id command (no error surfaced)"),
            Err(err) => {
                println!("classified as: {err:?}");
                assert!(
                    matches!(&err, WindowError::WindowGone(id) if id == "999999999"),
                    "bogus con_id should classify as WindowGone, got {err:?}"
                );
            }
        }

        // Close both.
        backend.act(&a, WindowAction::Close).await.expect("Close a");
        backend.act(&b, WindowAction::Close).await.expect("Close b");
        sway_settle().await;
        let snap = backend.snapshot().await.expect("snapshot");
        assert!(
            !snap.windows.iter().any(|w| w.id == a || w.id == b),
            "both windows gone after Close"
        );
    }
}
