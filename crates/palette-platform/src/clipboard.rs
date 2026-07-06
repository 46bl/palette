//! Clipboard writes that work from an unfocused or hidden window.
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

use arboard::Clipboard;

#[derive(Debug, thiserror::Error)]
pub enum ClipboardError {
    #[error("clipboard unavailable: {0}")]
    Unavailable(String),
    #[error("clipboard write failed: {0}")]
    Write(String),
}

pub fn set_text(text: &str) -> Result<(), ClipboardError> {
    let mut clipboard = Clipboard::new().map_err(|e| ClipboardError::Unavailable(e.to_string()))?;
    clipboard
        .set_text(text.to_string())
        .map_err(|e| ClipboardError::Write(e.to_string()))
}
