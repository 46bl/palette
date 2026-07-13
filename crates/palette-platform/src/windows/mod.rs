//! Window-control backend abstraction.
//!
//! A [`WindowBackend`] provides a compositor-agnostic view of the desktop
//! (a [`DesktopSnapshot`]) plus a small verb set ([`WindowAction`]) applied
//! to one window at a time. Windows are addressed by an opaque string id
//! that is stable for the window's lifetime — for KWin this is the
//! `internalId` uuid in canonical hyphenated form (braces stripped), for
//! Hyprland the window address (`0x` + lowercase hex).
//!
//! Implementations: [`KWinBackend`] (KWin ≥ 6 scripting over DBus),
//! [`HyprlandBackend`] (Hyprland's IPC socket), [`NiriBackend`] (niri's
//! JSON-lines socket; numeric u64 ids), and [`SwayBackend`] (i3-IPC;
//! numeric con_ids). Backend selection happens once at startup via
//! [`detect_backend`] — KWin, then Hyprland, then niri, then sway — or is
//! forced by the config file's `[backends] windows` value.

mod hyprland;
mod kwin;
mod kwin_templates;
mod niri;
mod sway;

use std::sync::Arc;

use async_trait::async_trait;

pub use hyprland::HyprlandBackend;
pub use kwin::KWinBackend;
pub use niri::NiriBackend;
pub use sway::SwayBackend;

bitflags::bitflags! {
    /// What a backend can actually do. KWin scripting supports everything;
    /// others (e.g. Hyprland, which has no minimize) advertise a subset
    /// so the provider can hide unsupported actions.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct WindowCaps: u32 {
        const LIST           = 1;
        const FOCUS          = 1 << 1;
        const CLOSE          = 1 << 2;
        const MINIMIZE       = 1 << 3;
        const MAXIMIZE       = 1 << 4;
        const MOVE           = 1 << 5;
        const RESIZE         = 1 << 6;
        const MOVE_TO_OUTPUT = 1 << 7;
        const KEEP_ABOVE     = 1 << 8;
        const TILE           = 1 << 9;
        const FULLSCREEN     = 1 << 10;
        const PIN            = 1 << 11;
        const OPACITY        = 1 << 12;
        const WORKSPACES     = 1 << 13;
        const SWAP           = 1 << 14;
    }
}

/// Frame geometry in compositor-global logical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// One toplevel window as seen by the compositor.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    /// Backend-stable window id. KWin: the `internalId` uuid, canonical
    /// hyphenated lowercase, braces stripped. Hyprland: the window
    /// address, `0x` + 1–16 lowercase hex digits.
    pub id: String,
    pub title: String,
    /// Application class (KWin `resourceClass`, e.g. `"org.kde.konsole"`).
    pub app_class: String,
    pub pid: Option<u32>,
    /// Connector name of the output the window is on, e.g. `"DP-1"`.
    pub output: String,
    pub geometry: Rect,
    pub minimized: bool,
    pub active: bool,
    pub keep_above: bool,
    /// 1-based index of the *first* virtual desktop the window is on;
    /// `None` means shown on all desktops (pinned).
    pub desktop: Option<u32>,
    pub fullscreen: bool,
}

/// One output (monitor), addressed by connector name.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputInfo {
    pub name: String,
    pub geometry: Rect,
    /// Whether this is the compositor's current "active" output.
    pub active: bool,
}

/// One consistent view of the desktop, produced by a single backend round
/// trip. `windows` is ordered MRU-ish: reversed stacking order, so the
/// most recently raised window comes first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesktopSnapshot {
    pub windows: Vec<WindowInfo>,
    pub outputs: Vec<OutputInfo>,
    /// Number of virtual desktops (0 when the backend predates the field).
    pub workspaces: u32,
    /// 1-based index of the current virtual desktop (0 = unknown).
    pub current_workspace: u32,
}

/// Which screen region a [`WindowAction::Tile`] targets. A fixed enum:
/// only compile-time constants derived from it ever reach a script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileEdge {
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// A verb applied to one window. Toggles read the current state backend-
/// side so a stale snapshot can never invert the user's intent twice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowAction {
    Focus,
    Close,
    ToggleMinimize,
    ToggleMaximize,
    /// Center on the named output, or on the window's current output when
    /// `None`.
    Center {
        output: Option<String>,
    },
    MoveToOutput {
        output: String,
    },
    MoveTo {
        x: i32,
        y: i32,
    },
    Resize {
        w: u32,
        h: u32,
    },
    ToggleKeepAbove,
    /// Snap to a half/quarter of the window's current output's usable area.
    Tile {
        edge: TileEdge,
    },
    ToggleFullscreen,
    /// Un-fullscreen + un-maximize + un-tile: back to a floating frame.
    Float,
    /// Toggle show-on-all-workspaces.
    TogglePin,
    /// Set window opacity; percent is bounded to 10–100 (an invisible
    /// window is a trap, so anything below 10 is refused).
    Opacity {
        percent: u8,
    },
    /// Atomic move+resize (one compositor round trip), used by tiling and
    /// layout apply.
    SetFrame {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
    },
    /// Swap frame geometries with another window; `other_id` passes the
    /// same window-id validation as the primary id.
    Swap {
        other_id: String,
    },
    /// Move the window to the 1-based virtual desktop `index`.
    MoveToWorkspace {
        index: u32,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum WindowError {
    /// No usable backend (compositor missing, bus unreachable, …).
    #[error("window backend unavailable: {0}")]
    Unavailable(String),
    /// The backend did not answer within its deadline.
    #[error("window backend timed out")]
    Timeout,
    /// The addressed window no longer exists (payload: window id).
    #[error("window no longer exists: {0}")]
    WindowGone(String),
    /// Anything else the backend reported.
    #[error("window backend error: {0}")]
    Backend(String),
}

#[async_trait]
pub trait WindowBackend: Send + Sync {
    /// Stable backend identifier, e.g. `"kwin"`.
    fn id(&self) -> &'static str;

    fn caps(&self) -> WindowCaps;

    /// One consistent desktop snapshot in a single backend round trip.
    async fn snapshot(&self) -> Result<DesktopSnapshot, WindowError>;

    /// Apply `action` to the window identified by `window_id`.
    async fn act(&self, window_id: &str, action: WindowAction) -> Result<(), WindowError>;

    /// Switch to the 1-based virtual desktop `index` (no window involved).
    async fn switch_workspace(&self, index: u32) -> Result<(), WindowError>;
}

/// Probe the environment and construct the best available backend.
///
/// KWin first (an `org.kde.KWin` owner on the session bus), then
/// Hyprland (`HYPRLAND_INSTANCE_SIGNATURE` plus an existing IPC socket).
/// Every failure path logs why so a disabled windows provider is
/// diagnosable from the journal.
pub async fn detect_backend() -> Option<Arc<dyn WindowBackend>> {
    detect_backend_with_override(None).await
}

/// Backend selection with a config-file override (`[backends] windows`).
/// `"auto"`/unknown values fall through to detection; `"none"` disables.
pub async fn detect_backend_with_override(
    override_name: Option<&str>,
) -> Option<Arc<dyn WindowBackend>> {
    match override_name.map(str::to_ascii_lowercase).as_deref() {
        None | Some("auto") | Some("") => {}
        Some("none") => {
            tracing::info!("window control disabled by config");
            return None;
        }
        Some("kwin") => return detect_kwin().await,
        Some("hyprland") => return detect_hyprland(),
        Some("niri") => return detect_niri(),
        Some("sway") => return detect_sway(),
        Some(other) => {
            tracing::warn!(
                backend = other,
                "unknown [backends] windows value; using auto"
            );
        }
    }
    if let Some(backend) = detect_kwin().await {
        return Some(backend);
    }
    if let Some(backend) = detect_hyprland() {
        return Some(backend);
    }
    if let Some(backend) = detect_niri() {
        return Some(backend);
    }
    if let Some(backend) = detect_sway() {
        return Some(backend);
    }
    tracing::info!("no supported compositor detected; window control disabled");
    None
}

/// niri backend detection ($NIRI_SOCKET); lives in `niri.rs`.
fn detect_niri() -> Option<Arc<dyn WindowBackend>> {
    niri::detect()
}

/// sway backend detection ($SWAYSOCK); lives in `sway.rs`.
fn detect_sway() -> Option<Arc<dyn WindowBackend>> {
    sway::detect()
}

async fn detect_kwin() -> Option<Arc<dyn WindowBackend>> {
    let conn = match zbus::Connection::session().await {
        Ok(conn) => conn,
        Err(err) => {
            tracing::info!(%err, "no session bus; skipping the KWin backend");
            return None;
        }
    };
    let dbus = match zbus::fdo::DBusProxy::new(&conn).await {
        Ok(proxy) => proxy,
        Err(err) => {
            tracing::info!(%err, "cannot reach the bus daemon; skipping the KWin backend");
            return None;
        }
    };
    let kwin = zbus::names::BusName::try_from("org.kde.KWin").expect("static bus name is valid");
    match dbus.name_has_owner(kwin).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::info!(
                "org.kde.KWin has no owner on the session bus; skipping the KWin backend"
            );
            return None;
        }
        Err(err) => {
            tracing::info!(%err, "NameHasOwner(org.kde.KWin) failed; skipping the KWin backend");
            return None;
        }
    }
    match KWinBackend::new().await {
        Ok(backend) => {
            tracing::debug!("window control: using the KWin scripting backend");
            Some(Arc::new(backend))
        }
        Err(err) => {
            tracing::warn!(%err, "KWin detected but the scripting backend failed to initialize");
            None
        }
    }
}

fn detect_hyprland() -> Option<Arc<dyn WindowBackend>> {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none() {
        tracing::info!("HYPRLAND_INSTANCE_SIGNATURE not set; skipping the Hyprland backend");
        return None;
    }
    match HyprlandBackend::new() {
        Ok(backend) => {
            tracing::debug!("window control: using the Hyprland IPC backend");
            Some(Arc::new(backend))
        }
        Err(err) => {
            tracing::info!(%err, "Hyprland signature present but the backend failed to initialize");
            None
        }
    }
}
