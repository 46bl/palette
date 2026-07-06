//! JS templates for the one-shot KWin script cycle, plus the injection
//! guard that keeps hostile text out of them.
//!
//! Substitution model: templates contain `{NAME}` placeholders where NAME
//! is uppercase ASCII (`[A-Z_]+`) — a shape that never occurs in the JS
//! itself. The **only** values ever substituted are:
//!
//! - `{SVC}`  — our unique DBus connection name, charset-validated
//!   against `^[A-Za-z0-9._:-]+$`;
//! - `{ID}`   — a window id re-serialized through [`uuid::Uuid`], so its
//!   charset is fixed hex-and-hyphens by construction;
//! - `{ID2}`  — the second window id of a swap, same [`uuid::Uuid`]
//!   round trip as `{ID}`;
//! - `{OUT}`  — an output connector name, charset-validated against
//!   `^[A-Za-z0-9-]+$` (empty only for the center-on-current-output
//!   fallback);
//! - `{X}`/`{Y}`/`{W}`/`{H}` — integers formatted by us;
//! - `{PCT}`  — an opacity percent, bounded to 10–100 before rendering;
//! - `{N}`    — a 1-based workspace index (`0` refused Rust-side; the
//!   upper bound is checked in-script against the live desktop count);
//! - `{COL}`/`{ROW}`/`{COLS}`/`{ROWS}` — tile-grid constants derived from
//!   the fixed [`TileEdge`] enum, never from user text.
//!
//! User-typed text NEVER enters a script: window/output matching happens
//! Rust-side and only the validated results above are embedded.
//! [`substitute`] additionally fails closed if any placeholder survives
//! substitution.

use uuid::Uuid;

use super::kwin::parse_window_uuid;
use super::{TileEdge, WindowAction, WindowError};

/// Object path the bridge object is served at (see `kwin.rs`); baked into
/// the templates below and pinned by a test.
pub(crate) const BRIDGE_PATH: &str = "/org/palette/KWinBridge";
/// Bridge interface name; baked into the templates below.
pub(crate) const BRIDGE_IFACE: &str = "org.palette.KWinBridge1";

/// Snapshot script. Feature-detects `workspace.stackingOrder` (KWin ≥ 5.21;
/// falls back to `windowList()` order) and walks it top-of-stack first, so
/// the emitted window order is MRU-ish. Filters to ordinary windows only.
/// Everything is wrapped in try/catch because KWin script errors otherwise
/// vanish into the journal — the `Error` bridge call is the only way the
/// caller ever learns about them.
const QUERY_TEMPLATE: &str = r#"(function () {
    function ok(payload) { callDBus("{SVC}", "/org/palette/KWinBridge", "org.palette.KWinBridge1", "Result", payload); }
    function err(payload) { callDBus("{SVC}", "/org/palette/KWinBridge", "org.palette.KWinBridge1", "Error", payload); }
    try {
        var wins = workspace.stackingOrder ? workspace.stackingOrder : workspace.windowList();
        var out = [];
        for (var i = wins.length - 1; i >= 0; --i) {
            var w = wins[i];
            if (!w.normalWindow || w.skipTaskbar || w.specialWindow) { continue; }
            var desk = null;
            if (w.desktops && w.desktops.length > 0) {
                var di = workspace.desktops.indexOf(w.desktops[0]);
                if (di >= 0) { desk = di + 1; }
            }
            out.push({
                id: String(w.internalId),
                title: String(w.caption),
                class: String(w.resourceClass),
                pid: w.pid,
                output: w.output ? String(w.output.name) : "",
                x: w.frameGeometry.x,
                y: w.frameGeometry.y,
                w: w.frameGeometry.width,
                h: w.frameGeometry.height,
                minimized: !!w.minimized,
                active: !!w.active,
                keepAbove: !!w.keepAbove,
                desktop: desk,
                fullscreen: !!w.fullScreen
            });
        }
        var activeName = workspace.activeScreen ? String(workspace.activeScreen.name) : "";
        var screens = [];
        for (var j = 0; j < workspace.screens.length; ++j) {
            var s = workspace.screens[j];
            screens.push({
                name: String(s.name),
                x: s.geometry.x,
                y: s.geometry.y,
                w: s.geometry.width,
                h: s.geometry.height,
                active: String(s.name) == activeName
            });
        }
        ok(JSON.stringify({
            windows: out,
            outputs: screens,
            workspaces: workspace.desktops.length,
            currentWorkspace: workspace.desktops.indexOf(workspace.currentDesktop) + 1
        }));
    } catch (e) {
        err(String(e));
    }
})();
"#;

/// Action script. Looks the window up by `internalId` — KWin's QUuid
/// stringifies in braced form, hence the `"{{ID}}"` comparison rendering
/// to `"{<uuid>}"` — then runs one substituted `{BODY}` from the fixed set
/// in [`action_body`].
const ACTION_TEMPLATE: &str = r#"(function () {
    function ok(payload) { callDBus("{SVC}", "/org/palette/KWinBridge", "org.palette.KWinBridge1", "Result", payload); }
    function err(payload) { callDBus("{SVC}", "/org/palette/KWinBridge", "org.palette.KWinBridge1", "Error", payload); }
    try {
        var list = workspace.windowList();
        for (var i = 0; i < list.length; ++i) {
            var w = list[i];
            if (String(w.internalId) != "{{ID}}") { continue; }
            {BODY}
            ok("ok");
            return;
        }
        err("window-not-found:{ID}");
    } catch (e) {
        err(String(e));
    }
})();
"#;

/// Move/resize use kdotool's KWin 6 idiom: copy `frameGeometry` into a
/// plain object, mutate, assign back (in-place mutation of the QRectF
/// wrapper does not reliably propagate).
const BODY_MOVE_TO: &str =
    "var g = Object.assign({}, w.frameGeometry); g.x = {X}; g.y = {Y}; w.frameGeometry = g;";

const BODY_RESIZE: &str = "var g = Object.assign({}, w.frameGeometry); g.width = {W}; g.height = {H}; w.frameGeometry = g;";

/// `{OUT}` may render empty here: no screen matches, so the window's own
/// output is used — that *is* the center-on-current-output behavior.
const BODY_CENTER: &str = "var s = null; var scr = workspace.screens; \
for (var j = 0; j < scr.length; ++j) { if (String(scr[j].name) == \"{OUT}\") { s = scr[j]; } } \
if (s == null) { s = w.output; } \
var g = Object.assign({}, w.frameGeometry); \
g.x = Math.round(s.geometry.x + (s.geometry.width - g.width) / 2); \
g.y = Math.round(s.geometry.y + (s.geometry.height - g.height) / 2); \
w.frameGeometry = g;";

const BODY_MOVE_TO_OUTPUT: &str = "var s = null; var scr = workspace.screens; \
for (var j = 0; j < scr.length; ++j) { if (String(scr[j].name) == \"{OUT}\") { s = scr[j]; } } \
if (s == null) { err(\"output-not-found:{OUT}\"); return; } \
workspace.sendClientToScreen(w, s);";

const BODY_FULLSCREEN: &str = "w.fullScreen = !w.fullScreen;";

/// Verified live (KWin 6.7.2): `w.opacity` is a plain 0..1 double that
/// applies synchronously. `{PCT}` is an integer bounded to 10–100.
const BODY_OPACITY: &str = "w.opacity = {PCT} / 100;";

/// KWin 6 models on-all-desktops as an empty `desktops` list (verified
/// live: assigning `[]` flips `onAllDesktops` to true and back).
const BODY_PIN: &str = "if (w.desktops.length == 0) { w.desktops = [workspace.currentDesktop]; } \
else { w.desktops = []; }";

/// Back to a floating frame: exit fullscreen, un-maximize (maximizeMode
/// bits 1|2), and detach from any KWin tile (verified live: `w.tile` is
/// null-assignable on 6.7.2).
const BODY_FLOAT: &str = "w.fullScreen = false; \
if ((w.maximizeMode & 3) != 0) { w.setMaximize(false, false); } \
if (typeof w.tile !== \"undefined\" && w.tile) { w.tile = null; }";

const BODY_MOVE_TO_WORKSPACE: &str = "var d = workspace.desktops; \
if ({N} < 1 || {N} > d.length) { err(\"no-such-workspace:{N}\"); return; } \
w.desktops = [d[{N} - 1]];";

const BODY_SET_FRAME: &str = "var g = Object.assign({}, w.frameGeometry); \
g.x = {X}; g.y = {Y}; g.width = {W}; g.height = {H}; w.frameGeometry = g;";

/// Tile to a half/quarter of the usable area of the window's *current*
/// output. The usable area is compositor knowledge: KWin 6 exposes it via
/// `workspace.clientArea(KWin.PlacementArea, w)` (verified live on 6.7.2
/// — feature-detected with a raw-output-geometry fallback anyway). The
/// grid constants come from the fixed [`TileEdge`] set, never user text.
/// Fullscreen/maximize are dropped first or the frame assignment would
/// not stick.
const BODY_TILE: &str = "var area = (typeof workspace.clientArea === \"function\") \
? workspace.clientArea(KWin.PlacementArea, w) : w.output.geometry; \
if (w.fullScreen) { w.fullScreen = false; } \
if ((w.maximizeMode & 3) != 0) { w.setMaximize(false, false); } \
var tw = Math.floor(area.width / {COLS}); var th = Math.floor(area.height / {ROWS}); \
var g = Object.assign({}, w.frameGeometry); \
g.x = area.x + {COL} * tw; g.y = area.y + {ROW} * th; \
g.width = tw; g.height = th; \
w.frameGeometry = g;";

/// Swap needs a second window lookup, so it gets its own template instead
/// of an [`ACTION_TEMPLATE`] body. Both geometries are copied before
/// either assignment (assigning `a.frameGeometry = b.frameGeometry`
/// directly would read `b`'s already-clobbered rect on the second swap
/// leg).
const SWAP_TEMPLATE: &str = r#"(function () {
    function ok(payload) { callDBus("{SVC}", "/org/palette/KWinBridge", "org.palette.KWinBridge1", "Result", payload); }
    function err(payload) { callDBus("{SVC}", "/org/palette/KWinBridge", "org.palette.KWinBridge1", "Error", payload); }
    try {
        var list = workspace.windowList();
        var a = null; var b = null;
        for (var i = 0; i < list.length; ++i) {
            var w = list[i];
            if (String(w.internalId) == "{{ID}}") { a = w; }
            if (String(w.internalId) == "{{ID2}}") { b = w; }
        }
        if (a === null) { err("window-not-found:{ID}"); return; }
        if (b === null) { err("window-not-found:{ID2}"); return; }
        var ga = Object.assign({}, a.frameGeometry);
        var gb = Object.assign({}, b.frameGeometry);
        a.frameGeometry = gb;
        b.frameGeometry = ga;
        ok("ok");
    } catch (e) {
        err(String(e));
    }
})();
"#;

/// Workspace switch involves no window lookup at all — its own template.
/// The upper bound is checked in-script against the live desktop count;
/// index 0 never renders (refused in [`render_switch_workspace`]).
const SWITCH_WORKSPACE_TEMPLATE: &str = r#"(function () {
    function ok(payload) { callDBus("{SVC}", "/org/palette/KWinBridge", "org.palette.KWinBridge1", "Result", payload); }
    function err(payload) { callDBus("{SVC}", "/org/palette/KWinBridge", "org.palette.KWinBridge1", "Error", payload); }
    try {
        var d = workspace.desktops;
        if ({N} < 1 || {N} > d.length) { err("no-such-workspace:{N}"); return; }
        workspace.currentDesktop = d[{N} - 1];
        ok("ok");
    } catch (e) {
        err(String(e));
    }
})();
"#;

/// Render the snapshot script for our bridge at `bus` (unique name).
pub(crate) fn render_query(bus: &str) -> Result<String, WindowError> {
    validate_bus_name(bus)?;
    substitute(QUERY_TEMPLATE, &[("SVC", bus)])
}

/// Render an action script. `id` is already a parsed [`Uuid`], so its
/// serialization is injection-proof by type. A swap's `other_id` goes
/// through the same [`Uuid`] round trip before anything renders.
pub(crate) fn render_action(
    bus: &str,
    id: &Uuid,
    action: &WindowAction,
) -> Result<String, WindowError> {
    validate_bus_name(bus)?;
    let id = id.as_hyphenated().to_string();
    if let WindowAction::Swap { other_id } = action {
        let other = parse_window_uuid(other_id)?.as_hyphenated().to_string();
        if other == id {
            return Err(WindowError::Backend(
                "cannot swap a window with itself".into(),
            ));
        }
        return substitute(SWAP_TEMPLATE, &[("SVC", bus), ("ID", &id), ("ID2", &other)]);
    }
    let body = action_body(action)?;
    substitute(
        ACTION_TEMPLATE,
        &[("SVC", bus), ("ID", &id), ("BODY", &body)],
    )
}

/// Render the workspace-switch script (no window lookup). Index 0 can
/// never be a 1-based workspace, so it is refused before rendering; the
/// upper bound is checked in-script against the live desktop count.
pub(crate) fn render_switch_workspace(bus: &str, index: u32) -> Result<String, WindowError> {
    validate_bus_name(bus)?;
    if index == 0 {
        return Err(WindowError::Backend(
            "workspace indices are 1-based; 0 is not a workspace".into(),
        ));
    }
    substitute(
        SWITCH_WORKSPACE_TEMPLATE,
        &[("SVC", bus), ("N", &index.to_string())],
    )
}

/// The fixed action-body set. Only integers and charset-validated output
/// names are ever substituted into these.
fn action_body(action: &WindowAction) -> Result<String, WindowError> {
    Ok(match action {
        WindowAction::Focus => "w.minimized = false; workspace.activeWindow = w;".into(),
        WindowAction::Close => "w.closeWindow();".into(),
        WindowAction::ToggleMinimize => "w.minimized = !w.minimized;".into(),
        // kdotool's KWin 6 idiom: maximizeMode bit 1 = vertical, bit 2 =
        // horizontal; 3 = fully maximized.
        WindowAction::ToggleMaximize => {
            "var full = (w.maximizeMode & 3) == 3; w.setMaximize(!full, !full);".into()
        }
        WindowAction::ToggleKeepAbove => "w.keepAbove = !w.keepAbove;".into(),
        WindowAction::MoveTo { x, y } => substitute(
            BODY_MOVE_TO,
            &[("X", &x.to_string()), ("Y", &y.to_string())],
        )?,
        WindowAction::Resize { w, h } => {
            if *w == 0 || *h == 0 {
                return Err(WindowError::Backend(
                    "resize dimensions must be positive".into(),
                ));
            }
            substitute(BODY_RESIZE, &[("W", &w.to_string()), ("H", &h.to_string())])?
        }
        WindowAction::Center { output } => {
            let out = match output {
                Some(name) => {
                    validate_output_name(name)?;
                    name.as_str()
                }
                None => "",
            };
            substitute(BODY_CENTER, &[("OUT", out)])?
        }
        WindowAction::MoveToOutput { output } => {
            validate_output_name(output)?;
            substitute(BODY_MOVE_TO_OUTPUT, &[("OUT", output)])?
        }
        WindowAction::ToggleFullscreen => BODY_FULLSCREEN.into(),
        WindowAction::Float => BODY_FLOAT.into(),
        WindowAction::TogglePin => BODY_PIN.into(),
        WindowAction::Opacity { percent } => {
            if !(10..=100).contains(percent) {
                return Err(WindowError::Backend(format!(
                    "opacity {percent}% out of range (10–100)"
                )));
            }
            substitute(BODY_OPACITY, &[("PCT", &percent.to_string())])?
        }
        WindowAction::SetFrame { x, y, w, h } => {
            if *w == 0 || *h == 0 {
                return Err(WindowError::Backend(
                    "frame dimensions must be positive".into(),
                ));
            }
            substitute(
                BODY_SET_FRAME,
                &[
                    ("X", &x.to_string()),
                    ("Y", &y.to_string()),
                    ("W", &w.to_string()),
                    ("H", &h.to_string()),
                ],
            )?
        }
        WindowAction::MoveToWorkspace { index } => {
            if *index == 0 {
                return Err(WindowError::Backend(
                    "workspace indices are 1-based; 0 is not a workspace".into(),
                ));
            }
            substitute(BODY_MOVE_TO_WORKSPACE, &[("N", &index.to_string())])?
        }
        WindowAction::Tile { edge } => {
            let (col, row, cols, rows) = tile_grid(*edge);
            substitute(
                BODY_TILE,
                &[
                    ("COL", &col.to_string()),
                    ("ROW", &row.to_string()),
                    ("COLS", &cols.to_string()),
                    ("ROWS", &rows.to_string()),
                ],
            )?
        }
        // Swap renders through its own template in `render_action`.
        WindowAction::Swap { .. } => {
            return Err(WindowError::Backend(
                "swap does not render as a single-window body".into(),
            ));
        }
    })
}

/// Fixed tile-grid constants per edge: (column, row, columns, rows).
/// Halves use a 2×1 / 1×2 grid, quarters 2×2 — every value is 0/1/2, so
/// nothing user-controlled can ever be substituted.
fn tile_grid(edge: TileEdge) -> (u8, u8, u8, u8) {
    match edge {
        TileEdge::Left => (0, 0, 2, 1),
        TileEdge::Right => (1, 0, 2, 1),
        TileEdge::Top => (0, 0, 1, 2),
        TileEdge::Bottom => (0, 1, 1, 2),
        TileEdge::TopLeft => (0, 0, 2, 2),
        TileEdge::TopRight => (1, 0, 2, 2),
        TileEdge::BottomLeft => (0, 1, 2, 2),
        TileEdge::BottomRight => (1, 1, 2, 2),
    }
}

/// Replace `{NAME}` placeholders, then fail closed if any placeholder
/// shape survives — a template/variable mismatch must never ship a script
/// with a hole in it.
fn substitute(template: &str, vars: &[(&str, &str)]) -> Result<String, WindowError> {
    let mut script = template.to_string();
    for (name, value) in vars {
        script = script.replace(&format!("{{{name}}}"), value);
    }
    if let Some(name) = find_leftover_placeholder(&script) {
        return Err(WindowError::Backend(format!(
            "unsubstituted placeholder {{{name}}} in KWin script template"
        )));
    }
    Ok(script)
}

/// Find a `{NAME}` (NAME = `[A-Z_]+`) placeholder shape, if any survives.
/// JS braces never match: blocks/object literals are not followed by an
/// uppercase run terminated by `}`.
fn find_leftover_placeholder(script: &str) -> Option<&str> {
    let bytes = script.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'{' {
            continue;
        }
        let start = i + 1;
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_uppercase() || bytes[end] == b'_') {
            end += 1;
        }
        if end > start && bytes.get(end) == Some(&b'}') {
            return Some(&script[start..end]);
        }
    }
    None
}

/// A DBus name we are willing to embed in a script: `^[A-Za-z0-9._:-]+$`.
pub(crate) fn validate_bus_name(name: &str) -> Result<(), WindowError> {
    let ok = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(WindowError::Backend(format!(
            "refusing to embed bus name {name:?} in a KWin script"
        )))
    }
}

/// An output connector name we are willing to embed: `^[A-Za-z0-9-]+$`.
fn validate_output_name(name: &str) -> Result<(), WindowError> {
    let ok = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(WindowError::Backend(format!(
            "refusing to embed output name {name:?} in a KWin script"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUS: &str = ":1.42";

    fn uuid() -> Uuid {
        Uuid::parse_str("a1b2c3d4-e5f6-4890-abcd-ef0123456789").unwrap()
    }

    #[test]
    fn query_renders_clean_with_valid_bus_name() {
        let js = render_query(BUS).unwrap();
        assert!(js.contains(r#"callDBus(":1.42""#));
        assert!(js.contains(BRIDGE_PATH));
        assert!(js.contains(BRIDGE_IFACE));
        assert!(js.contains("workspace.stackingOrder"));
        // Snapshot extensions: per-window desktop/fullscreen and the
        // top-level workspace fields.
        assert!(js.contains("desktop: desk"));
        assert!(js.contains("fullscreen: !!w.fullScreen"));
        assert!(js.contains("workspaces: workspace.desktops.length"));
        assert!(js.contains("workspace.desktops.indexOf(workspace.currentDesktop) + 1"));
        assert_eq!(find_leftover_placeholder(&js), None);
    }

    #[test]
    fn hostile_bus_names_are_rejected() {
        for bus in [r#":1.42");evil("#, "a b", "svc\"", "", "x;y", "{SVC}"] {
            assert!(
                render_query(bus).is_err(),
                "bus name {bus:?} should be rejected"
            );
            assert!(
                render_action(bus, &uuid(), &WindowAction::Focus).is_err(),
                "bus name {bus:?} should be rejected for actions too"
            );
        }
    }

    #[test]
    fn action_compares_the_braced_uuid_and_reports_the_bare_one() {
        let js = render_action(BUS, &uuid(), &WindowAction::Close).unwrap();
        // QUuid stringifies braced; the not-found marker carries the bare id.
        assert!(js.contains(r#""{a1b2c3d4-e5f6-4890-abcd-ef0123456789}""#));
        assert!(js.contains("window-not-found:a1b2c3d4-e5f6-4890-abcd-ef0123456789"));
        assert!(js.contains("w.closeWindow();"));
        assert_eq!(find_leftover_placeholder(&js), None);
    }

    #[test]
    fn every_action_variant_renders_its_expected_body() {
        let cases: &[(WindowAction, &str)] = &[
            (WindowAction::Focus, "workspace.activeWindow = w;"),
            (WindowAction::Close, "w.closeWindow();"),
            (WindowAction::ToggleMinimize, "w.minimized = !w.minimized;"),
            (WindowAction::ToggleMaximize, "w.setMaximize(!full, !full);"),
            (WindowAction::ToggleKeepAbove, "w.keepAbove = !w.keepAbove;"),
            (
                WindowAction::MoveTo { x: -100, y: 50 },
                "g.x = -100; g.y = 50;",
            ),
            (
                WindowAction::Resize { w: 1200, h: 800 },
                "g.width = 1200; g.height = 800;",
            ),
            (
                WindowAction::Center {
                    output: Some("DP-2".into()),
                },
                r#"String(scr[j].name) == "DP-2""#,
            ),
            (
                WindowAction::MoveToOutput {
                    output: "DP-2".into(),
                },
                "workspace.sendClientToScreen(w, s);",
            ),
            (
                WindowAction::ToggleFullscreen,
                "w.fullScreen = !w.fullScreen;",
            ),
            (WindowAction::Float, "w.tile = null;"),
            (
                WindowAction::TogglePin,
                "if (w.desktops.length == 0) { w.desktops = [workspace.currentDesktop]; }",
            ),
            (
                WindowAction::Opacity { percent: 80 },
                "w.opacity = 80 / 100;",
            ),
            (
                WindowAction::SetFrame {
                    x: -10,
                    y: 20,
                    w: 800,
                    h: 600,
                },
                "g.x = -10; g.y = 20; g.width = 800; g.height = 600;",
            ),
            (
                WindowAction::MoveToWorkspace { index: 5 },
                "if (5 < 1 || 5 > d.length) { err(\"no-such-workspace:5\"); return; } w.desktops = [d[5 - 1]];",
            ),
        ];
        for (action, expected) in cases {
            let js = render_action(BUS, &uuid(), action).unwrap();
            assert!(
                js.contains(expected),
                "{action:?} should render {expected:?}\n{js}"
            );
            assert_eq!(
                find_leftover_placeholder(&js),
                None,
                "leftover in {action:?}"
            );
        }
    }

    #[test]
    fn every_tile_edge_renders_its_grid_constants() {
        use TileEdge::*;
        let cases: &[(TileEdge, &str)] = &[
            (Left, "g.x = area.x + 0 * tw; g.y = area.y + 0 * th;"),
            (Right, "g.x = area.x + 1 * tw; g.y = area.y + 0 * th;"),
            (Top, "Math.floor(area.height / 2)"),
            (Bottom, "g.y = area.y + 1 * th;"),
            (TopLeft, "g.x = area.x + 0 * tw; g.y = area.y + 0 * th;"),
            (TopRight, "g.x = area.x + 1 * tw; g.y = area.y + 0 * th;"),
            (BottomLeft, "g.x = area.x + 0 * tw; g.y = area.y + 1 * th;"),
            (BottomRight, "g.x = area.x + 1 * tw; g.y = area.y + 1 * th;"),
        ];
        for (edge, expected) in cases {
            let js = render_action(BUS, &uuid(), &WindowAction::Tile { edge: *edge }).unwrap();
            assert!(
                js.contains("workspace.clientArea(KWin.PlacementArea, w)"),
                "tile must use the usable client area"
            );
            assert!(
                js.contains("w.output.geometry"),
                "tile must keep the raw-output fallback"
            );
            assert!(
                js.contains(expected),
                "{edge:?}: missing {expected:?}\n{js}"
            );
            assert_eq!(find_leftover_placeholder(&js), None, "leftover in {edge:?}");
        }
        // Halves divide only one axis; quarters divide both.
        let left = render_action(BUS, &uuid(), &WindowAction::Tile { edge: Left }).unwrap();
        assert!(left.contains("area.width / 2") && left.contains("area.height / 1"));
        let br = render_action(BUS, &uuid(), &WindowAction::Tile { edge: BottomRight }).unwrap();
        assert!(br.contains("area.width / 2") && br.contains("area.height / 2"));
    }

    #[test]
    fn swap_renders_both_braced_uuids_via_its_own_template() {
        let other = "b2c3d4e5-f607-4890-abcd-ef0123456789";
        let js = render_action(
            BUS,
            &uuid(),
            &WindowAction::Swap {
                other_id: other.to_string(),
            },
        )
        .unwrap();
        assert!(js.contains(r#""{a1b2c3d4-e5f6-4890-abcd-ef0123456789}""#));
        assert!(js.contains(&format!(r#""{{{other}}}""#)));
        assert!(js.contains("window-not-found:a1b2c3d4-e5f6-4890-abcd-ef0123456789"));
        assert!(js.contains(&format!("window-not-found:{other}")));
        assert!(js.contains("a.frameGeometry = gb;") && js.contains("b.frameGeometry = ga;"));
        assert_eq!(find_leftover_placeholder(&js), None);
    }

    #[test]
    fn swap_rejects_hostile_or_self_other_ids_before_render() {
        for other in [
            r#""});evil()//"#,
            "not-a-uuid",
            "",
            "a1b2c3d4-e5f6-4890-abcd-ef0123456789; drop",
        ] {
            let action = WindowAction::Swap {
                other_id: other.to_string(),
            };
            assert!(
                render_action(BUS, &uuid(), &action).is_err(),
                "{other:?} should be rejected"
            );
        }
        // Swapping a window with itself is refused too.
        let this = uuid().as_hyphenated().to_string();
        assert!(render_action(BUS, &uuid(), &WindowAction::Swap { other_id: this }).is_err());
    }

    #[test]
    fn out_of_range_opacity_is_rejected_at_render_time() {
        for pct in [0u8, 5, 9, 101, 255] {
            assert!(
                render_action(BUS, &uuid(), &WindowAction::Opacity { percent: pct }).is_err(),
                "opacity {pct} should be rejected"
            );
        }
        for pct in [10u8, 50, 100] {
            assert!(render_action(BUS, &uuid(), &WindowAction::Opacity { percent: pct }).is_ok());
        }
    }

    #[test]
    fn workspace_index_zero_is_rejected_rust_side() {
        assert!(render_action(BUS, &uuid(), &WindowAction::MoveToWorkspace { index: 0 }).is_err());
        assert!(render_switch_workspace(BUS, 0).is_err());
    }

    #[test]
    fn zero_frame_dimensions_are_rejected() {
        for (w, h) in [(0, 600), (900, 0), (0, 0)] {
            let action = WindowAction::SetFrame { x: 0, y: 0, w, h };
            assert!(render_action(BUS, &uuid(), &action).is_err());
        }
    }

    #[test]
    fn switch_workspace_renders_without_window_lookup() {
        let js = render_switch_workspace(BUS, 3).unwrap();
        assert!(js.contains("workspace.currentDesktop = d[3 - 1];"));
        assert!(js.contains("no-such-workspace:3"));
        assert!(
            !js.contains("windowList"),
            "switch-workspace must not look windows up"
        );
        assert_eq!(find_leftover_placeholder(&js), None);
        // The hostile-bus guard applies here too.
        assert!(render_switch_workspace(r#":1.42");evil("#, 3).is_err());
    }

    #[test]
    fn center_without_output_falls_back_to_the_windows_own_output() {
        let js = render_action(BUS, &uuid(), &WindowAction::Center { output: None }).unwrap();
        // The name comparison renders against the empty string (matches no
        // screen), and the fallback branch is present.
        assert!(js.contains(r#"String(scr[j].name) == """#));
        assert!(js.contains("if (s == null) { s = w.output; }"));
        assert_eq!(find_leftover_placeholder(&js), None);
    }

    #[test]
    fn hostile_output_names_are_rejected() {
        for out in ["DP 1", "DP-1\");evil(", "", "a;b", "\"", "DP_1{X}"] {
            let center = WindowAction::Center {
                output: Some(out.to_string()),
            };
            let send = WindowAction::MoveToOutput {
                output: out.to_string(),
            };
            assert!(
                render_action(BUS, &uuid(), &center).is_err(),
                "{out:?} accepted for center"
            );
            assert!(
                render_action(BUS, &uuid(), &send).is_err(),
                "{out:?} accepted for send"
            );
        }
    }

    #[test]
    fn zero_resize_dimensions_are_rejected() {
        for (w, h) in [(0, 600), (900, 0), (0, 0)] {
            assert!(render_action(BUS, &uuid(), &WindowAction::Resize { w, h }).is_err());
        }
    }

    #[test]
    fn substitution_fails_closed_on_leftover_placeholders() {
        let err = substitute("a {SVC} b {MISSING} c", &[("SVC", "x")]).unwrap_err();
        assert!(err.to_string().contains("MISSING"), "{err}");
        // JS-brace shapes are not placeholders.
        assert_eq!(
            find_leftover_placeholder("Object.assign({}, x); if (a) { b(); }"),
            None
        );
        assert_eq!(find_leftover_placeholder("var q = { X: 1 };"), None);
        assert_eq!(find_leftover_placeholder("{OUT}"), Some("OUT"));
    }
}
