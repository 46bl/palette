//! Global-hotkey backends.
//!
//! Primary backend: the XDG Desktop Portal `GlobalShortcuts` interface
//! (works on KDE/GNOME/wlroots Wayland). A future X11 grab backend could
//! slot in here (not yet implemented — no feature flag exists); sessions
//! with neither still get toggling via the CLI verbs (`palette toggle`),
//! which users can bind to a key in their DE's own shortcut settings.

pub mod portal;

/// Events a hotkey backend emits toward the UI.
#[derive(Debug, Clone)]
pub enum HotkeyEvent {
    /// The shortcut fired: toggle the overlay.
    Activated,
    /// The effective binding changed (or was reported at bind time); the UI
    /// uses the human-readable trigger to keep its hint text truthful.
    /// `None` means no shortcut is currently bound.
    TriggerChanged(Option<String>),
}

#[derive(Debug, thiserror::Error)]
pub enum HotkeyError {
    #[error("global-shortcuts portal unavailable: {0}")]
    PortalUnavailable(String),
    #[error("portal request failed: {0}")]
    Request(String),
    #[error("portal signal stream ended (portal restarted?)")]
    StreamEnded,
    #[error("event receiver dropped")]
    ReceiverGone,
}
