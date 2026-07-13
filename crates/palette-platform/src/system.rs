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

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use zbus::zvariant::Value;

use crate::env::{self, EnvKind};

/// Whether `name` resolves to an executable on `$PATH`. Used to pick a
/// locker / screenshot tool *without* running it (spawning to probe would
/// actually lock the screen).
fn executable_exists(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(name);
        std::fs::metadata(&candidate).is_ok_and(|m| m.is_file())
    })
}

/// Spawn a detached process (argv only — never a shell string) with all
/// stdio nulled, reaped by a thread so it never zombies. Mirrors
/// [`screenshot`]'s spawner; dropping the `Child` never kills the process.
fn spawn_detached(program: &str, args: &[&str]) -> Result<(), String> {
    match Command::new(program)
        .args(args)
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
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(format!("{program} not installed"))
        }
        Err(e) => Err(format!("failed to spawn {program}: {e}")),
    }
}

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

/// Preferred lock binaries per environment, tried in order. Pure so the
/// ordering is unit-tested. Hyprland ships `hyprlock`; wlroots sessions
/// (sway/niri) ship `swaylock`; both are accepted everywhere as a
/// fallback since users mix and match.
fn locker_candidates(env: EnvKind) -> &'static [&'static str] {
    match env {
        EnvKind::Hyprland => &["hyprlock", "swaylock"],
        EnvKind::Sway | EnvKind::Niri => &["swaylock", "hyprlock"],
        _ => &["swaylock", "hyprlock"],
    }
}

/// Lock the screen.
///
/// KDE uses `org.freedesktop.ScreenSaver.Lock` (KScreenLocker, verified
/// live on Plasma 6.7.2). Elsewhere a locker daemon is spawned directly
/// (the reliable path — `hyprlock`/`swaylock`), falling back to the
/// logind `Session.Lock` signal for a session-configured locker.
pub async fn lock() -> Result<(), String> {
    if env::current() == EnvKind::Kde {
        return lock_screensaver().await;
    }
    for locker in locker_candidates(env::current()) {
        if executable_exists(locker) {
            return spawn_detached(locker, &[]);
        }
    }
    logind_session_lock().await
}

/// KDE screen lock via `org.freedesktop.ScreenSaver` on the session bus.
async fn lock_screensaver() -> Result<(), String> {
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

/// Emit the logind `Session.Lock` signal for the caller's session; a
/// session-configured locker (if any) responds. `session/auto` is
/// logind's alias for the current session.
async fn logind_session_lock() -> Result<(), String> {
    let connection = system_bus().await?;
    connection
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1/session/auto",
            Some("org.freedesktop.login1.Session"),
            "Lock",
            &(),
        )
        .await
        .map_err(|e| format!("logind Session.Lock failed (no locker running?): {e}"))?;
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

/// The argv that ends the session on a non-KDE compositor, or `None`
/// where no reliable logout exists (KDE uses DBus, not argv; GNOME/Unknown
/// have no supported path). Pure and unit-tested.
pub fn logout_argv(env: EnvKind) -> Option<&'static [&'static str]> {
    match env {
        EnvKind::Hyprland => Some(&["hyprctl", "dispatch", "exit"]),
        EnvKind::Niri => Some(&["niri", "msg", "action", "quit", "--skip-confirmation"]),
        EnvKind::Sway => Some(&["swaymsg", "exit"]),
        EnvKind::Kde | EnvKind::Gnome | EnvKind::Unknown => None,
    }
}

/// Whether a logout path exists for the current environment (KDE via
/// DBus, or a compositor with a known exit command). GNOME/Unknown hide
/// the row.
pub fn logout_available() -> bool {
    env::current() == EnvKind::Kde || logout_argv(env::current()).is_some()
}

/// End the session.
///
/// KDE calls `org.kde.Shutdown.logout()` (verified live on Plasma 6.7.2
/// with `busctl --user introspect org.kde.Shutdown /Shutdown`); other
/// compositors get their own exit command ([`logout_argv`]).
pub async fn logout() -> Result<(), String> {
    if env::current() == EnvKind::Kde {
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
        return Ok(());
    }
    match logout_argv(env::current()) {
        Some(argv) => spawn_detached(argv[0], &argv[1..]),
        None => Err("logout is not available on this environment".into()),
    }
}

/// Cookie returned by the last `NightLight.inhibit()` call, held until the
/// next toggle uninhibits it. Process-global because the inhibition dies
/// with the bus connection owner (us) anyway.
static NIGHT_LIGHT_COOKIE: Mutex<Option<u32>> = Mutex::new(None);

/// argv toggling `hyprsunset` (Hyprland's blue-light filter) via
/// `hyprctl hyprsunset`. `on` sets a 3500 K warm temperature; `off`
/// resets to `identity`. Pure and unit-tested.
pub fn hyprsunset_args(on: bool) -> &'static [&'static str] {
    if on {
        &["hyprctl", "hyprsunset", "temperature", "3500"]
    } else {
        &["hyprctl", "hyprsunset", "identity"]
    }
}

/// Tracks the hyprsunset on/off state for [`night_light_toggle`] on
/// Hyprland (there is no queryable state, so we remember our own).
static HYPRSUNSET_ON: AtomicBool = AtomicBool::new(false);

/// Whether night-light control exists for the current environment. Only
/// KDE (KWin NightLight) and Hyprland (hyprsunset) are supported — no
/// fragile wlsunset/gammastep process management elsewhere.
pub fn night_light_available() -> bool {
    matches!(env::current(), EnvKind::Kde | EnvKind::Hyprland)
}

/// Toggle the blue-light filter.
///
/// KDE inhibits/uninhibits KWin Night Light ([`night_light_kde`]);
/// Hyprland toggles `hyprsunset`. Other environments are unsupported
/// (the provider hides the row).
pub async fn night_light_toggle() -> Result<(), String> {
    match env::current() {
        EnvKind::Kde => night_light_kde().await,
        EnvKind::Hyprland => {
            let now_on = !HYPRSUNSET_ON.load(Ordering::SeqCst);
            let args = hyprsunset_args(now_on);
            spawn_detached(args[0], &args[1..])?;
            HYPRSUNSET_ON.store(now_on, Ordering::SeqCst);
            Ok(())
        }
        _ => Err("night light control is not available on this environment".into()),
    }
}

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
async fn night_light_kde() -> Result<(), String> {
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

/// Whether a screenshot tool exists for the current environment: KDE's
/// `spectacle`, or `grim` on a wlroots compositor.
pub fn screenshot_available() -> bool {
    if env::current() == EnvKind::Kde {
        executable_exists("spectacle")
    } else {
        executable_exists("grim")
    }
}

/// Take a screenshot.
///
/// KDE spawns Spectacle in the requested mode. Elsewhere `grim` writes a
/// timestamped PNG under the user's Pictures/Screenshots directory —
/// [`ScreenshotMode::Region`] first runs `slurp` for interactive
/// selection; [`ScreenshotMode::ActiveWindow`] has no wlroots equivalent
/// (`grim` cannot pick a window) and is rejected outside KDE.
pub async fn screenshot(mode: ScreenshotMode) -> Result<(), String> {
    if env::current() == EnvKind::Kde {
        return spawn_spectacle(mode);
    }
    screenshot_grim(mode).await
}

/// Spawn Spectacle detached for the given capture mode (argv only — never a
/// shell string), with all stdio nulled. A reaper thread waits on the child
/// so it does not linger as a zombie; dropping the `Child` handle never kills
/// the process, so Spectacle outlives us regardless.
fn spawn_spectacle(mode: ScreenshotMode) -> Result<(), String> {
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

/// The directory screenshots are saved to: `$XDG_PICTURES_DIR/Screenshots`
/// when set, else `$HOME/Pictures/Screenshots`.
fn screenshot_dir() -> std::path::PathBuf {
    if let Some(pics) = std::env::var_os("XDG_PICTURES_DIR").filter(|v| !v.is_empty()) {
        return std::path::PathBuf::from(pics).join("Screenshots");
    }
    let home = std::env::var_os("HOME").unwrap_or_default();
    std::path::PathBuf::from(home)
        .join("Pictures")
        .join("Screenshots")
}

/// A timestamped screenshot filename, `screenshot-<epoch-seconds>.png`.
/// Epoch seconds avoid any locale/format dependency.
fn screenshot_filename() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("screenshot-{secs}.png")
}

/// `grim` argv writing the full desktop to `path`. Pure and tested.
fn grim_full_args(path: &str) -> Vec<String> {
    vec![path.to_string()]
}

/// `grim -g <geometry> <path>` argv for a region. Pure and tested.
fn grim_region_args(geometry: &str, path: &str) -> Vec<String> {
    vec!["-g".to_string(), geometry.to_string(), path.to_string()]
}

/// `slurp`'s geometry line is `X,Y WxH` (all non-negative integers). We
/// validate it before handing it to `grim -g` so nothing but that exact
/// shape is ever passed on. Pure and tested.
fn valid_slurp_geometry(s: &str) -> bool {
    let s = s.trim();
    let Some((pos, size)) = s.split_once(' ') else {
        return false;
    };
    let Some((x, y)) = pos.split_once(',') else {
        return false;
    };
    let Some((w, h)) = size.split_once('x') else {
        return false;
    };
    let all_digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    [x, y, w, h].iter().all(|v| all_digits(v))
}

/// Non-KDE screenshot via grim (+slurp for region). Region selection and
/// grim run as async subprocesses so the runtime is never blocked.
async fn screenshot_grim(mode: ScreenshotMode) -> Result<(), String> {
    if !executable_exists("grim") {
        return Err("grim not installed (needed for screenshots outside KDE)".into());
    }
    let dir = screenshot_dir();
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let path = dir.join(screenshot_filename());
    let path = path.to_string_lossy().into_owned();

    let args: Vec<String> = match mode {
        ScreenshotMode::ActiveWindow => {
            return Err("active-window capture needs a portal; use Region or Full".into());
        }
        ScreenshotMode::Full => grim_full_args(&path),
        ScreenshotMode::Region => {
            if !executable_exists("slurp") {
                return Err("slurp not installed (needed for region capture)".into());
            }
            let out = tokio::process::Command::new("slurp")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .await
                .map_err(|e| format!("failed to run slurp: {e}"))?;
            if !out.status.success() {
                // Non-zero usually means the user cancelled the selection.
                return Err("region selection cancelled".into());
            }
            let geometry = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !valid_slurp_geometry(&geometry) {
                return Err(format!(
                    "slurp returned an unexpected geometry: {geometry:?}"
                ));
            }
            grim_region_args(&geometry, &path)
        }
    };

    let status = tokio::process::Command::new("grim")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map_err(|e| format!("failed to run grim: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("grim failed to capture the screenshot".into())
    }
}

/// The PipeWire control CLI. Absolute path verified live (`/usr/bin/wpctl`);
/// `Command::new` still resolves it via `PATH` for portability.
const WPCTL: &str = "wpctl";

/// The default audio sink token `wpctl` understands.
const DEFAULT_SINK: &str = "@DEFAULT_AUDIO_SINK@";

/// argv for `wpctl set-volume @DEFAULT_AUDIO_SINK@ <pct>%`.
///
/// Pure so the exact argument vector is unit-tested without spawning
/// anything. `pct` is expected pre-clamped to `0..=100` by the caller
/// ([`set_volume`] clamps); this builder just formats.
pub fn wpctl_volume_args(pct: u8) -> Vec<String> {
    vec![
        "set-volume".to_string(),
        DEFAULT_SINK.to_string(),
        format!("{pct}%"),
    ]
}

/// argv for `wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle`. Pure and tested.
pub fn wpctl_mute_toggle_args() -> Vec<String> {
    vec![
        "set-mute".to_string(),
        DEFAULT_SINK.to_string(),
        "toggle".to_string(),
    ]
}

/// Spawn `wpctl` detached with the given argv (never a shell string), all
/// stdio nulled, mirroring [`screenshot`]. A reaper thread waits on the child
/// so it does not linger as a zombie.
fn spawn_wpctl(args: Vec<String>) -> Result<(), String> {
    match Command::new(WPCTL)
        .args(&args)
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
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err("wpctl not installed".into()),
        Err(e) => Err(format!("failed to spawn wpctl: {e}")),
    }
}

/// Set the default sink volume to `pct` percent via `wpctl set-volume`.
///
/// `pct` is clamped to `0..=100` — not PipeWire's `0..=150` overdrive range —
/// to match the provider grammar (`volume <0-100>`), so the id that
/// round-trips through the UI can never ask for boosted volume.
pub fn set_volume(pct: u8) -> Result<(), String> {
    let pct = pct.min(100);
    spawn_wpctl(wpctl_volume_args(pct))
}

/// Toggle mute on the default sink via `wpctl set-mute … toggle`.
pub fn toggle_mute() -> Result<(), String> {
    spawn_wpctl(wpctl_mute_toggle_args())
}

/// Set every display's brightness to `pct` percent of its maximum via
/// powerdevil's `org.kde.ScreenBrightness` on the session bus.
///
/// Verified live on Plasma 6.7.2 with
/// `busctl --user introspect org.kde.ScreenBrightness /org/kde/ScreenBrightness`
/// (and its `/display0` child):
/// - the root object exposes a `DisplaysDBusNames: as` property listing bare
///   node names (e.g. `"display0"`) under `/org/kde/ScreenBrightness/<name>`;
/// - each per-display object implements `org.kde.ScreenBrightness.Display`
///   with `SetBrightness(i value, u flags)` and `i` properties `Brightness` /
///   `MaxBrightness` (both `10000` on this monitor).
///
/// For each display we read `MaxBrightness`, compute `round(pct/100 * max)`,
/// and call `SetBrightness(value, 0)` (flags `0` = no special UI/OSD
/// behavior). `pct` is clamped to `0..=100`. If the service is absent or the
/// interface has drifted (property/method missing), this returns `Err` and
/// the provider degrades gracefully.
pub async fn set_brightness(pct: u8) -> Result<(), String> {
    if env::current() == EnvKind::Kde {
        return set_brightness_kde(pct).await;
    }
    set_brightness_logind(pct).await
}

/// `round(pct/100 * max)` without floats. Pure and unit-tested.
fn brightness_raw(pct: u8, max: u32) -> u32 {
    let pct = u32::from(pct.min(100));
    (pct * max + 50) / 100
}

/// A `/sys/class/backlight` device name is a kernel identifier; validate
/// the charset before it ever reaches a DBus argument or a path.
fn valid_backlight_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

/// Backlight device names under `/sys/class/backlight`, charset-validated.
fn backlight_devices() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/backlight") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| valid_backlight_name(name))
        .collect()
}

/// Whether brightness control is available: KDE (powerdevil) or at least
/// one `/sys/class/backlight` device (driven via logind).
pub fn brightness_available() -> bool {
    env::current() == EnvKind::Kde || !backlight_devices().is_empty()
}

/// Non-KDE brightness: for each backlight device, read `max_brightness`
/// from sysfs and call logind `Session.SetBrightness("backlight", name,
/// raw)` on the system bus (logind is privileged; the session owns its
/// backlight). No devices → the provider hides the row via
/// [`brightness_available`], so reaching here with none is an error.
async fn set_brightness_logind(pct: u8) -> Result<(), String> {
    let devices = backlight_devices();
    if devices.is_empty() {
        return Err("no backlight devices".into());
    }
    let connection = system_bus().await?;
    for name in devices {
        let max_path = format!("/sys/class/backlight/{name}/max_brightness");
        let max: u32 = std::fs::read_to_string(&max_path)
            .map_err(|e| format!("cannot read {max_path}: {e}"))?
            .trim()
            .parse()
            .map_err(|e| format!("bad max_brightness for {name}: {e}"))?;
        if max == 0 {
            continue;
        }
        let raw = brightness_raw(pct, max);
        connection
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1/session/auto",
                Some("org.freedesktop.login1.Session"),
                "SetBrightness",
                &("backlight", name.as_str(), raw),
            )
            .await
            .map_err(|e| format!("logind SetBrightness failed for {name}: {e}"))?;
    }
    Ok(())
}

/// KDE brightness via powerdevil's `org.kde.ScreenBrightness`.
async fn set_brightness_kde(pct: u8) -> Result<(), String> {
    const SERVICE: &str = "org.kde.ScreenBrightness";
    const ROOT: &str = "/org/kde/ScreenBrightness";
    const ROOT_IFACE: &str = "org.kde.ScreenBrightness";
    const DISPLAY_IFACE: &str = "org.kde.ScreenBrightness.Display";

    let pct = u32::from(pct.min(100));
    let connection = session_bus().await?;

    // Enumerate the display node names via the aggregate property.
    let reply = connection
        .call_method(
            Some(SERVICE),
            ROOT,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(ROOT_IFACE, "DisplaysDBusNames"),
        )
        .await
        .map_err(|e| format!("ScreenBrightness unavailable: {e}"))?;
    let names: Vec<String> = reply
        .body()
        .deserialize::<Value>()
        .map_err(|e| format!("DisplaysDBusNames unreadable: {e}"))?
        .try_into()
        .map_err(|e| format!("DisplaysDBusNames not a string list: {e}"))?;
    if names.is_empty() {
        return Err("no brightness-controllable displays".into());
    }

    for name in names {
        let path = format!("{ROOT}/{name}");
        let max_reply = connection
            .call_method(
                Some(SERVICE),
                path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(DISPLAY_IFACE, "MaxBrightness"),
            )
            .await
            .map_err(|e| format!("MaxBrightness read failed for {name}: {e}"))?;
        let max: i32 = max_reply
            .body()
            .deserialize::<Value>()
            .map_err(|e| format!("MaxBrightness unreadable for {name}: {e}"))?
            .try_into()
            .map_err(|e| format!("MaxBrightness not an integer for {name}: {e}"))?;
        if max <= 0 {
            continue;
        }
        // round(pct/100 * max) without floats: (pct*max + 50) / 100.
        let value = ((pct * (max as u32) + 50) / 100) as i32;
        connection
            .call_method(
                Some(SERVICE),
                path.as_str(),
                Some(DISPLAY_IFACE),
                "SetBrightness",
                &(value, 0u32),
            )
            .await
            .map_err(|e| format!("SetBrightness failed for {name}: {e}"))?;
    }
    Ok(())
}

/// Cookie returned by the last DND `Inhibit()` call, held until the next
/// toggle uninhibits it. Process-global like [`NIGHT_LIGHT_COOKIE`]; the
/// inhibition dies with our bus connection anyway.
static DND_COOKIE: Mutex<Option<u32>> = Mutex::new(None);

/// Which do-not-disturb mechanism a notification daemon supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DndBackend {
    /// freedesktop `Inhibit`/`UnInhibit` (plasmashell, swaync).
    Inhibit,
    /// `dunstctl set-paused toggle` (dunst).
    Dunst,
    /// No supported control (mako, or nothing running).
    None,
}

/// Classify a notification server (from `GetServerInformation`'s name) to
/// its DND mechanism. Pure and unit-tested. `mako` exposes no pause
/// control, so it maps to [`DndBackend::None`].
pub fn classify_dnd_server(name: &str) -> DndBackend {
    let lower = name.to_ascii_lowercase();
    if lower.contains("plasma") || lower.contains("swaync") || lower.contains("swaynotification") {
        DndBackend::Inhibit
    } else if lower.contains("dunst") {
        DndBackend::Dunst
    } else {
        DndBackend::None
    }
}

/// Probe the running notification server's name via `GetServerInformation`
/// and classify it. Any bus failure → [`DndBackend::None`]. Cached once.
async fn probe_dnd_backend() -> DndBackend {
    let Ok(connection) = session_bus().await else {
        return DndBackend::None;
    };
    let Ok(reply) = connection
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "GetServerInformation",
            &(),
        )
        .await
    else {
        return DndBackend::None;
    };
    // GetServerInformation returns (name, vendor, version, spec_version).
    match reply
        .body()
        .deserialize::<(String, String, String, String)>()
    {
        Ok((name, ..)) => classify_dnd_server(&name),
        Err(_) => DndBackend::None,
    }
}

/// The current environment's DND backend, probed once and cached.
pub async fn dnd_backend() -> DndBackend {
    static CELL: tokio::sync::OnceCell<DndBackend> = tokio::sync::OnceCell::const_new();
    *CELL.get_or_init(probe_dnd_backend).await
}

/// Whether do-not-disturb can be toggled (a supported daemon is running).
pub async fn dnd_available() -> bool {
    dnd_backend().await != DndBackend::None
}

/// Toggle Do Not Disturb.
///
/// plasmashell / swaync are inhibited via the freedesktop
/// `Inhibit`/`UnInhibit` methods ([`toggle_dnd_inhibit`]); dunst is paused
/// via `dunstctl set-paused toggle`; anything else (mako, none) is
/// unsupported and the provider hides the row.
pub async fn toggle_dnd() -> Result<(), String> {
    match dnd_backend().await {
        DndBackend::Inhibit => toggle_dnd_inhibit().await,
        DndBackend::Dunst => spawn_detached("dunstctl", &["set-paused", "toggle"]),
        DndBackend::None => {
            Err("do not disturb is not available (no supported notification daemon)".into())
        }
    }
}

/// Toggle DND by inhibiting notifications via `org.freedesktop.Notifications`
/// `Inhibit`/`UnInhibit` on the session bus.
///
/// Verified live on Plasma 6.7.2 with
/// `busctl --user introspect org.freedesktop.Notifications /org/freedesktop/Notifications`:
/// plasmashell's notification server exposes the freedesktop
/// `Inhibit(app_name: s, reason: s, hints: a{sv}) -> u` and `UnInhibit(u)`
/// methods (plus an `Inhibited: b` property). First call inhibits and stores
/// the cookie; the next uninhibits with it. The inhibition also ends if this
/// process exits.
async fn toggle_dnd_inhibit() -> Result<(), String> {
    // Take the cookie *before* awaiting — never hold the std mutex across an
    // await point. If UnInhibit then fails (server restarted, cookie stale),
    // the cookie stays dropped so the next toggle inhibits fresh.
    let held = DND_COOKIE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    let connection = session_bus().await?;
    match held {
        Some(cookie) => {
            connection
                .call_method(
                    Some("org.freedesktop.Notifications"),
                    "/org/freedesktop/Notifications",
                    Some("org.freedesktop.Notifications"),
                    "UnInhibit",
                    &(cookie),
                )
                .await
                .map_err(|e| format!("Notifications.UnInhibit failed: {e}"))?;
            Ok(())
        }
        None => {
            let hints: HashMap<&str, Value> = HashMap::new();
            let reply = connection
                .call_method(
                    Some("org.freedesktop.Notifications"),
                    "/org/freedesktop/Notifications",
                    Some("org.freedesktop.Notifications"),
                    "Inhibit",
                    &("palette", "Do Not Disturb", hints),
                )
                .await
                .map_err(|e| format!("Notifications.Inhibit failed: {e}"))?;
            let cookie: u32 = reply
                .body()
                .deserialize()
                .map_err(|e| format!("Notifications.Inhibit returned no cookie: {e}"))?;
            *DND_COOKIE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cookie);
            Ok(())
        }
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

    #[test]
    fn volume_argv_is_wpctl_set_volume() {
        assert_eq!(
            wpctl_volume_args(50),
            ["set-volume", "@DEFAULT_AUDIO_SINK@", "50%"]
        );
        assert_eq!(
            wpctl_volume_args(0),
            ["set-volume", "@DEFAULT_AUDIO_SINK@", "0%"]
        );
        assert_eq!(
            wpctl_volume_args(100),
            ["set-volume", "@DEFAULT_AUDIO_SINK@", "100%"]
        );
    }

    #[test]
    fn mute_toggle_argv_is_wpctl_set_mute_toggle() {
        assert_eq!(
            wpctl_mute_toggle_args(),
            ["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"]
        );
    }

    #[test]
    fn logout_argv_per_environment() {
        assert_eq!(
            logout_argv(EnvKind::Hyprland),
            Some(&["hyprctl", "dispatch", "exit"][..])
        );
        assert_eq!(
            logout_argv(EnvKind::Niri),
            Some(&["niri", "msg", "action", "quit", "--skip-confirmation"][..])
        );
        assert_eq!(logout_argv(EnvKind::Sway), Some(&["swaymsg", "exit"][..]));
        // KDE goes through DBus, not argv; GNOME/Unknown have no path.
        assert_eq!(logout_argv(EnvKind::Kde), None);
        assert_eq!(logout_argv(EnvKind::Gnome), None);
        assert_eq!(logout_argv(EnvKind::Unknown), None);
    }

    #[test]
    fn locker_order_prefers_the_native_locker() {
        assert_eq!(
            locker_candidates(EnvKind::Hyprland),
            ["hyprlock", "swaylock"]
        );
        assert_eq!(locker_candidates(EnvKind::Sway), ["swaylock", "hyprlock"]);
        assert_eq!(locker_candidates(EnvKind::Niri), ["swaylock", "hyprlock"]);
    }

    #[test]
    fn hyprsunset_args_toggle() {
        assert_eq!(
            hyprsunset_args(true),
            ["hyprctl", "hyprsunset", "temperature", "3500"]
        );
        assert_eq!(
            hyprsunset_args(false),
            ["hyprctl", "hyprsunset", "identity"]
        );
    }

    #[test]
    fn brightness_raw_rounds_to_nearest() {
        assert_eq!(brightness_raw(0, 10000), 0);
        assert_eq!(brightness_raw(100, 10000), 10000);
        assert_eq!(brightness_raw(50, 10000), 5000);
        // Rounding: 33% of 255 = 84.15 → 84.
        assert_eq!(brightness_raw(33, 255), 84);
        // Over-100 clamps.
        assert_eq!(brightness_raw(200, 100), 100);
    }

    #[test]
    fn backlight_names_are_charset_checked() {
        assert!(valid_backlight_name("intel_backlight"));
        assert!(valid_backlight_name("amdgpu_bl0"));
        assert!(valid_backlight_name("card1-eDP-1"));
        assert!(!valid_backlight_name(""));
        assert!(!valid_backlight_name("../etc"));
        assert!(!valid_backlight_name("a b"));
        assert!(!valid_backlight_name("a/b"));
    }

    #[test]
    fn grim_argv_shapes() {
        assert_eq!(grim_full_args("/tmp/s.png"), ["/tmp/s.png"]);
        assert_eq!(
            grim_region_args("10,20 300x400", "/tmp/s.png"),
            ["-g", "10,20 300x400", "/tmp/s.png"]
        );
    }

    #[test]
    fn slurp_geometry_validation() {
        assert!(valid_slurp_geometry("0,0 1920x1080"));
        assert!(valid_slurp_geometry("100,200 640x480"));
        // Hostile / malformed inputs are all rejected.
        for bad in [
            "",
            "1,2 3x4;rm -rf",
            "-1,0 100x100",
            "1,2 100",
            "1 2 100x100",
            "a,b cxd",
            "1,2 100x",
            "1,2 x100",
            "1,2  100x100",
        ] {
            assert!(!valid_slurp_geometry(bad), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn dnd_server_classification() {
        assert_eq!(classify_dnd_server("Plasma"), DndBackend::Inhibit);
        assert_eq!(classify_dnd_server("plasmashell"), DndBackend::Inhibit);
        assert_eq!(
            classify_dnd_server("SwayNotificationCenter"),
            DndBackend::Inhibit
        );
        assert_eq!(classify_dnd_server("swaync"), DndBackend::Inhibit);
        assert_eq!(classify_dnd_server("dunst"), DndBackend::Dunst);
        assert_eq!(classify_dnd_server("mako"), DndBackend::None);
        assert_eq!(classify_dnd_server(""), DndBackend::None);
    }
}
