//! Session/system power and utility actions.
//!
//! Thin typed wrappers over DBus (zbus) plus a Spectacle screenshot spawner.
//! Every endpoint below was verified against the live bus on KDE Plasma 6.7.2
//! with `busctl` introspection — see the per-function docs for the exact
//! service/path/interface each call targets.
//!
//! These functions are deliberately not unit-tested: they are single bus
//! calls with no logic worth mocking. Only the pure helpers
//! ([`ScreenshotMode::spectacle_flag`], [`can_answer_is_yes`]) carry tests.

use std::process::{Command, Stdio};
use std::sync::Mutex;

/// What Spectacle should capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenshotMode {
    /// Interactive rectangular region selection.
    Region,
    /// The currently focused window.
    ActiveWindow,
    /// The entire desktop (all screens).
    Full,
}

impl ScreenshotMode {
    /// Spectacle CLI flag for this mode. Verified against `spectacle --help`
    /// on the live system: `-r/--region`, `-a/--activewindow`,
    /// `-f/--fullscreen`.
    pub fn spectacle_flag(self) -> &'static str {
        match self {
            Self::Region => "-r",
            Self::ActiveWindow => "-a",
            Self::Full => "-f",
        }
    }
}

/// `logind` answers capability queries with a string; only `"yes"` means the
/// action is available right now ("no", "na", "challenge" all mean we should
/// not offer it).
pub fn can_answer_is_yes(answer: &str) -> bool {
    answer == "yes"
}

async fn session_bus() -> Result<zbus::Connection, String> {
    zbus::Connection::session()
        .await
        .map_err(|e| format!("session bus unavailable: {e}"))
}

async fn system_bus() -> Result<zbus::Connection, String> {
    zbus::Connection::system()
        .await
        .map_err(|e| format!("system bus unavailable: {e}"))
}

/// Lock the screen via `org.freedesktop.ScreenSaver` `/ScreenSaver`
/// `org.freedesktop.ScreenSaver.Lock` on the session bus (verified live:
/// KScreenLocker exposes this on Plasma 6.7.2).
pub async fn lock() -> Result<(), String> {
    let connection = session_bus().await?;
    connection
        .call_method(
            Some("org.freedesktop.ScreenSaver"),
            "/ScreenSaver",
            Some("org.freedesktop.ScreenSaver"),
            "Lock",
            &(),
        )
        .await
        .map_err(|e| format!("ScreenSaver.Lock failed: {e}"))?;
    Ok(())
}

/// One `org.freedesktop.login1.Manager` action method on the system bus.
/// All four power methods share the signature `(in b interactive)`; we pass
/// `false` so logind acts immediately instead of raising a polkit prompt.
async fn login1_action(method: &str) -> Result<(), String> {
    let connection = system_bus().await?;
    connection
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            method,
            &(false),
        )
        .await
        .map_err(|e| format!("login1 {method} failed: {e}"))?;
    Ok(())
}

/// One `org.freedesktop.login1.Manager` capability query (`CanSuspend`,
/// `CanHibernate`, …). Any bus failure is treated as "not available" — the
/// caller only uses this to decide whether to *offer* an action.
async fn login1_can(method: &str) -> bool {
    let Ok(connection) = system_bus().await else {
        return false;
    };
    let Ok(reply) = connection
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            method,
            &(),
        )
        .await
    else {
        return false;
    };
    match reply.body().deserialize::<String>() {
        Ok(answer) => can_answer_is_yes(&answer),
        Err(_) => false,
    }
}

/// Suspend to RAM via `login1.Manager.Suspend(false)`.
pub async fn suspend() -> Result<(), String> {
    login1_action("Suspend").await
}

/// Hibernate to disk via `login1.Manager.Hibernate(false)`.
pub async fn hibernate() -> Result<(), String> {
    login1_action("Hibernate").await
}

/// Reboot via `login1.Manager.Reboot(false)`.
pub async fn reboot() -> Result<(), String> {
    login1_action("Reboot").await
}

/// Power off via `login1.Manager.PowerOff(false)`.
pub async fn power_off() -> Result<(), String> {
    login1_action("PowerOff").await
}

/// Whether logind reports suspend as available (`CanSuspend` == `"yes"`).
pub async fn can_suspend() -> bool {
    login1_can("CanSuspend").await
}

/// Whether logind reports hibernate as available (`CanHibernate` == `"yes"`;
/// this machine currently answers `"na"`, so the palette hides Hibernate).
pub async fn can_hibernate() -> bool {
    login1_can("CanHibernate").await
}

/// End the Plasma session via `org.kde.Shutdown` `/Shutdown`
/// `org.kde.Shutdown.logout()` on the session bus.
///
/// Verified live on Plasma 6.7.2 with
/// `busctl --user introspect org.kde.Shutdown /Shutdown`, which lists
/// `.logout` (no arguments) alongside `.logoutAndReboot` /
/// `.logoutAndShutdown`. The legacy `org.kde.ksmserver`
/// `KSMServerInterface.logout(-1,-1,-1)` fallback is therefore not needed
/// on this target.
pub async fn logout() -> Result<(), String> {
    let connection = session_bus().await?;
    connection
        .call_method(
            Some("org.kde.Shutdown"),
            "/Shutdown",
            Some("org.kde.Shutdown"),
            "logout",
            &(),
        )
        .await
        .map_err(|e| format!("org.kde.Shutdown.logout failed: {e}"))?;
    Ok(())
}

/// Cookie returned by the last `NightLight.inhibit()` call, held until the
/// next toggle uninhibits it. Process-global because the inhibition dies
/// with the bus connection owner (us) anyway.
static NIGHT_LIGHT_COOKIE: Mutex<Option<u32>> = Mutex::new(None);

/// Toggle Night Light via `org.kde.KWin` `/org/kde/KWin/NightLight`
/// `org.kde.KWin.NightLight` on the session bus.
///
/// Verified live on Plasma 6.7.2 with
/// `busctl --user introspect org.kde.KWin /org/kde/KWin/NightLight`:
/// the interface exposes `inhibit() -> u` (cookie), `uninhibit(u)`, and an
/// `inhibited` property. There is no direct "enabled" setter, so this
/// *inhibits/uninhibits* the blue-light filter rather than reconfiguring the
/// user's schedule: first call inhibits (screen returns to neutral color)
/// and stores the cookie; the next call uninhibits with that cookie
/// (schedule resumes). The inhibition also ends if this process exits.
pub async fn night_light_toggle() -> Result<(), String> {
    // Take the cookie *before* awaiting — never hold the std mutex across an
    // await point. If uninhibit then fails (e.g. KWin restarted and the
    // cookie is stale), the cookie stays dropped so the next toggle starts
    // fresh with a new inhibit.
    let held = NIGHT_LIGHT_COOKIE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    let connection = session_bus().await?;
    match held {
        Some(cookie) => {
            connection
                .call_method(
                    Some("org.kde.KWin"),
                    "/org/kde/KWin/NightLight",
                    Some("org.kde.KWin.NightLight"),
                    "uninhibit",
                    &(cookie),
                )
                .await
                .map_err(|e| format!("NightLight.uninhibit failed: {e}"))?;
            Ok(())
        }
        None => {
            let reply = connection
                .call_method(
                    Some("org.kde.KWin"),
                    "/org/kde/KWin/NightLight",
                    Some("org.kde.KWin.NightLight"),
                    "inhibit",
                    &(),
                )
                .await
                .map_err(|e| format!("NightLight.inhibit failed: {e}"))?;
            let cookie: u32 = reply
                .body()
                .deserialize()
                .map_err(|e| format!("NightLight.inhibit returned no cookie: {e}"))?;
            *NIGHT_LIGHT_COOKIE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cookie);
            Ok(())
        }
    }
}

/// Spawn Spectacle detached for the given capture mode (argv only — never a
/// shell string), with all stdio nulled. A reaper thread waits on the child
/// so it does not linger as a zombie; dropping the `Child` handle never kills
/// the process, so Spectacle outlives us regardless.
pub fn screenshot(mode: ScreenshotMode) -> Result<(), String> {
    match Command::new("spectacle")
        .arg(mode.spectacle_flag())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err("spectacle not installed".into()),
        Err(e) => Err(format!("failed to spawn spectacle: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Bus-calling functions are intentionally untested (single DBus calls,
    // and actually invoking lock/suspend/reboot/logout on a live session is
    // out of the question). Only pure helpers are covered.

    #[test]
    fn spectacle_flags_match_cli() {
        assert_eq!(ScreenshotMode::Region.spectacle_flag(), "-r");
        assert_eq!(ScreenshotMode::ActiveWindow.spectacle_flag(), "-a");
        assert_eq!(ScreenshotMode::Full.spectacle_flag(), "-f");
    }

    #[test]
    fn only_yes_means_capable() {
        assert!(can_answer_is_yes("yes"));
        for answer in ["no", "na", "challenge", "", "Yes"] {
            assert!(
                !can_answer_is_yes(answer),
                "{answer:?} must not read as capable"
            );
        }
    }
}
