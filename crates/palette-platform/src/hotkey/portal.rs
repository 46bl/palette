//! XDG Desktop Portal `GlobalShortcuts` backend (verified v2 on KDE 6.7).
//!
//! Flow: register host app id → create session → subscribe to signals →
//! bind `ALT+space` → forward `Activated` signals as [`HotkeyEvent`]s.
//!
//! KDE specifics this code depends on:
//! - The first successful `BindShortcuts` shows a one-time consent dialog,
//!   pre-filled with the preferred trigger. KDE persists the binding in
//!   `kglobalshortcutsrc` keyed by the app id, so restarts re-bind silently —
//!   but only if the app id is stable and non-empty, which is why
//!   [`ashpd::register_host_app`] plus a shipped `.desktop` file matter.
//! - A `Cancelled` response means the user dismissed the dialog. We stay
//!   alive and unbound; the palette remains fully usable via IPC.

use std::str::FromStr;

use ashpd::AppID;
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use futures_util::StreamExt;

use super::{HotkeyError, HotkeyEvent};

pub const SHORTCUT_ID: &str = "toggle";
pub const PREFERRED_TRIGGER: &str = "ALT+space";

/// Run the portal hotkey loop until the signal stream ends or the receiver
/// side of `tx` is dropped. The caller decides the retry policy.
/// `trigger` is the preferred binding (config-file overridable); the
/// compositor may still let the user rebind afterwards.
pub async fn run(
    app_id: &str,
    trigger: &str,
    tx: async_channel::Sender<HotkeyEvent>,
) -> Result<(), HotkeyError> {
    // A stable app identity keeps KDE's stored binding attached to us across
    // restarts. Failure is non-fatal (portal may still bind, but may
    // re-prompt); surface it in the log and continue.
    match AppID::from_str(app_id) {
        Ok(id) => {
            if let Err(err) = ashpd::register_host_app(id).await {
                tracing::warn!(%err, "register_host_app failed; first-run consent may repeat");
            }
        }
        Err(err) => tracing::warn!(%err, app_id, "invalid app id for portal registration"),
    }

    let shortcuts = GlobalShortcuts::new()
        .await
        .map_err(|e| HotkeyError::PortalUnavailable(e.to_string()))?;
    tracing::info!(
        version = shortcuts.version(),
        "global-shortcuts portal found"
    );

    let session = shortcuts
        .create_session(Default::default())
        .await
        .map_err(|e| HotkeyError::Request(e.to_string()))?;

    // Subscribe before binding so an immediate activation cannot be missed.
    let mut activated = shortcuts
        .receive_activated()
        .await
        .map_err(|e| HotkeyError::Request(e.to_string()))?;
    let mut changed = shortcuts
        .receive_shortcuts_changed()
        .await
        .map_err(|e| HotkeyError::Request(e.to_string()))?;

    let wanted = NewShortcut::new(SHORTCUT_ID, "Show or hide the command palette")
        .preferred_trigger(trigger);
    let request = shortcuts
        .bind_shortcuts(&session, &[wanted], None, Default::default())
        .await
        .map_err(|e| HotkeyError::Request(e.to_string()))?;

    // This await spans the user-facing consent dialog on first run.
    match request.response() {
        Ok(bound) => {
            for shortcut in bound.shortcuts() {
                tracing::info!(
                    id = shortcut.id(),
                    trigger = shortcut.trigger_description(),
                    "global shortcut bound"
                );
                if shortcut.id() == SHORTCUT_ID {
                    let trigger =
                        Some(shortcut.trigger_description().to_string()).filter(|t| !t.is_empty());
                    let _ = tx.send(HotkeyEvent::TriggerChanged(trigger)).await;
                }
            }
        }
        Err(err) => {
            // Dialog dismissed or backend refused: bound-inactive, not fatal.
            tracing::warn!(%err, "shortcut binding not granted; palette stays IPC-toggled");
            let _ = tx.send(HotkeyEvent::TriggerChanged(None)).await;
        }
    }

    // Portal signals are directed at the session-owning connection, and this
    // connection owns exactly one session, so matching the shortcut id is
    // sufficient (ashpd keeps Session::path() private).
    let _session = &session; // keep the session alive for the loop's lifetime
    loop {
        tokio::select! {
            activation = activated.next() => {
                let Some(activation) = activation else {
                    return Err(HotkeyError::StreamEnded);
                };
                if activation.shortcut_id() != SHORTCUT_ID {
                    continue;
                }
                tracing::debug!("hotkey activated");
                tx.send(HotkeyEvent::Activated)
                    .await
                    .map_err(|_| HotkeyError::ReceiverGone)?;
            }
            change = changed.next() => {
                let Some(change) = change else {
                    return Err(HotkeyError::StreamEnded);
                };
                let trigger = change
                    .shortcuts()
                    .iter()
                    .find(|s| s.id() == SHORTCUT_ID)
                    .map(|s| s.trigger_description().to_string())
                    .filter(|t| !t.is_empty());
                tracing::info!(?trigger, "shortcut binding changed");
                tx.send(HotkeyEvent::TriggerChanged(trigger))
                    .await
                    .map_err(|_| HotkeyError::ReceiverGone)?;
            }
        }
    }
}
