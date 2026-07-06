//! KWin scripting backend: one-shot JS scripts over the session bus.
//!
//! KWin (Wayland) exposes no direct "list windows" DBus API, but it will
//! load and run arbitrary JS with full workspace access. Each operation
//! here is one script cycle:
//!
//! 1. write the script to a private temp file (`$XDG_RUNTIME_DIR`),
//! 2. `org.kde.KWin /Scripting org.kde.kwin.Scripting.unloadScript(name)`
//!    (crash hygiene — a leftover script with our name makes the next
//!    load fail), then `loadScript(path, name) -> id`,
//! 3. `/Scripting/Script{id} org.kde.kwin.Script.run()` — asynchronous;
//!    KWin reads the file *at run() time*, so the temp file must live
//!    until the cycle ends,
//! 4. the script pushes its result to us via `callDBus` into the bridge
//!    object below (KWin scripts have no other return channel — errors
//!    otherwise vanish into the journal),
//! 5. best-effort `stop()` + `unloadScript()`, then the temp file drops.
//!
//! The bridge is addressed by this connection's *unique* name, so several
//! palette instances can never intercept each other's replies. Cycles are
//! serialized behind a mutex and the reply channel is drained before each
//! `run()` so a late reply from a timed-out cycle cannot be mistaken for
//! the current one.

use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use super::kwin_templates as templates;
use super::{
    DesktopSnapshot, OutputInfo, Rect, WindowAction, WindowBackend, WindowCaps, WindowError,
    WindowInfo,
};

/// How long a script has to report back before the cycle times out.
const RESULT_TIMEOUT: Duration = Duration::from_millis(800);

/// Fixed KWin plugin names — also what `unloadScript` self-heals by.
const QUERY_PLUGIN: &str = "palette-query";
const ACTION_PLUGIN: &str = "palette-action";

#[derive(Debug)]
enum BridgeMsg {
    Result(String),
    Error(String),
}

/// The DBus object KWin scripts call back into.
struct Bridge {
    tx: mpsc::Sender<BridgeMsg>,
}

#[zbus::interface(name = "org.palette.KWinBridge1")]
impl Bridge {
    #[zbus(name = "Result")]
    fn result(&self, payload: String) {
        let _ = self.tx.try_send(BridgeMsg::Result(payload));
    }

    #[zbus(name = "Error")]
    fn error(&self, payload: String) {
        let _ = self.tx.try_send(BridgeMsg::Error(payload));
    }
}

/// KWin's Qt adaptors export camelCase members — pin every name, since
/// zbus would otherwise call PascalCase ones.
#[zbus::proxy(
    interface = "org.kde.kwin.Scripting",
    default_service = "org.kde.KWin",
    default_path = "/Scripting",
    gen_blocking = false
)]
trait Scripting {
    #[zbus(name = "loadScript")]
    fn load_script(&self, path: &str, plugin_name: &str) -> zbus::Result<i32>;

    #[zbus(name = "unloadScript")]
    fn unload_script(&self, plugin_name: &str) -> zbus::Result<bool>;
}

#[zbus::proxy(
    interface = "org.kde.kwin.Script",
    default_service = "org.kde.KWin",
    gen_blocking = false
)]
trait Script {
    #[zbus(name = "run")]
    fn run(&self) -> zbus::Result<()>;

    #[zbus(name = "stop")]
    fn stop(&self) -> zbus::Result<()>;
}

pub struct KWinBackend {
    /// Dedicated connection: it both serves the bridge object and carries
    /// the Scripting calls.
    conn: zbus::Connection,
    /// Our unique name (":1.xxx") — the service the scripts call back to.
    bus_name: String,
    /// Reply channel, locked for the whole duration of one script cycle:
    /// the drain-before-run pairing is only correct with one cycle in
    /// flight.
    cycle: Mutex<mpsc::Receiver<BridgeMsg>>,
}

impl KWinBackend {
    pub async fn new() -> Result<Self, WindowError> {
        let (tx, rx) = mpsc::channel(8);
        let conn = zbus::connection::Builder::session()
            .map_err(|err| WindowError::Unavailable(format!("session bus: {err}")))?
            .serve_at(templates::BRIDGE_PATH, Bridge { tx })
            .map_err(|err| WindowError::Unavailable(format!("serve bridge: {err}")))?
            .build()
            .await
            .map_err(|err| WindowError::Unavailable(format!("connect session bus: {err}")))?;
        let bus_name = conn
            .unique_name()
            .ok_or_else(|| {
                WindowError::Unavailable("session connection has no unique name".into())
            })?
            .to_string();
        // The unique name is embedded into every script; validate it once
        // here so a hostile/broken bus can never smuggle JS.
        templates::validate_bus_name(&bus_name)?;
        tracing::debug!(
            bus = %bus_name,
            path = templates::BRIDGE_PATH,
            iface = templates::BRIDGE_IFACE,
            "KWin bridge ready"
        );
        Ok(Self {
            conn,
            bus_name,
            cycle: Mutex::new(rx),
        })
    }

    /// One full load → run → await → teardown cycle. Returns the payload
    /// of the script's `Result` call.
    async fn run_cycle(&self, js: &str, plugin: &str) -> Result<String, WindowError> {
        let mut rx = self.cycle.lock().await;

        // KWin reads the file at run() time — `file` must outlive the
        // whole cycle, including the await below.
        let file = tempfile::Builder::new()
            .prefix("palette-kwin-")
            .suffix(".js")
            .tempfile_in(script_dir())
            .map_err(|err| WindowError::Backend(format!("temp script file: {err}")))?;
        std::fs::write(file.path(), js)
            .map_err(|err| WindowError::Backend(format!("write script: {err}")))?;
        let path = file
            .path()
            .to_str()
            .ok_or_else(|| WindowError::Backend("non-UTF-8 temp path".into()))?;

        let scripting = ScriptingProxy::new(&self.conn)
            .await
            .map_err(|err| WindowError::Backend(format!("Scripting proxy: {err}")))?;
        // Crash hygiene: loadScript returns -1 if the name is still loaded
        // from a previous (possibly crashed) run of ours.
        let _ = scripting.unload_script(plugin).await;
        let id = scripting
            .load_script(path, plugin)
            .await
            .map_err(|err| WindowError::Backend(format!("loadScript: {err}")))?;
        if id < 0 {
            return Err(WindowError::Backend(format!(
                "KWin loadScript({plugin}) returned {id}"
            )));
        }

        // Drain replies a previous timed-out cycle may have left behind.
        while rx.try_recv().is_ok() {}

        // KWin 6 registers the script object at /Scripting/Script{id}
        // (verified live on 6.7.2); some historical versions used /{id},
        // so fall back once before giving up.
        let primary = format!("/Scripting/Script{id}");
        let script = self.script_proxy(&primary).await?;
        let script = match script.run().await {
            Ok(()) => script,
            Err(primary_err) => {
                let fallback = self.script_proxy(&format!("/{id}")).await?;
                match fallback.run().await {
                    Ok(()) => fallback,
                    Err(_) => {
                        let _ = scripting.unload_script(plugin).await;
                        return Err(WindowError::Backend(format!(
                            "Script.run at {primary} failed: {primary_err}"
                        )));
                    }
                }
            }
        };

        let outcome = await_bridge(&mut rx, RESULT_TIMEOUT).await;

        // Best-effort teardown; only afterwards may the temp file go away.
        let _ = script.stop().await;
        let _ = scripting.unload_script(plugin).await;
        drop(file);

        classify_bridge(outcome?)
    }

    async fn script_proxy(&self, path: &str) -> Result<ScriptProxy<'_>, WindowError> {
        ScriptProxy::builder(&self.conn)
            .path(path.to_string())
            .map_err(|err| WindowError::Backend(format!("bad script path {path}: {err}")))?
            .build()
            .await
            .map_err(|err| WindowError::Backend(format!("Script proxy at {path}: {err}")))
    }
}

#[async_trait::async_trait]
impl WindowBackend for KWinBackend {
    fn id(&self) -> &'static str {
        "kwin"
    }

    fn caps(&self) -> WindowCaps {
        WindowCaps::all()
    }

    async fn snapshot(&self) -> Result<DesktopSnapshot, WindowError> {
        let js = templates::render_query(&self.bus_name)?;
        let raw = self.run_cycle(&js, QUERY_PLUGIN).await?;
        parse_snapshot(&raw)
    }

    async fn act(&self, window_id: &str, action: WindowAction) -> Result<(), WindowError> {
        let uuid = parse_window_uuid(window_id)?;
        let js = templates::render_action(&self.bus_name, &uuid, &action)?;
        self.run_cycle(&js, ACTION_PLUGIN).await.map(drop)
    }

    async fn switch_workspace(&self, index: u32) -> Result<(), WindowError> {
        let js = templates::render_switch_workspace(&self.bus_name, index)?;
        self.run_cycle(&js, ACTION_PLUGIN).await.map(drop)
    }
}

/// Await the script's reply, bounding the wait.
async fn await_bridge(
    rx: &mut mpsc::Receiver<BridgeMsg>,
    limit: Duration,
) -> Result<BridgeMsg, WindowError> {
    match tokio::time::timeout(limit, rx.recv()).await {
        Ok(Some(msg)) => Ok(msg),
        Ok(None) => Err(WindowError::Backend("bridge channel closed".into())),
        Err(_) => Err(WindowError::Timeout),
    }
}

/// Map a bridge reply onto the error taxonomy. The action template reports
/// a vanished window as `window-not-found:<id>`.
fn classify_bridge(msg: BridgeMsg) -> Result<String, WindowError> {
    match msg {
        BridgeMsg::Result(payload) => Ok(payload),
        BridgeMsg::Error(payload) => match payload.strip_prefix("window-not-found:") {
            Some(id) => Err(WindowError::WindowGone(id.to_string())),
            None => Err(WindowError::Backend(format!(
                "KWin script error: {payload}"
            ))),
        },
    }
}

/// Where script files go: `$XDG_RUNTIME_DIR` (tmpfs, mode 0700) with a
/// plain temp-dir fallback.
fn script_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

/// Parse a window id into a [`Uuid`], accepting KWin's braced QUuid form.
/// This is the injection choke point for ids: anything that is not a uuid
/// is refused before it can reach a script (the templates module reuses it
/// for a swap's second id).
pub(super) fn parse_window_uuid(raw: &str) -> Result<Uuid, WindowError> {
    let trimmed = raw.trim().trim_start_matches('{').trim_end_matches('}');
    Uuid::parse_str(trimmed).map_err(|_| WindowError::Backend(format!("invalid window id {raw:?}")))
}

/// Wire shape of the query script's JSON payload (see `kwin_templates`).
/// The workspace/desktop/fullscreen fields default so payloads from older
/// script revisions (and old test fixtures) still decode.
#[derive(serde::Deserialize)]
struct WirePayload {
    windows: Vec<WireWindow>,
    outputs: Vec<WireOutput>,
    #[serde(default)]
    workspaces: u32,
    #[serde(default, rename = "currentWorkspace")]
    current_workspace: u32,
}

#[derive(serde::Deserialize)]
struct WireWindow {
    id: String,
    title: String,
    #[serde(rename = "class")]
    app_class: String,
    #[serde(default)]
    pid: Option<i64>,
    #[serde(default)]
    output: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    minimized: bool,
    active: bool,
    #[serde(rename = "keepAbove")]
    keep_above: bool,
    /// 1-based first-desktop index; null/absent = on all desktops.
    #[serde(default)]
    desktop: Option<i64>,
    #[serde(default)]
    fullscreen: bool,
}

#[derive(serde::Deserialize)]
struct WireOutput {
    name: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    active: bool,
}

fn parse_snapshot(raw: &str) -> Result<DesktopSnapshot, WindowError> {
    let wire: WirePayload = serde_json::from_str(raw)
        .map_err(|err| WindowError::Backend(format!("bad snapshot JSON from KWin: {err}")))?;
    let mut windows = Vec::with_capacity(wire.windows.len());
    for w in wire.windows {
        // Canonicalize `{uuid}` → hyphenated-unbraced; skip (don't fail
        // the whole snapshot for) anything unparseable.
        let Ok(id) = parse_window_uuid(&w.id) else {
            tracing::warn!(id = %w.id, "skipping window with unparseable internalId");
            continue;
        };
        windows.push(WindowInfo {
            id: id.as_hyphenated().to_string(),
            title: w.title,
            app_class: w.app_class,
            pid: w
                .pid
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|&pid| pid > 0),
            output: w.output,
            geometry: rect(w.x, w.y, w.w, w.h),
            minimized: w.minimized,
            active: w.active,
            keep_above: w.keep_above,
            desktop: w
                .desktop
                .and_then(|d| u32::try_from(d).ok())
                .filter(|&d| d > 0),
            fullscreen: w.fullscreen,
        });
    }
    let outputs = wire
        .outputs
        .into_iter()
        .map(|o| OutputInfo {
            name: o.name,
            geometry: rect(o.x, o.y, o.w, o.h),
            active: o.active,
        })
        .collect();
    Ok(DesktopSnapshot {
        windows,
        outputs,
        workspaces: wire.workspaces,
        current_workspace: wire.current_workspace,
    })
}

/// QRectF fields arrive as JSON doubles; round to logical pixels.
fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect {
        x: x.round() as i32,
        y: y.round() as i32,
        w: w.round() as i32,
        h: h.round() as i32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_window_ids_are_rejected() {
        for id in [
            r#""});evil()//"#,
            "not-a-uuid",
            "",
            "a1b2c3d4-e5f6-4890-abcd-ef012345678", // one nibble short
            "a1b2c3d4-e5f6-4890-abcd-ef0123456789; drop", // trailing junk
        ] {
            assert!(parse_window_uuid(id).is_err(), "{id:?} should be rejected");
        }
    }

    #[test]
    fn braced_and_bare_uuids_both_parse_to_canonical() {
        let bare = parse_window_uuid("a1b2c3d4-e5f6-4890-abcd-ef0123456789").unwrap();
        let braced = parse_window_uuid("{a1b2c3d4-e5f6-4890-abcd-ef0123456789}").unwrap();
        assert_eq!(bare, braced);
        assert_eq!(
            bare.as_hyphenated().to_string(),
            "a1b2c3d4-e5f6-4890-abcd-ef0123456789"
        );
    }

    #[test]
    fn snapshot_fixture_decodes_and_strips_braces() {
        let fixture = r#"{
            "windows": [
                {
                    "id": "{a1b2c3d4-e5f6-4890-abcd-ef0123456789}",
                    "title": "Konsole — dev",
                    "class": "org.kde.konsole",
                    "pid": 4321,
                    "output": "DP-1",
                    "x": 10.0, "y": 20.5, "w": 800.0, "h": 600.0,
                    "minimized": false, "active": true, "keepAbove": false
                },
                {
                    "id": "not-a-uuid",
                    "title": "Ghost",
                    "class": "ghost",
                    "pid": 0,
                    "output": "DP-1",
                    "x": 0, "y": 0, "w": 1, "h": 1,
                    "minimized": false, "active": false, "keepAbove": false
                }
            ],
            "outputs": [
                { "name": "DP-1", "x": 0, "y": 0, "w": 2560, "h": 1440, "active": true },
                { "name": "DP-2", "x": 2560, "y": 0, "w": 1920, "h": 1080, "active": false }
            ]
        }"#;
        let snap = parse_snapshot(fixture).unwrap();
        // The unparseable-id window is skipped, not fatal.
        assert_eq!(snap.windows.len(), 1);
        let w = &snap.windows[0];
        assert_eq!(w.id, "a1b2c3d4-e5f6-4890-abcd-ef0123456789"); // braces gone
        assert_eq!(w.title, "Konsole — dev");
        assert_eq!(w.app_class, "org.kde.konsole");
        assert_eq!(w.pid, Some(4321));
        assert_eq!(
            w.geometry,
            Rect {
                x: 10,
                y: 21,
                w: 800,
                h: 600
            }
        ); // 20.5 rounds up
        assert!(w.active && !w.minimized && !w.keep_above);
        // Old-style payload without the workspace-era fields: defaults.
        assert_eq!(w.desktop, None);
        assert!(!w.fullscreen);
        assert_eq!(snap.workspaces, 0);
        assert_eq!(snap.current_workspace, 0);
        assert_eq!(snap.outputs.len(), 2);
        assert_eq!(snap.outputs[0].name, "DP-1");
        assert!(snap.outputs[0].active);
        assert_eq!(snap.outputs[1].geometry.x, 2560);
    }

    #[test]
    fn snapshot_fixture_with_workspace_fields_decodes() {
        let fixture = r#"{
            "windows": [
                {
                    "id": "a1b2c3d4-e5f6-4890-abcd-ef0123456789",
                    "title": "kitty",
                    "class": "kitty",
                    "pid": 10,
                    "output": "DP-1",
                    "x": 0, "y": 0, "w": 800, "h": 600,
                    "minimized": false, "active": true, "keepAbove": false,
                    "desktop": 2, "fullscreen": true
                },
                {
                    "id": "b1b2c3d4-e5f6-4890-abcd-ef0123456789",
                    "title": "pinned",
                    "class": "kitty",
                    "pid": 11,
                    "output": "DP-1",
                    "x": 0, "y": 0, "w": 800, "h": 600,
                    "minimized": false, "active": false, "keepAbove": false,
                    "desktop": null, "fullscreen": false
                }
            ],
            "outputs": [
                { "name": "DP-1", "x": 0, "y": 0, "w": 2560, "h": 1440, "active": true }
            ],
            "workspaces": 4,
            "currentWorkspace": 2
        }"#;
        let snap = parse_snapshot(fixture).unwrap();
        assert_eq!(snap.workspaces, 4);
        assert_eq!(snap.current_workspace, 2);
        assert_eq!(snap.windows[0].desktop, Some(2));
        assert!(snap.windows[0].fullscreen);
        // null desktop = pinned to all workspaces.
        assert_eq!(snap.windows[1].desktop, None);
        assert!(!snap.windows[1].fullscreen);
    }

    #[test]
    fn snapshot_rejects_malformed_json() {
        assert!(parse_snapshot("").is_err());
        assert!(parse_snapshot("null").is_err());
        assert!(parse_snapshot(r#"{"windows": {}}"#).is_err());
    }

    #[tokio::test]
    async fn await_bridge_times_out_without_a_reply() {
        let (_tx, mut rx) = mpsc::channel::<BridgeMsg>(1);
        let err = await_bridge(&mut rx, Duration::from_millis(20))
            .await
            .unwrap_err();
        assert!(matches!(err, WindowError::Timeout), "{err}");
    }

    #[tokio::test]
    async fn await_bridge_returns_the_first_reply() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(BridgeMsg::Result("payload".into())).unwrap();
        let msg = await_bridge(&mut rx, Duration::from_millis(20))
            .await
            .unwrap();
        assert!(matches!(msg, BridgeMsg::Result(s) if s == "payload"));
    }

    #[test]
    fn classify_bridge_maps_window_not_found_to_window_gone() {
        assert_eq!(
            classify_bridge(BridgeMsg::Result("ok".into())).unwrap(),
            "ok"
        );
        let gone = classify_bridge(BridgeMsg::Error("window-not-found:abc".into())).unwrap_err();
        assert!(matches!(gone, WindowError::WindowGone(id) if id == "abc"));
        let other = classify_bridge(BridgeMsg::Error("TypeError: boom".into())).unwrap_err();
        assert!(matches!(other, WindowError::Backend(msg) if msg.contains("TypeError")));
    }

    /// LIVE smoke test against the running KWin session. Ignored by
    /// default; run manually with:
    /// `cargo test -p palette-platform -- --ignored kwin_live_smoke --nocapture`
    ///
    /// It only ever acts on a window it spawned itself (a kitty with a
    /// unique title) — never on pre-existing windows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires a live KWin Wayland session; spawns and closes a kitty window"]
    async fn kwin_live_smoke() {
        use std::process::Stdio;
        use std::time::Instant;

        use crate::windows::TileEdge;

        let Some(backend) = super::super::detect_backend().await else {
            eprintln!("SKIP: org.kde.KWin not available on the session bus");
            return;
        };

        let t0 = Instant::now();
        let snap = backend.snapshot().await.expect("initial snapshot");
        eprintln!(
            "snapshot #1: {} windows, {} outputs in {:?}",
            snap.windows.len(),
            snap.outputs.len(),
            t0.elapsed()
        );
        assert!(
            !snap.windows.is_empty(),
            "a live desktop should have windows"
        );

        let child = std::process::Command::new("kitty")
            .args(["--title", "palette-m9-test", "sh", "-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(err) => {
                eprintln!("SKIP action phase: could not spawn kitty: {err}");
                return;
            }
        };

        tokio::time::sleep(Duration::from_millis(1200)).await;
        let t1 = Instant::now();
        let snap = backend.snapshot().await.expect("snapshot after spawn");
        eprintln!("snapshot #2 in {:?}", t1.elapsed());
        let found = snap
            .windows
            .iter()
            .find(|w| w.title.contains("palette-m9-test"))
            .cloned();
        let Some(win) = found else {
            let _ = child.kill();
            let _ = child.wait();
            panic!("spawned kitty window not found in snapshot");
        };
        eprintln!(
            "test window: {} ({} on {}, {:?})",
            win.id, win.app_class, win.output, win.geometry
        );

        for (label, action) in [
            ("focus", WindowAction::Focus),
            ("center", WindowAction::Center { output: None }),
            ("resize", WindowAction::Resize { w: 900, h: 600 }),
        ] {
            let t = Instant::now();
            if let Err(err) = backend.act(&win.id, action).await {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{label} failed: {err}");
            }
            eprintln!("{label}: ok in {:?}", t.elapsed());
            tokio::time::sleep(Duration::from_millis(250)).await;
        }

        let after = backend.snapshot().await.expect("snapshot after resize");
        if let Some(w) = after.windows.iter().find(|w| w.id == win.id) {
            eprintln!(
                "geometry after center+resize: {:?} (asked 900x600)",
                w.geometry
            );
        }

        let t = Instant::now();
        backend
            .act(&win.id, WindowAction::Close)
            .await
            .expect("close");
        eprintln!("close: ok in {t:?}", t = t.elapsed());
        tokio::time::sleep(Duration::from_millis(600)).await;

        // closeWindow() asks the client to quit; reap whatever is left.
        let _ = child.kill();
        let _ = child.wait();

        // Acting on the closed window must classify as WindowGone.
        match backend.act(&win.id, WindowAction::Focus).await {
            Err(WindowError::WindowGone(_)) => eprintln!("post-close focus → WindowGone: ok"),
            other => eprintln!("post-close focus → {other:?} (expected WindowGone)"),
        }

        // ---- m12 phase: tile / swap / opacity / fullscreen / pin /
        // workspaces on two dedicated windows. Only ever touches the two
        // kitty windows spawned right here.
        eprintln!("--- m12 phase ---");
        let mut kids = Vec::new();
        for title in ["palette-m12-a", "palette-m12-b"] {
            match std::process::Command::new("kitty")
                .args(["--title", title, "sh", "-c", "sleep 60"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => kids.push(child),
                Err(err) => {
                    eprintln!("SKIP m12 phase: could not spawn kitty: {err}");
                    return;
                }
            }
        }
        // Wayland state changes (frame, fullscreen) apply on the client's
        // next commit — settle, then re-snapshot.
        let settle = Duration::from_millis(400);
        tokio::time::sleep(Duration::from_millis(1200)).await;

        let cleanup = |kids: &mut Vec<std::process::Child>| {
            for child in kids.iter_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        };
        macro_rules! step {
            ($kids:expr, $what:expr, $call:expr) => {
                match $call.await {
                    Ok(v) => {
                        eprintln!("{}: ok", $what);
                        v
                    }
                    Err(err) => {
                        cleanup($kids);
                        panic!("{} failed: {err}", $what);
                    }
                }
            };
        }
        let find = |snap: &DesktopSnapshot, title: &str| -> Option<WindowInfo> {
            snap.windows
                .iter()
                .find(|w| w.title.contains(title))
                .cloned()
        };

        let snap = step!(&mut kids, "m12 snapshot", backend.snapshot());
        eprintln!(
            "workspaces: {} (current {})",
            snap.workspaces, snap.current_workspace
        );
        assert!(snap.workspaces >= 1 && snap.current_workspace >= 1);
        let (Some(a), Some(b)) = (find(&snap, "palette-m12-a"), find(&snap, "palette-m12-b"))
        else {
            cleanup(&mut kids);
            panic!("spawned m12 kitty windows not found in snapshot");
        };
        let out = snap
            .outputs
            .iter()
            .find(|o| o.name == a.output)
            .expect("window's output present in snapshot")
            .geometry;

        // Tile a left, b right; halves of the usable area.
        step!(
            &mut kids,
            "tile a left",
            backend.act(
                &a.id,
                WindowAction::Tile {
                    edge: TileEdge::Left
                }
            )
        );
        step!(
            &mut kids,
            "tile b right",
            backend.act(
                &b.id,
                WindowAction::Tile {
                    edge: TileEdge::Right
                }
            )
        );
        tokio::time::sleep(settle).await;
        let snap = step!(&mut kids, "snapshot after tiling", backend.snapshot());
        let (ga, gb) = (
            find(&snap, "palette-m12-a").unwrap().geometry,
            find(&snap, "palette-m12-b").unwrap().geometry,
        );
        eprintln!("tiled: a={ga:?} b={gb:?} output={out:?}");
        let mid = out.x + out.w / 2;
        assert!(
            ga.x >= out.x - 2 && ga.x + ga.w <= mid + 2,
            "a should sit in the left half: {ga:?} vs mid {mid}"
        );
        assert!(
            gb.x >= mid - 2 && gb.x + gb.w <= out.x + out.w + 2,
            "b should sit in the right half: {gb:?} vs mid {mid}"
        );

        // Swap: the two frames exchange (±2 px).
        step!(
            &mut kids,
            "swap a<->b",
            backend.act(
                &a.id,
                WindowAction::Swap {
                    other_id: b.id.clone()
                }
            )
        );
        tokio::time::sleep(settle).await;
        let snap = step!(&mut kids, "snapshot after swap", backend.snapshot());
        let (sa, sb) = (
            find(&snap, "palette-m12-a").unwrap().geometry,
            find(&snap, "palette-m12-b").unwrap().geometry,
        );
        eprintln!("swapped: a={sa:?} b={sb:?}");
        let close = |p: Rect, q: Rect| {
            (p.x - q.x).abs() <= 2
                && (p.y - q.y).abs() <= 2
                && (p.w - q.w).abs() <= 2
                && (p.h - q.h).abs() <= 2
        };
        assert!(close(sa, gb), "a should now hold b's old frame");
        assert!(close(sb, ga), "b should now hold a's old frame");

        // Opacity 80 then back to 100 (no snapshot field to assert on;
        // exercised for the round trip).
        step!(
            &mut kids,
            "opacity a 80",
            backend.act(&a.id, WindowAction::Opacity { percent: 80 })
        );
        step!(
            &mut kids,
            "opacity a 100",
            backend.act(&a.id, WindowAction::Opacity { percent: 100 })
        );

        // Fullscreen on/off, asserted through the snapshot field.
        step!(
            &mut kids,
            "fullscreen a on",
            backend.act(&a.id, WindowAction::ToggleFullscreen)
        );
        tokio::time::sleep(settle).await;
        let snap = step!(&mut kids, "snapshot fullscreen", backend.snapshot());
        assert!(find(&snap, "palette-m12-a").unwrap().fullscreen);
        step!(
            &mut kids,
            "fullscreen a off",
            backend.act(&a.id, WindowAction::ToggleFullscreen)
        );
        tokio::time::sleep(settle).await;
        let snap = step!(&mut kids, "snapshot unfullscreen", backend.snapshot());
        assert!(!find(&snap, "palette-m12-a").unwrap().fullscreen);

        // Float is a no-op on an already-floating window; just round-trip.
        step!(
            &mut kids,
            "float a",
            backend.act(&a.id, WindowAction::Float)
        );

        // Pin: desktop Some ↔ None.
        assert!(find(&snap, "palette-m12-a").unwrap().desktop.is_some());
        step!(
            &mut kids,
            "pin a",
            backend.act(&a.id, WindowAction::TogglePin)
        );
        tokio::time::sleep(settle).await;
        let snap = step!(&mut kids, "snapshot pinned", backend.snapshot());
        assert_eq!(find(&snap, "palette-m12-a").unwrap().desktop, None);
        step!(
            &mut kids,
            "unpin a",
            backend.act(&a.id, WindowAction::TogglePin)
        );
        tokio::time::sleep(settle).await;
        let snap = step!(&mut kids, "snapshot unpinned", backend.snapshot());
        assert!(find(&snap, "palette-m12-a").unwrap().desktop.is_some());

        // Workspace hop (only when a second workspace exists).
        if snap.workspaces >= 2 {
            let home = snap.current_workspace;
            step!(
                &mut kids,
                "move b to workspace 2",
                backend.act(&b.id, WindowAction::MoveToWorkspace { index: 2 })
            );
            tokio::time::sleep(settle).await;
            let snap = step!(&mut kids, "snapshot ws-move", backend.snapshot());
            assert_eq!(find(&snap, "palette-m12-b").unwrap().desktop, Some(2));
            step!(
                &mut kids,
                "move b back",
                backend.act(&b.id, WindowAction::MoveToWorkspace { index: home })
            );
            step!(&mut kids, "switch workspace 2", backend.switch_workspace(2));
            tokio::time::sleep(settle).await;
            let snap = step!(&mut kids, "snapshot ws-switch", backend.snapshot());
            assert_eq!(snap.current_workspace, 2);
            step!(
                &mut kids,
                "switch workspace back",
                backend.switch_workspace(home)
            );
        } else {
            eprintln!("only one workspace; skipping workspace hop");
            // Out-of-range must fail in-script, not silently pass.
            let err = backend
                .act(&b.id, WindowAction::MoveToWorkspace { index: 99 })
                .await
                .unwrap_err();
            eprintln!("move to workspace 99 → {err}");
            assert!(matches!(err, WindowError::Backend(msg) if msg.contains("no-such-workspace")));
        }

        // SetFrame round trip (atomic move+resize).
        step!(
            &mut kids,
            "set frame a",
            backend.act(
                &a.id,
                WindowAction::SetFrame {
                    x: out.x + 40,
                    y: out.y + 40,
                    w: 900,
                    h: 620,
                }
            )
        );
        tokio::time::sleep(settle).await;
        let snap = step!(&mut kids, "snapshot set-frame", backend.snapshot());
        let g = find(&snap, "palette-m12-a").unwrap().geometry;
        eprintln!(
            "set-frame result: {g:?} (asked {},{} 900x620)",
            out.x + 40,
            out.y + 40
        );

        for (label, id) in [("close a", &a.id), ("close b", &b.id)] {
            step!(&mut kids, label, backend.act(id, WindowAction::Close));
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
        cleanup(&mut kids);
        eprintln!("--- m12 phase done ---");
    }
}
