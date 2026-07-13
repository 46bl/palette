//! Desktop-environment / compositor detection.
//!
//! One cheap, env-var-based classification consumed by window-backend
//! selection, system-command dispatch, clipboard-history detection, and
//! `palette doctor`. Detection is deliberately conservative: compositor
//! sockets first (they are definitive for the session the daemon runs in),
//! then `XDG_CURRENT_DESKTOP` for the DE shells.

use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvKind {
    Kde,
    Hyprland,
    Niri,
    Sway,
    Gnome,
    Unknown,
}

impl EnvKind {
    pub fn name(self) -> &'static str {
        match self {
            EnvKind::Kde => "KDE",
            EnvKind::Hyprland => "Hyprland",
            EnvKind::Niri => "niri",
            EnvKind::Sway => "sway",
            EnvKind::Gnome => "GNOME",
            EnvKind::Unknown => "unknown",
        }
    }
}

/// Pure classification over injected values (unit-testable).
///
/// Order matters: compositor-specific sockets are checked before
/// `XDG_CURRENT_DESKTOP`, because a nested compositor (e.g. Hyprland in a
/// window on a KDE session) sets its socket vars for its children while
/// the outer DE's XDG vars may leak through.
pub fn classify(
    hyprland_sig: Option<&str>,
    niri_socket: Option<&str>,
    swaysock: Option<&str>,
    current_desktop: Option<&str>,
) -> EnvKind {
    if hyprland_sig.is_some_and(|v| !v.is_empty()) {
        return EnvKind::Hyprland;
    }
    if niri_socket.is_some_and(|v| !v.is_empty()) {
        return EnvKind::Niri;
    }
    if swaysock.is_some_and(|v| !v.is_empty()) {
        return EnvKind::Sway;
    }
    let desktop = current_desktop.unwrap_or_default().to_ascii_lowercase();
    // XDG_CURRENT_DESKTOP is colon-separated, e.g. "KDE" or "ubuntu:GNOME".
    for part in desktop.split(':') {
        match part {
            "kde" => return EnvKind::Kde,
            "gnome" => return EnvKind::Gnome,
            "hyprland" => return EnvKind::Hyprland,
            "niri" => return EnvKind::Niri,
            "sway" => return EnvKind::Sway,
            _ => {}
        }
    }
    EnvKind::Unknown
}

/// The daemon's environment, detected once from real env vars.
pub fn current() -> EnvKind {
    static CURRENT: OnceLock<EnvKind> = OnceLock::new();
    *CURRENT.get_or_init(|| {
        let get = |k: &str| std::env::var(k).ok();
        let kind = classify(
            get("HYPRLAND_INSTANCE_SIGNATURE").as_deref(),
            get("NIRI_SOCKET").as_deref(),
            get("SWAYSOCK").as_deref(),
            get("XDG_CURRENT_DESKTOP").as_deref(),
        );
        tracing::info!(environment = kind.name(), "desktop environment detected");
        kind
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_vars_win_over_current_desktop() {
        // Nested Hyprland inside a KDE session: socket var is definitive.
        assert_eq!(
            classify(Some("sig"), None, None, Some("KDE")),
            EnvKind::Hyprland
        );
        assert_eq!(
            classify(None, Some("/run/niri.sock"), None, Some("KDE")),
            EnvKind::Niri
        );
        assert_eq!(
            classify(None, None, Some("/run/sway.sock"), Some("KDE")),
            EnvKind::Sway
        );
    }

    #[test]
    fn desktop_fallbacks() {
        assert_eq!(classify(None, None, None, Some("KDE")), EnvKind::Kde);
        assert_eq!(
            classify(None, None, None, Some("ubuntu:GNOME")),
            EnvKind::Gnome
        );
        assert_eq!(classify(None, None, None, Some("niri")), EnvKind::Niri);
        assert_eq!(classify(None, None, None, None), EnvKind::Unknown);
        assert_eq!(classify(None, None, None, Some("XFCE")), EnvKind::Unknown);
    }

    #[test]
    fn empty_socket_vars_do_not_match() {
        assert_eq!(classify(Some(""), None, None, Some("KDE")), EnvKind::Kde);
    }
}
