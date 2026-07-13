//! Window provider (`win`, `focus`, `move`, `center`, `resize`, `tile`,
//! `fullscreen`, `float`, `pin`, `opacity`, `workspace`, `swap`, `close`,
//! `minimize`, `layout`, plus unprefixed).
//!
//! Lists compositor windows from a short-lived snapshot (1 s TTL — one
//! palette-open granularity) taken through the platform
//! [`WindowBackend`]; per-keystroke work is pure in-process fuzzy ranking
//! against that cache. Without a detected backend the provider stays
//! registered but inert: empty results, never errors.
//!
//! # Item-id scheme
//!
//! Rows carry the target window's backend id — a canonical uuid (KWin)
//! or a `0x…` window address (Hyprland); `<uuid>` below stands for
//! either — plus, when the typed command already contains the action's
//! arguments, an encoded pending action:
//!
//! ```text
//! windows:<uuid>                       plain row (focus/close/… actions)
//! windows:<uuid>#center:<output>       center on a named output
//! windows:<uuid>#move:<x>,<y>          move to coordinates
//! windows:<uuid>#move-output:<name>    send to an output
//! windows:<uuid>#resize:<w>x<h>        resize
//! windows:<uuid>#tile:<edge>           tile (edge from the fixed set)
//! windows:<uuid>#fullscreen            toggle fullscreen
//! windows:<uuid>#float                 back to a floating frame
//! windows:<uuid>#pin                   toggle show-on-all-workspaces
//! windows:<uuid>#opacity:<pct>         set opacity (10–100)
//! windows:<uuid>#workspace:<n>         move to workspace n (1-based)
//! windows:<uuid>#swap:<uuid2>          swap frames with another window
//! windows:ws:<n>                       switch to workspace n (no window)
//! windows:layout:<verb>:<name>         layout row (apply|save|remove)
//! windows:hint                         inert row; its only action is a
//!                                      no-op that keeps the palette open
//! ```
//!
//! The fragment is *display-derived, not trusted*: [`Self::execute`]
//! strictly re-validates every part (window-id shape, integer args,
//! edges from the fixed set, layout-name charset, output charset
//! `^[A-Za-z0-9-]+$`) and rejects any id/action combination it did not
//! itself produce. User text never reaches the compositor — the backend
//! re-validates ids (uuids through `uuid::Uuid`, addresses against the
//! exact `0x` hex shape) and charset-checks output names again before
//! embedding anything in a script or dispatch command.
//!
//! # Layouts
//!
//! `layout save <name>` captures the current arrangement into the usage
//! store as an opaque JSON spec (see [`LayoutSpec`]): per window its
//! class, workspace, output, and geometry *relative to that output's
//! rect*, plus fullscreen/minimized flags. Apply matches spec entries to
//! live windows by class (case-insensitive, both sides grouped and zipped
//! in order, MRU on the live side) and replays workspace → frame →
//! fullscreen → minimize per window; unmatched entries are skipped.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use palette_core::{
    Action, ExecOutcome, ExecuteRequest, IconHint, Prefix, Provider, ProviderError, QueryContext,
    ResultItem, fuzzy_score,
};
use palette_platform::windows::{
    DesktopSnapshot, OutputInfo, Rect, TileEdge, WindowAction, WindowBackend, WindowCaps,
    WindowError, WindowInfo,
};

use crate::store::UsageStore;

/// Item-id namespace: `windows:<uuid>[#<action>:<args>]`.
const ID_PREFIX: &str = "windows:";

/// Reuse a snapshot younger than this instead of a new compositor round
/// trip.
const SNAPSHOT_TTL: Duration = Duration::from_secs(1);

/// Discount applied when only the app class matches, not the title.
const CLASS_FACTOR: f32 = 0.9;

/// Inert row id: its only action is `noop`, which keeps the palette open.
const HINT_ID: &str = "windows:hint";

pub struct WindowsProvider {
    backend: Option<Arc<dyn WindowBackend>>,
    /// Needed by the `layout` verbs only; everything else works without.
    store: Option<UsageStore>,
    cache: Mutex<Option<(Instant, Arc<DesktopSnapshot>)>>,
}

impl WindowsProvider {
    /// Probe the environment for a usable backend. A `None` backend is a
    /// valid end state (non-KDE session): the provider then serves empty
    /// results instead of erroring.
    pub async fn detect(store: Option<UsageStore>) -> Self {
        Self::detect_with_override(store, None).await
    }

    /// `override_name` comes from the config file's `[backends] windows`.
    pub async fn detect_with_override(
        store: Option<UsageStore>,
        override_name: Option<&str>,
    ) -> Self {
        Self::new(
            palette_platform::windows::detect_backend_with_override(override_name).await,
            store,
        )
    }

    pub fn new(backend: Option<Arc<dyn WindowBackend>>, store: Option<UsageStore>) -> Self {
        Self {
            backend,
            store,
            cache: Mutex::new(None),
        }
    }

    async fn snapshot(
        &self,
        backend: &Arc<dyn WindowBackend>,
    ) -> Result<Arc<DesktopSnapshot>, ProviderError> {
        let mut guard = self.cache.lock().await;
        if let Some((taken, snap)) = guard.as_ref()
            && taken.elapsed() < SNAPSHOT_TTL
        {
            return Ok(snap.clone());
        }
        match backend.snapshot().await {
            Ok(snap) => {
                let snap = Arc::new(snap);
                *guard = Some((Instant::now(), snap.clone()));
                Ok(snap)
            }
            Err(err) => Err(ProviderError::Unavailable(err.to_string())),
        }
    }

    /// Drop the cached snapshot so the next query re-reads the desktop —
    /// used when an action revealed the cache is stale (window gone).
    async fn invalidate_cache(&self) {
        *self.cache.lock().await = None;
    }

    fn require_store(&self) -> Result<&UsageStore, ProviderError> {
        self.store
            .as_ref()
            .ok_or_else(|| ProviderError::Exec("layouts need the usage store".into()))
    }

    /// `layout save <name>`: capture the current arrangement. Reads the
    /// desktop directly (not through the query cache) so the spec records
    /// what is on screen *now*, not up to a second ago.
    async fn layout_save(
        &self,
        backend: &Arc<dyn WindowBackend>,
        name: &str,
    ) -> Result<ExecOutcome, ProviderError> {
        let store = self.require_store()?;
        let snap = backend.snapshot().await.map_err(map_backend_err)?;
        let spec = capture_layout(&snap);
        let json = serde_json::to_string(&spec)
            .map_err(|err| ProviderError::Exec(format!("encode layout: {err}")))?;
        store
            .save_layout(name, &json)
            .map_err(ProviderError::Exec)?;
        tracing::info!(layout = name, windows = spec.entries.len(), "layout saved");
        Ok(ExecOutcome::HideWindow)
    }

    /// `layout <name>`: replay a saved arrangement onto the live windows.
    /// Entries are matched by class ([`match_layout`]); per window the
    /// replay order is workspace → frame → fullscreen → minimize. A
    /// window vanishing mid-apply is skipped; any other backend error
    /// aborts.
    async fn layout_apply(
        &self,
        backend: &Arc<dyn WindowBackend>,
        name: &str,
    ) -> Result<ExecOutcome, ProviderError> {
        let store = self.require_store()?;
        let json = store
            .get_layout(name)
            .ok_or_else(|| ProviderError::Exec(format!("no saved layout named '{name}'")))?;
        let spec: LayoutSpec = serde_json::from_str(&json)
            .map_err(|err| ProviderError::Exec(format!("layout '{name}' is corrupt: {err}")))?;
        let snap = backend.snapshot().await.map_err(map_backend_err)?;
        let matches = match_layout(&spec.entries, &snap.windows);
        let mut skipped = spec.entries.len() - matches.len();
        let mut applied = 0usize;
        'entries: for (entry_idx, window_id) in &matches {
            let entry = &spec.entries[*entry_idx];
            let Some(win) = snap.windows.iter().find(|w| &w.id == window_id) else {
                skipped += 1;
                continue;
            };
            let Some(out_rect) = output_rect(&snap.outputs, &entry.output) else {
                tracing::info!(class = %entry.class, output = %entry.output, "no output to place on; skipping");
                skipped += 1;
                continue;
            };
            let (x, y, w, h) = abs_rect(&entry.rel, out_rect);
            let mut steps = Vec::new();
            if let Some(desktop) = entry.desktop
                && desktop >= 1
                && desktop <= snap.workspaces
            {
                steps.push(WindowAction::MoveToWorkspace { index: desktop });
            }
            // Leave fullscreen before framing, enter it after — a frame
            // assigned to a fullscreen window would not stick.
            if win.fullscreen && !entry.fullscreen {
                steps.push(WindowAction::ToggleFullscreen);
            }
            steps.push(WindowAction::SetFrame { x, y, w, h });
            if entry.fullscreen && !win.fullscreen {
                steps.push(WindowAction::ToggleFullscreen);
            }
            if entry.minimized != win.minimized {
                steps.push(WindowAction::ToggleMinimize);
            }
            for action in steps {
                match backend.act(window_id, action).await {
                    Ok(()) => {}
                    Err(WindowError::WindowGone(id)) => {
                        tracing::info!(window = %id, "window vanished mid-apply; skipping");
                        skipped += 1;
                        continue 'entries;
                    }
                    Err(err) => {
                        return Err(ProviderError::Exec(format!(
                            "layout '{name}' on {}: {err}",
                            entry.class
                        )));
                    }
                }
            }
            applied += 1;
        }
        tracing::info!(layout = name, applied, skipped, "layout applied");
        self.invalidate_cache().await;
        Ok(ExecOutcome::HideWindow)
    }
}

/// Backend errors outside the WindowGone special case: connectivity-class
/// failures surface as Unavailable, everything else as Exec.
fn map_backend_err(err: WindowError) -> ProviderError {
    match err {
        WindowError::Timeout | WindowError::Unavailable(_) => {
            ProviderError::Unavailable(err.to_string())
        }
        other => ProviderError::Exec(other.to_string()),
    }
}

#[async_trait]
impl Provider for WindowsProvider {
    fn id(&self) -> &'static str {
        "windows"
    }

    fn prefixes(&self) -> &'static [Prefix] {
        &[
            Prefix::Win,
            Prefix::Focus,
            Prefix::Move,
            Prefix::Center,
            Prefix::Resize,
            Prefix::Tile,
            Prefix::Fullscreen,
            Prefix::Float,
            Prefix::Pin,
            Prefix::Opacity,
            Prefix::Workspace,
            Prefix::Swap,
            Prefix::Close,
            Prefix::Minimize,
            Prefix::Layout,
        ]
    }

    /// Unprefixed "fire" should surface the Firefox window too.
    fn runs_unprefixed(&self) -> bool {
        true
    }

    fn weight(&self, prefix: Option<Prefix>) -> f32 {
        match prefix {
            Some(
                Prefix::Win
                | Prefix::Focus
                | Prefix::Move
                | Prefix::Center
                | Prefix::Resize
                | Prefix::Tile
                | Prefix::Fullscreen
                | Prefix::Float
                | Prefix::Pin
                | Prefix::Opacity
                | Prefix::Workspace
                | Prefix::Swap
                | Prefix::Close
                | Prefix::Minimize
                | Prefix::Layout,
            ) => 0.95,
            _ => 0.9,
        }
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        let Some(backend) = &self.backend else {
            return Ok(vec![]);
        };
        // The empty unprefixed query is the default view — don't fill it
        // with every open window.
        if ctx.prefix.is_none() && ctx.term.is_empty() {
            return Ok(vec![]);
        }

        // Honest capability gating: a verb the backend cannot perform gets
        // one inert hint row instead of rows that would fail on Enter.
        let caps = backend.caps();
        if let Some(prefix) = ctx.prefix
            && let Some(verb) = prefix_unsupported(prefix, caps)
        {
            return Ok(vec![unsupported_row(verb, backend.id())]);
        }

        let snap = self.snapshot(backend).await?;
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }

        match ctx.prefix {
            // Workspace and layout rows are not window rows at all.
            Some(Prefix::Workspace) => {
                return Ok(workspace_rows(
                    &ctx.term,
                    snap.workspaces,
                    snap.current_workspace,
                    ctx.max_results,
                ));
            }
            Some(Prefix::Layout) => {
                return Ok(layout_rows(
                    &ctx.term,
                    self.store.as_ref(),
                    &snap,
                    ctx.max_results,
                ));
            }
            // A resolvable swap yields exactly one row; anything else
            // falls through to the hint listing below.
            Some(Prefix::Swap) => {
                if let Some(item) = swap_row(&ctx.term, &snap) {
                    return Ok(vec![item]);
                }
            }
            _ => {}
        }

        let command = match ctx.prefix {
            Some(prefix) => parse_window_command(prefix, &ctx.term, &snap.outputs, snap.workspaces),
            None => WindowCommand::needle_only(&ctx.term),
        };

        // Compound grammars (`move … workspace 3`) gate on the parsed
        // argument, not the prefix — `move` itself may be fine while the
        // workspace form isn't.
        if let Some(arg) = &command.arg
            && let Some(verb) = arg_unsupported(arg, caps)
        {
            return Ok(vec![unsupported_row(verb, backend.id())]);
        }

        let mut items: Vec<ResultItem> = if command.needle.is_empty() {
            // Bare prefix (`win`, `center DP-1`, …): every window in MRU
            // order, scored by recency so the aggregator keeps that order.
            let total = snap.windows.len();
            snap.windows
                .iter()
                .enumerate()
                .map(|(idx, win)| make_item(win, (total - idx) as f32, ctx.prefix, &command, caps))
                .collect()
        } else {
            snap.windows
                .iter()
                .filter_map(|win| {
                    window_score(&command.needle, win)
                        .map(|score| make_item(win, score, ctx.prefix, &command, caps))
                })
                .collect()
        };
        items.sort_by(|a, b| b.score.total_cmp(&a.score));
        items.truncate(ctx.max_results);
        Ok(items)
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        let Some(parsed) = parse_item_id(&req.item_id) else {
            return Err(ProviderError::UnknownItem(req.item_id.clone()));
        };

        // Hint rows are inert regardless of backend state.
        if let ParsedItem::Hint = parsed {
            return if req.action_id == "noop" {
                Ok(ExecOutcome::KeepOpen)
            } else {
                Err(ProviderError::UnknownItem(req.item_id.clone()))
            };
        }

        let Some(backend) = &self.backend else {
            return Err(ProviderError::Unavailable(
                "no window backend detected".into(),
            ));
        };

        let (window_id, encoded) = match parsed {
            ParsedItem::Hint => unreachable!("handled above"),
            ParsedItem::Workspace(index) => {
                return match req.action_id.as_str() {
                    "switch" => match backend.switch_workspace(index).await {
                        Ok(()) => Ok(ExecOutcome::HideWindow),
                        Err(err) => Err(map_backend_err(err)),
                    },
                    // The current-workspace row: switching is pointless.
                    "noop" => Ok(ExecOutcome::KeepOpen),
                    _ => Err(ProviderError::UnknownItem(format!(
                        "{}/{}",
                        req.item_id, req.action_id
                    ))),
                };
            }
            ParsedItem::Layout { verb, name } => {
                return match (req.action_id.as_str(), verb) {
                    ("apply", LayoutVerb::Apply) => self.layout_apply(backend, name).await,
                    ("save", LayoutVerb::Save) => self.layout_save(backend, name).await,
                    ("remove", LayoutVerb::Apply | LayoutVerb::Remove) => {
                        let store = self.require_store()?;
                        if store.remove_layout(name) {
                            Ok(ExecOutcome::RefreshQuery)
                        } else {
                            Err(ProviderError::Exec(format!(
                                "no saved layout named '{name}'"
                            )))
                        }
                    }
                    _ => Err(ProviderError::UnknownItem(format!(
                        "{}/{}",
                        req.item_id, req.action_id
                    ))),
                };
            }
            ParsedItem::Window { id, arg } => (id, arg),
        };

        // Strict pairing of action id and encoded fragment: anything this
        // provider did not itself emit is rejected.
        let action = match (req.action_id.as_str(), &encoded) {
            ("focus", None) => WindowAction::Focus,
            ("close", None) => WindowAction::Close,
            ("toggle-minimize", None) => WindowAction::ToggleMinimize,
            ("toggle-maximize", None) => WindowAction::ToggleMaximize,
            ("keep-above", None) => WindowAction::ToggleKeepAbove,
            ("center", None) => WindowAction::Center { output: None },
            ("center", Some(PendingArg::Center { output })) => WindowAction::Center {
                output: Some(output.clone()),
            },
            ("move", Some(PendingArg::MoveTo { x, y })) => WindowAction::MoveTo { x: *x, y: *y },
            ("move-output", Some(PendingArg::MoveToOutput { output })) => {
                WindowAction::MoveToOutput {
                    output: output.clone(),
                }
            }
            ("resize", Some(PendingArg::Resize { w, h })) => WindowAction::Resize { w: *w, h: *h },
            ("tile", Some(PendingArg::Tile { edge })) => WindowAction::Tile { edge: *edge },
            ("fullscreen", Some(PendingArg::Fullscreen)) => WindowAction::ToggleFullscreen,
            ("float", Some(PendingArg::Float)) => WindowAction::Float,
            ("pin", Some(PendingArg::Pin)) => WindowAction::TogglePin,
            ("opacity", Some(PendingArg::Opacity { percent })) => {
                WindowAction::Opacity { percent: *percent }
            }
            ("workspace", Some(PendingArg::MoveToWorkspace { index })) => {
                WindowAction::MoveToWorkspace { index: *index }
            }
            ("swap", Some(PendingArg::Swap { other })) => WindowAction::Swap {
                other_id: other.clone(),
            },
            _ => {
                return Err(ProviderError::UnknownItem(format!(
                    "{}/{}",
                    req.item_id, req.action_id
                )));
            }
        };

        match backend.act(window_id, action).await {
            // Every success hides the overlay. Ordering matters: the app
            // must drop the overlay (and its keyboard-exclusive layer
            // surface) *before* the compositor-side activation lands,
            // otherwise the overlay's unmap can clobber KWin's focus
            // decision — hence HideWindow even for pure state toggles.
            Ok(()) => Ok(ExecOutcome::HideWindow),
            Err(WindowError::WindowGone(id)) => {
                tracing::info!(window = %id, "window vanished; refreshing query");
                self.invalidate_cache().await;
                Ok(ExecOutcome::RefreshQuery)
            }
            Err(err) => Err(map_backend_err(err)),
        }
    }
}

/// A parsed prefix command: what to fuzzy-match on, and the action the
/// trailing arguments (if any) selected.
#[derive(Clone, Debug, PartialEq)]
struct WindowCommand {
    needle: String,
    arg: Option<PendingArg>,
}

impl WindowCommand {
    fn needle_only(term: &str) -> Self {
        Self {
            needle: term.trim().to_string(),
            arg: None,
        }
    }
}

/// An action whose arguments were already typed into the query; encoded
/// into the item id and re-validated on execute.
#[derive(Clone, Debug, PartialEq)]
enum PendingArg {
    Center {
        output: String,
    },
    MoveTo {
        x: i32,
        y: i32,
    },
    MoveToOutput {
        output: String,
    },
    Resize {
        w: u32,
        h: u32,
    },
    Tile {
        edge: TileEdge,
    },
    Fullscreen,
    Float,
    Pin,
    Opacity {
        percent: u8,
    },
    MoveToWorkspace {
        index: u32,
    },
    /// The other window's uuid (already canonical from the snapshot).
    Swap {
        other: String,
    },
}

/// Deterministic argument grammar for the window prefixes. Everything not
/// recognized as trailing arguments stays in the fuzzy needle — there is
/// no guessing.
///
/// - `win`/`focus`/`close`/`minimize`: the whole term is the needle (the
///   prefix itself selects the action).
/// - `center <needle> [output]`: a last token naming a known output
///   (case-insensitive) selects it; otherwise the whole term is needle.
/// - `move <needle> monitor <N>` (N 1-based, outputs ordered by x) |
///   `move <needle> <output>` | `move <needle> workspace <N>` |
///   `move <needle> <x> <y>`.
/// - `resize <needle> <w> <h>` (two trailing positive integers).
/// - `tile <needle> <left|right|top|bottom|tl|tr|bl|br>` (last token).
/// - `opacity <needle> <pct>`: a trailing integer; 10–100 selects the
///   action, any other integer drops out of the needle so the matched
///   rows can hint at the valid range (an invisible window is a trap).
/// - `fullscreen`/`float`/`pin`: needle only, action implied.
fn parse_window_command(
    prefix: Prefix,
    term: &str,
    outputs: &[OutputInfo],
    workspaces: u32,
) -> WindowCommand {
    let term = term.trim();
    let tokens: Vec<&str> = term.split_whitespace().collect();
    match prefix {
        Prefix::Center => {
            if let [rest @ .., last] = tokens.as_slice()
                && let Some(output) = match_output(last, outputs)
            {
                return WindowCommand {
                    needle: rest.join(" "),
                    arg: Some(PendingArg::Center { output }),
                };
            }
            WindowCommand::needle_only(term)
        }
        Prefix::Move => {
            // `<needle> workspace <N>` — N is a 1-based virtual desktop.
            if let [rest @ .., kw, n] = tokens.as_slice()
                && kw.eq_ignore_ascii_case("workspace")
                && let Ok(n) = n.parse::<u32>()
            {
                if n >= 1 && n <= workspaces {
                    return WindowCommand {
                        needle: rest.join(" "),
                        arg: Some(PendingArg::MoveToWorkspace { index: n }),
                    };
                }
                // Recognizable `workspace N` shape but no such workspace:
                // keep it all in the needle rather than half-parse.
                return WindowCommand::needle_only(term);
            }
            // `<needle> monitor <N>` — N is 1-based over outputs sorted by x.
            if let [rest @ .., kw, n] = tokens.as_slice()
                && kw.eq_ignore_ascii_case("monitor")
                && let Ok(n) = n.parse::<usize>()
            {
                let mut by_x: Vec<&OutputInfo> = outputs.iter().collect();
                by_x.sort_by_key(|o| o.geometry.x);
                if let Some(output) = n
                    .checked_sub(1)
                    .and_then(|idx| by_x.get(idx))
                    .map(|o| o.name.clone())
                    .filter(|name| valid_output_name(name))
                {
                    return WindowCommand {
                        needle: rest.join(" "),
                        arg: Some(PendingArg::MoveToOutput { output }),
                    };
                }
                // Recognizable `monitor N` shape but no such monitor:
                // keep it all in the needle rather than half-parse.
                return WindowCommand::needle_only(term);
            }
            // `<needle> <output-name>`
            if let [rest @ .., last] = tokens.as_slice()
                && let Some(output) = match_output(last, outputs)
            {
                return WindowCommand {
                    needle: rest.join(" "),
                    arg: Some(PendingArg::MoveToOutput { output }),
                };
            }
            // `<needle> <x> <y>` — needle must be non-empty.
            if let [rest @ .., x, y] = tokens.as_slice()
                && !rest.is_empty()
                && let (Ok(x), Ok(y)) = (x.parse::<i32>(), y.parse::<i32>())
            {
                return WindowCommand {
                    needle: rest.join(" "),
                    arg: Some(PendingArg::MoveTo { x, y }),
                };
            }
            WindowCommand::needle_only(term)
        }
        Prefix::Resize => {
            if let [rest @ .., w, h] = tokens.as_slice()
                && !rest.is_empty()
                && let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>())
                && w > 0
                && h > 0
            {
                return WindowCommand {
                    needle: rest.join(" "),
                    arg: Some(PendingArg::Resize { w, h }),
                };
            }
            WindowCommand::needle_only(term)
        }
        Prefix::Tile => {
            if let [rest @ .., last] = tokens.as_slice()
                && let Some(edge) = parse_edge(last)
            {
                return WindowCommand {
                    needle: rest.join(" "),
                    arg: Some(PendingArg::Tile { edge }),
                };
            }
            // Missing/invalid edge: matched rows hint at the edge set.
            WindowCommand::needle_only(term)
        }
        Prefix::Opacity => {
            if let [rest @ .., last] = tokens.as_slice()
                && let Ok(pct) = last.parse::<u32>()
            {
                if (10..=100).contains(&pct) {
                    return WindowCommand {
                        needle: rest.join(" "),
                        arg: Some(PendingArg::Opacity { percent: pct as u8 }),
                    };
                }
                // An integer outside 10–100 is a recognizable-but-invalid
                // percent: drop it from the needle so the matched rows can
                // hint at the range instead of silently matching nothing.
                return WindowCommand {
                    needle: rest.join(" "),
                    arg: None,
                };
            }
            WindowCommand::needle_only(term)
        }
        // Prefix-implied toggles: the whole term is the needle.
        Prefix::Fullscreen => WindowCommand {
            needle: term.to_string(),
            arg: Some(PendingArg::Fullscreen),
        },
        Prefix::Float => WindowCommand {
            needle: term.to_string(),
            arg: Some(PendingArg::Float),
        },
        Prefix::Pin => WindowCommand {
            needle: term.to_string(),
            arg: Some(PendingArg::Pin),
        },
        // Win, Focus, Close, Minimize (prefix-selected default actions on
        // plain rows) — and defensively anything else routed here.
        _ => WindowCommand::needle_only(term),
    }
}

/// A prefix whose verb the backend cannot perform at all, regardless of
/// arguments. Returns the human verb name for the hint row. `Move` and
/// `Center` are argument-dependent and gate in [`arg_unsupported`];
/// `Float` is deliberately ungated — every supported backend can float.
fn prefix_unsupported(prefix: Prefix, caps: WindowCaps) -> Option<&'static str> {
    let (needed, verb) = match prefix {
        Prefix::Tile => (WindowCaps::TILE, "Tile"),
        Prefix::Fullscreen => (WindowCaps::FULLSCREEN, "Fullscreen"),
        Prefix::Pin => (WindowCaps::PIN, "Pin"),
        Prefix::Opacity => (WindowCaps::OPACITY, "Opacity"),
        Prefix::Minimize => (WindowCaps::MINIMIZE, "Minimize"),
        Prefix::Swap => (WindowCaps::SWAP, "Swap"),
        Prefix::Workspace => (WindowCaps::WORKSPACES, "Workspace switching"),
        Prefix::Resize => (WindowCaps::RESIZE, "Resize"),
        Prefix::Close => (WindowCaps::CLOSE, "Close"),
        // Layout apply restores frames via SetFrame: move + resize.
        Prefix::Layout => (WindowCaps::MOVE | WindowCaps::RESIZE, "Layouts"),
        _ => return None,
    };
    (!caps.contains(needed)).then_some(verb)
}

/// A parsed trailing argument the backend cannot honor (the compound
/// `move`/`center` grammars select different capabilities per form).
fn arg_unsupported(arg: &PendingArg, caps: WindowCaps) -> Option<&'static str> {
    let (needed, verb) = match arg {
        PendingArg::Center { .. } | PendingArg::MoveTo { .. } => (WindowCaps::MOVE, "Move"),
        PendingArg::MoveToOutput { .. } => (WindowCaps::MOVE_TO_OUTPUT, "Move to output"),
        PendingArg::Resize { .. } => (WindowCaps::RESIZE, "Resize"),
        PendingArg::Tile { .. } => (WindowCaps::TILE, "Tile"),
        PendingArg::Fullscreen => (WindowCaps::FULLSCREEN, "Fullscreen"),
        PendingArg::Pin => (WindowCaps::PIN, "Pin"),
        PendingArg::Opacity { .. } => (WindowCaps::OPACITY, "Opacity"),
        PendingArg::MoveToWorkspace { .. } => (WindowCaps::WORKSPACES, "Move to workspace"),
        PendingArg::Swap { .. } => (WindowCaps::SWAP, "Swap"),
        PendingArg::Float => return None,
    };
    (!caps.contains(needed)).then_some(verb)
}

/// The inert row shown when a verb is gated off by backend capabilities.
fn unsupported_row(verb: &str, backend_id: &str) -> ResultItem {
    hint_row(
        format!("{verb} isn't available here"),
        format!("The {backend_id} window backend doesn't support this"),
    )
}

/// The fixed tile-edge vocabulary. Anything else stays in the needle.
fn parse_edge(token: &str) -> Option<TileEdge> {
    Some(match token.to_ascii_lowercase().as_str() {
        "left" => TileEdge::Left,
        "right" => TileEdge::Right,
        "top" => TileEdge::Top,
        "bottom" => TileEdge::Bottom,
        "tl" => TileEdge::TopLeft,
        "tr" => TileEdge::TopRight,
        "bl" => TileEdge::BottomLeft,
        "br" => TileEdge::BottomRight,
        _ => return None,
    })
}

/// Canonical fragment token per edge (also what `decode_fragment` accepts).
fn edge_token(edge: TileEdge) -> &'static str {
    match edge {
        TileEdge::Left => "left",
        TileEdge::Right => "right",
        TileEdge::Top => "top",
        TileEdge::Bottom => "bottom",
        TileEdge::TopLeft => "tl",
        TileEdge::TopRight => "tr",
        TileEdge::BottomLeft => "bl",
        TileEdge::BottomRight => "br",
    }
}

/// Human name per edge for subtitles ("Tile top-left on DP-1").
fn edge_label(edge: TileEdge) -> &'static str {
    match edge {
        TileEdge::Left => "left",
        TileEdge::Right => "right",
        TileEdge::Top => "top",
        TileEdge::Bottom => "bottom",
        TileEdge::TopLeft => "top-left",
        TileEdge::TopRight => "top-right",
        TileEdge::BottomLeft => "bottom-left",
        TileEdge::BottomRight => "bottom-right",
    }
}

/// Case-insensitive lookup of a known output, returning its canonical
/// name. Names that could not survive the id-fragment round trip are
/// never matched.
fn match_output(token: &str, outputs: &[OutputInfo]) -> Option<String> {
    outputs
        .iter()
        .find(|o| o.name.eq_ignore_ascii_case(token) && valid_output_name(&o.name))
        .map(|o| o.name.clone())
}

fn make_item(
    win: &WindowInfo,
    score: f32,
    prefix: Option<Prefix>,
    command: &WindowCommand,
    caps: WindowCaps,
) -> ResultItem {
    let (subtitle, actions) = describe(win, prefix, command.arg.as_ref(), caps);
    ResultItem {
        id: encode_item_id(&win.id, command.arg.as_ref()),
        title: win.title.clone(),
        subtitle: Some(subtitle),
        score,
        provider_id: "windows".to_string(),
        icon: Some(IconHint::Named(win.app_class.to_lowercase())),
        actions,
    }
}

/// Subtitle ("what Enter does") and action set for one row. `caps` prunes
/// the general action set on the `win`/`focus`/unprefixed rows; the
/// prefix- and argument-selected arms were already capability-gated at
/// query time.
fn describe(
    win: &WindowInfo,
    prefix: Option<Prefix>,
    arg: Option<&PendingArg>,
    caps: WindowCaps,
) -> (String, Vec<Action>) {
    match (prefix, arg) {
        (_, Some(PendingArg::Center { output })) => (
            format!("Center on {output}"),
            vec![Action::new("center", "Center")],
        ),
        (_, Some(PendingArg::MoveTo { x, y })) => (
            format!("Move to {x}, {y}"),
            vec![Action::new("move", "Move")],
        ),
        (_, Some(PendingArg::MoveToOutput { output })) => (
            format!("Move to {output}"),
            vec![Action::new("move-output", "Move to output")],
        ),
        (_, Some(PendingArg::Resize { w, h })) => (
            format!("Resize to {w}×{h}"),
            vec![Action::new("resize", "Resize")],
        ),
        (_, Some(PendingArg::Tile { edge })) => (
            format!("Tile {} on {}", edge_label(*edge), win.output),
            vec![Action::new("tile", "Tile")],
        ),
        (_, Some(PendingArg::Fullscreen)) => (
            if win.fullscreen {
                "Exit fullscreen".to_string()
            } else {
                "Fullscreen".to_string()
            },
            vec![Action::new("fullscreen", "Toggle fullscreen")],
        ),
        (_, Some(PendingArg::Float)) => (
            "Float — un-fullscreen, un-maximize, un-tile".to_string(),
            vec![Action::new("float", "Float")],
        ),
        (_, Some(PendingArg::Pin)) => (
            if win.desktop.is_none() {
                "Unpin — currently on all workspaces".to_string()
            } else {
                "Pin to all workspaces".to_string()
            },
            vec![Action::new("pin", "Toggle pin")],
        ),
        (_, Some(PendingArg::Opacity { percent })) => (
            format!("Opacity {percent}%"),
            vec![Action::new("opacity", "Set opacity")],
        ),
        (_, Some(PendingArg::MoveToWorkspace { index })) => (
            format!("Move to workspace {index}"),
            vec![Action::new("workspace", "Move to workspace")],
        ),
        // Swap rows are normally built in `swap_row` (which knows both
        // windows); this arm keeps the pending action self-describing.
        (_, Some(PendingArg::Swap { .. })) => (
            "Swap frames".to_string(),
            vec![Action::new("swap", "Swap frames")],
        ),
        // Bare `center <needle>`: center on the window's current output.
        (Some(Prefix::Center), None) => (
            format!("Center on {}", win.output),
            vec![Action::new("center", "Center")],
        ),
        // Incomplete `move`/`resize`/`tile`/`opacity`/`swap`: hint the
        // grammar; Enter just focuses, which is always safe.
        (Some(Prefix::Move), None) => (
            "Move — add 'monitor <n>', an output name, 'workspace <n>', or '<x> <y>'".to_string(),
            vec![Action::new("focus", "Focus")],
        ),
        (Some(Prefix::Resize), None) => (
            "Resize — add '<width> <height>'".to_string(),
            vec![Action::new("focus", "Focus")],
        ),
        (Some(Prefix::Tile), None) => (
            "Tile — add left|right|top|bottom|tl|tr|bl|br".to_string(),
            vec![Action::new("focus", "Focus")],
        ),
        (Some(Prefix::Opacity), None) => (
            "Opacity — add a percent (10–100; lower would be invisible)".to_string(),
            vec![Action::new("focus", "Focus")],
        ),
        (Some(Prefix::Swap), None) => (
            "Swap — name two windows, e.g. 'swap kitty firefox'".to_string(),
            vec![Action::new("focus", "Focus")],
        ),
        // Explicit `close`/`minimize` prefixes: the prefix is the intent,
        // so close is not destructive-flagged here (mirrors `kill`).
        (Some(Prefix::Close), None) => (
            "Close window".to_string(),
            vec![
                Action::new("close", "Close window"),
                Action::new("focus", "Focus"),
            ],
        ),
        (Some(Prefix::Minimize), None) => (
            if win.minimized {
                "Restore from minimized".to_string()
            } else {
                "Minimize".to_string()
            },
            vec![
                Action::new(
                    "toggle-minimize",
                    if win.minimized { "Restore" } else { "Minimize" },
                ),
                Action::new("focus", "Focus"),
            ],
        ),
        // `win`, `focus`, unprefixed: the full window-management set,
        // pruned to what the backend can actually do.
        _ => {
            let mut actions = vec![Action::new("focus", "Focus")];
            if caps.contains(WindowCaps::CLOSE) {
                actions.push(Action::destructive("close", "Close window"));
            }
            if caps.contains(WindowCaps::MINIMIZE) {
                actions.push(Action::new(
                    "toggle-minimize",
                    if win.minimized { "Restore" } else { "Minimize" },
                ));
            }
            if caps.contains(WindowCaps::MAXIMIZE) {
                actions.push(Action::new("toggle-maximize", "Toggle maximize"));
            }
            if caps.contains(WindowCaps::KEEP_ABOVE) {
                actions.push(Action::new(
                    "keep-above",
                    if win.keep_above {
                        "Unset keep above"
                    } else {
                        "Keep above"
                    },
                ));
            }
            (
                format!("Focus — {} on {}", win.app_class, win.output),
                actions,
            )
        }
    }
}

fn encode_item_id(uuid: &str, arg: Option<&PendingArg>) -> String {
    match arg {
        None => format!("{ID_PREFIX}{uuid}"),
        Some(PendingArg::Center { output }) => format!("{ID_PREFIX}{uuid}#center:{output}"),
        Some(PendingArg::MoveTo { x, y }) => format!("{ID_PREFIX}{uuid}#move:{x},{y}"),
        Some(PendingArg::MoveToOutput { output }) => {
            format!("{ID_PREFIX}{uuid}#move-output:{output}")
        }
        Some(PendingArg::Resize { w, h }) => format!("{ID_PREFIX}{uuid}#resize:{w}x{h}"),
        Some(PendingArg::Tile { edge }) => {
            format!("{ID_PREFIX}{uuid}#tile:{}", edge_token(*edge))
        }
        Some(PendingArg::Fullscreen) => format!("{ID_PREFIX}{uuid}#fullscreen"),
        Some(PendingArg::Float) => format!("{ID_PREFIX}{uuid}#float"),
        Some(PendingArg::Pin) => format!("{ID_PREFIX}{uuid}#pin"),
        Some(PendingArg::Opacity { percent }) => format!("{ID_PREFIX}{uuid}#opacity:{percent}"),
        Some(PendingArg::MoveToWorkspace { index }) => {
            format!("{ID_PREFIX}{uuid}#workspace:{index}")
        }
        Some(PendingArg::Swap { other }) => format!("{ID_PREFIX}{uuid}#swap:{other}"),
    }
}

/// A strictly decoded item id (see the module docs for the scheme).
#[derive(Debug, PartialEq)]
enum ParsedItem<'a> {
    Window {
        id: &'a str,
        arg: Option<PendingArg>,
    },
    /// `windows:ws:<n>` — switch to workspace n.
    Workspace(u32),
    /// `windows:layout:<verb>:<name>`.
    Layout { verb: LayoutVerb, name: &'a str },
    /// `windows:hint` — inert row.
    Hint,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum LayoutVerb {
    Apply,
    Save,
    Remove,
}

/// Parse and strictly validate an item id. Everything is re-checked from
/// scratch (uuid shape, bounded integers, fixed vocabularies) — the id
/// round-tripped through the UI and is not trusted.
fn parse_item_id(id: &str) -> Option<ParsedItem<'_>> {
    let rest = id.strip_prefix(ID_PREFIX)?;
    if rest == "hint" {
        return Some(ParsedItem::Hint);
    }
    if let Some(n) = rest.strip_prefix("ws:") {
        let n: u32 = n.parse().ok()?;
        return (n >= 1).then_some(ParsedItem::Workspace(n));
    }
    if let Some(rest) = rest.strip_prefix("layout:") {
        let (verb, name) = rest.split_once(':')?;
        let verb = match verb {
            "apply" => LayoutVerb::Apply,
            "save" => LayoutVerb::Save,
            "remove" => LayoutVerb::Remove,
            _ => return None,
        };
        return valid_layout_name(name).then_some(ParsedItem::Layout { verb, name });
    }
    let (id, fragment) = match rest.split_once('#') {
        Some((id, fragment)) => (id, Some(fragment)),
        None => (rest, None),
    };
    if !valid_window_id(id) {
        return None;
    }
    let arg = match fragment {
        Some(fragment) => Some(decode_fragment(fragment)?),
        None => None,
    };
    Some(ParsedItem::Window { id, arg })
}

fn decode_fragment(fragment: &str) -> Option<PendingArg> {
    // Argument-less fragments first.
    match fragment {
        "fullscreen" => return Some(PendingArg::Fullscreen),
        "float" => return Some(PendingArg::Float),
        "pin" => return Some(PendingArg::Pin),
        _ => {}
    }
    let (tag, args) = fragment.split_once(':')?;
    match tag {
        "center" => valid_output_name(args).then(|| PendingArg::Center {
            output: args.to_string(),
        }),
        "move" => {
            let (x, y) = args.split_once(',')?;
            Some(PendingArg::MoveTo {
                x: x.parse().ok()?,
                y: y.parse().ok()?,
            })
        }
        "move-output" => valid_output_name(args).then(|| PendingArg::MoveToOutput {
            output: args.to_string(),
        }),
        "resize" => {
            let (w, h) = args.split_once('x')?;
            let (w, h) = (w.parse::<u32>().ok()?, h.parse::<u32>().ok()?);
            (w > 0 && h > 0).then_some(PendingArg::Resize { w, h })
        }
        "tile" => {
            // Only canonical edge tokens round-trip.
            let edge = parse_edge(args)?;
            (edge_token(edge) == args).then_some(PendingArg::Tile { edge })
        }
        "opacity" => {
            let pct = args.parse::<u8>().ok()?;
            (10..=100)
                .contains(&pct)
                .then_some(PendingArg::Opacity { percent: pct })
        }
        "workspace" => {
            let index = args.parse::<u32>().ok()?;
            (index >= 1).then_some(PendingArg::MoveToWorkspace { index })
        }
        "swap" => valid_window_id(args).then(|| PendingArg::Swap {
            other: args.to_string(),
        }),
        _ => None,
    }
}

/// A backend window id: a canonical uuid (KWin), a Hyprland window
/// address, or a bare numeric id (niri/sway u64) — the union of three
/// exact shapes, nothing looser. The platform backend re-validates as the
/// second line of defense.
fn valid_window_id(s: &str) -> bool {
    valid_uuid(s) || valid_hyprland_address(s) || valid_numeric_id(s)
}

/// niri/sway window id: a bare decimal u64 (1–20 digits, no leading `+`,
/// no sign). `0x…` addresses never match (they carry the `x`).
fn valid_numeric_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 20
        && s.bytes().all(|b| b.is_ascii_digit())
        && s.parse::<u64>().is_ok()
}

/// Canonical hyphenated uuid shape: 36 chars, hyphens at 8/13/18/23, hex
/// elsewhere. The platform backend re-parses through `uuid::Uuid` as the
/// second line of defense.
fn valid_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, &b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// Hyprland window address: `0x` followed by 1–16 lowercase hex digits,
/// exactly the shape `j/clients` emits (`"0x{:x}"`). Mirrors the platform
/// backend's `parse_window_address`.
fn valid_hyprland_address(s: &str) -> bool {
    let Some(hex) = s.strip_prefix("0x") else {
        return false;
    };
    !hex.is_empty()
        && hex.len() <= 16
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Output connector charset (`^[A-Za-z0-9-]+$`) — matches what the
/// platform layer will accept, so every emitted id round-trips.
fn valid_output_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Layout names: `^[a-z0-9][a-z0-9_-]{0,31}$`, with the subcommand words
/// carved out so `layout save save` can never shadow the grammar.
fn valid_layout_name(name: &str) -> bool {
    if matches!(name, "save" | "remove" | "rm" | "list") {
        return false;
    }
    let bytes = name.as_bytes();
    (1..=32).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Fuzzy score of one window against a needle: best of title match and
/// (discounted) class match.
fn window_score(needle: &str, win: &WindowInfo) -> Option<f32> {
    let title = fuzzy_score(needle, &win.title);
    let class = fuzzy_score(needle, &win.app_class).map(|s| s * CLASS_FACTOR);
    match (title, class) {
        (Some(t), Some(c)) => Some(t.max(c)),
        (t, c) => t.or(c),
    }
}

/// An inert explanatory row; its only action keeps the palette open.
fn hint_row(title: impl Into<String>, subtitle: impl Into<String>) -> ResultItem {
    ResultItem {
        id: HINT_ID.to_string(),
        title: title.into(),
        subtitle: Some(subtitle.into()),
        score: 1.0,
        provider_id: "windows".to_string(),
        icon: None,
        actions: vec![Action::new("noop", "Nothing to do")],
    }
}

// ---- workspaces -------------------------------------------------------

/// Rows for the `workspace` prefix: bare lists them all (current marked),
/// an integer in range yields exactly the one switch row.
fn workspace_rows(term: &str, count: u32, current: u32, max_results: usize) -> Vec<ResultItem> {
    if count == 0 {
        // Backend predates workspace reporting; nothing to offer.
        return vec![];
    }
    let term = term.trim();
    let indices: Vec<u32> = if term.is_empty() {
        (1..=count).collect()
    } else {
        match term.parse::<u32>() {
            Ok(n) if (1..=count).contains(&n) => vec![n],
            _ => {
                return vec![hint_row(
                    format!("workspace {term}"),
                    format!("Workspaces are numbered 1–{count}"),
                )];
            }
        }
    };
    let total = indices.len();
    indices
        .into_iter()
        .take(max_results)
        .enumerate()
        .map(|(pos, n)| {
            let is_current = n == current;
            ResultItem {
                id: format!("{ID_PREFIX}ws:{n}"),
                title: format!("Workspace {n}"),
                subtitle: Some(if is_current {
                    format!("Switch to workspace {n} — current")
                } else {
                    format!("Switch to workspace {n}")
                }),
                score: (total - pos) as f32,
                provider_id: "windows".to_string(),
                icon: None,
                actions: if is_current {
                    vec![Action::new("noop", "Already there")]
                } else {
                    vec![Action::new("switch", "Switch workspace")]
                },
            }
        })
        .collect()
}

// ---- swap -------------------------------------------------------------

/// Resolve `swap <a> <b>` by trying every whitespace split point of the
/// term and fuzzy-matching both halves; the best combined score between
/// two *different* windows wins. Ties break deterministically: earlier
/// split first, then window (MRU) order. Returns snapshot indices.
fn resolve_swap_pair(term: &str, windows: &[WindowInfo]) -> Option<(usize, usize)> {
    let tokens: Vec<&str> = term.split_whitespace().collect();
    if tokens.len() < 2 || windows.len() < 2 {
        return None;
    }
    let mut best: Option<(f32, usize, usize)> = None;
    for split in 1..tokens.len() {
        let left = tokens[..split].join(" ");
        let right = tokens[split..].join(" ");
        let lscores: Vec<Option<f32>> = windows.iter().map(|w| window_score(&left, w)).collect();
        let rscores: Vec<Option<f32>> = windows.iter().map(|w| window_score(&right, w)).collect();
        for (i, l) in lscores.iter().enumerate() {
            let Some(l) = l else { continue };
            for (j, r) in rscores.iter().enumerate() {
                let Some(r) = r else { continue };
                if i == j {
                    continue;
                }
                let combined = l + r;
                // Strictly-greater keeps the earliest split / lowest
                // indices on equal scores.
                if best.is_none_or(|(b, _, _)| combined > b) {
                    best = Some((combined, i, j));
                }
            }
        }
    }
    best.map(|(_, i, j)| (i, j))
}

/// The single row a resolvable swap term produces.
fn swap_row(term: &str, snap: &DesktopSnapshot) -> Option<ResultItem> {
    let (i, j) = resolve_swap_pair(term, &snap.windows)?;
    let (a, b) = (&snap.windows[i], &snap.windows[j]);
    let short = |w: &WindowInfo| {
        if w.app_class.is_empty() {
            w.title.clone()
        } else {
            w.app_class.clone()
        }
    };
    Some(ResultItem {
        id: encode_item_id(
            &a.id,
            Some(&PendingArg::Swap {
                other: b.id.clone(),
            }),
        ),
        title: a.title.clone(),
        subtitle: Some(format!(
            "Swap with {} — {} ⇄ {}",
            short(b),
            short(a),
            short(b)
        )),
        score: 1.0,
        provider_id: "windows".to_string(),
        icon: Some(IconHint::Named(a.app_class.to_lowercase())),
        actions: vec![Action::new("swap", "Swap frames")],
    })
}

// ---- layouts ----------------------------------------------------------

/// Persisted layout spec (opaque JSON in the usage store). `rel` is the
/// window's frame relative to its output's rect, so the layout survives
/// resolution changes on the same connector.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct LayoutSpec {
    entries: Vec<LayoutEntry>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct LayoutEntry {
    class: String,
    #[serde(default)]
    desktop: Option<u32>,
    output: String,
    rel: RelRect,
    #[serde(default)]
    fullscreen: bool,
    #[serde(default)]
    minimized: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct RelRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

/// Frame → output-relative coordinates (capture math).
fn rel_rect(win: Rect, out: Rect) -> RelRect {
    let ow = f64::from(out.w.max(1));
    let oh = f64::from(out.h.max(1));
    RelRect {
        x: f64::from(win.x - out.x) / ow,
        y: f64::from(win.y - out.y) / oh,
        w: f64::from(win.w) / ow,
        h: f64::from(win.h) / oh,
    }
}

/// Output-relative → absolute frame (apply math). Sizes are clamped to
/// at least 1 px so a degenerate spec can never render a zero frame.
fn abs_rect(rel: &RelRect, out: Rect) -> (i32, i32, u32, u32) {
    let ow = f64::from(out.w);
    let oh = f64::from(out.h);
    let x = out.x + (rel.x * ow).round() as i32;
    let y = out.y + (rel.y * oh).round() as i32;
    let w = (rel.w * ow).round().clamp(1.0, f64::from(i32::MAX)) as u32;
    let h = (rel.h * oh).round().clamp(1.0, f64::from(i32::MAX)) as u32;
    (x, y, w, h)
}

/// Capture the current desktop as a layout spec. Windows without a class
/// are skipped — they could never be matched back.
fn capture_layout(snap: &DesktopSnapshot) -> LayoutSpec {
    let entries = snap
        .windows
        .iter()
        .filter(|w| !w.app_class.is_empty())
        .filter_map(|w| {
            let out = output_rect(&snap.outputs, &w.output)?;
            Some(LayoutEntry {
                class: w.app_class.clone(),
                desktop: w.desktop,
                output: w.output.clone(),
                rel: rel_rect(w.geometry, out),
                fullscreen: w.fullscreen,
                minimized: w.minimized,
            })
        })
        .collect();
    LayoutSpec { entries }
}

/// The rect to place against: the named output, else the active one,
/// else the first (a window is better placed on the wrong output than
/// not at all).
fn output_rect(outputs: &[OutputInfo], name: &str) -> Option<Rect> {
    outputs
        .iter()
        .find(|o| o.name.eq_ignore_ascii_case(name))
        .or_else(|| outputs.iter().find(|o| o.active))
        .or_else(|| outputs.first())
        .map(|o| o.geometry)
}

/// Match spec entries to live windows by class, case-insensitively. Both
/// sides are grouped per class and zipped in order — spec order on the
/// left, MRU (snapshot) order on the right — so two saved kitty entries
/// claim the two most recent kitty windows. Unmatched entries are simply
/// absent from the result. Pure: no I/O, deterministic.
fn match_layout(entries: &[LayoutEntry], windows: &[WindowInfo]) -> Vec<(usize, String)> {
    use std::collections::HashMap;
    use std::collections::VecDeque;
    let mut pool: HashMap<String, VecDeque<&WindowInfo>> = HashMap::new();
    for win in windows {
        if win.app_class.is_empty() {
            continue;
        }
        pool.entry(win.app_class.to_lowercase())
            .or_default()
            .push_back(win);
    }
    entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            let win = pool.get_mut(&entry.class.to_lowercase())?.pop_front()?;
            Some((idx, win.id.clone()))
        })
        .collect()
}

/// Deterministic grammar for the `layout` prefix.
#[derive(Clone, Debug, PartialEq)]
enum LayoutCmd {
    List,
    Save(String),
    Remove(String),
    /// Free text — fuzzy-matched against the saved names.
    Apply(String),
    /// Recognizable subcommand with a missing/invalid name.
    Bad {
        usage: &'static str,
    },
}

fn parse_layout_command(term: &str) -> LayoutCmd {
    let tokens: Vec<&str> = term.split_whitespace().collect();
    match tokens.as_slice() {
        [] | ["list"] => LayoutCmd::List,
        ["save", rest @ ..] => match rest {
            [name] if valid_layout_name(&name.to_lowercase()) => {
                LayoutCmd::Save(name.to_lowercase())
            }
            _ => LayoutCmd::Bad {
                usage: "layout save <name> — lowercase letters, digits, '-', '_' (max 32)",
            },
        },
        ["remove" | "rm", rest @ ..] => match rest {
            [name] if valid_layout_name(&name.to_lowercase()) => {
                LayoutCmd::Remove(name.to_lowercase())
            }
            _ => LayoutCmd::Bad {
                usage: "layout remove <name>",
            },
        },
        _ => LayoutCmd::Apply(term.trim().to_string()),
    }
}

/// Rows for the `layout` prefix.
fn layout_rows(
    term: &str,
    store: Option<&UsageStore>,
    snap: &DesktopSnapshot,
    max_results: usize,
) -> Vec<ResultItem> {
    let command = parse_layout_command(term);
    let Some(store) = store else {
        return vec![hint_row(
            "Layouts unavailable",
            "Layouts need the usage store (no writable data directory)",
        )];
    };
    let apply_item = |name: &str, score: f32| ResultItem {
        id: format!("{ID_PREFIX}layout:apply:{name}"),
        title: name.to_string(),
        subtitle: Some("Apply layout".to_string()),
        score,
        provider_id: "windows".to_string(),
        icon: None,
        actions: vec![
            Action::new("apply", "Apply layout"),
            Action::destructive("remove", "Remove layout"),
        ],
    };
    match command {
        LayoutCmd::List => {
            let names = store.list_layouts();
            if names.is_empty() {
                return vec![hint_row(
                    "No saved layouts",
                    "Save one with 'layout save <name>'",
                )];
            }
            let total = names.len();
            names
                .iter()
                .take(max_results)
                .enumerate()
                .map(|(pos, name)| apply_item(name, (total - pos) as f32))
                .collect()
        }
        LayoutCmd::Apply(text) => {
            let mut items: Vec<ResultItem> = store
                .list_layouts()
                .iter()
                .filter_map(|name| fuzzy_score(&text, name).map(|score| apply_item(name, score)))
                .collect();
            items.sort_by(|a, b| b.score.total_cmp(&a.score));
            items.truncate(max_results);
            if items.is_empty() {
                return vec![hint_row(
                    format!("No layout matches '{text}'"),
                    "'layout' lists saved layouts; 'layout save <name>' creates one",
                )];
            }
            items
        }
        LayoutCmd::Save(name) => {
            let capturable = snap
                .windows
                .iter()
                .filter(|w| !w.app_class.is_empty())
                .count();
            vec![ResultItem {
                id: format!("{ID_PREFIX}layout:save:{name}"),
                title: format!("Save layout '{name}'"),
                subtitle: Some(format!(
                    "Capture the current arrangement — {capturable} window{}",
                    if capturable == 1 { "" } else { "s" }
                )),
                score: 1.0,
                provider_id: "windows".to_string(),
                icon: None,
                actions: vec![Action::new("save", "Save layout")],
            }]
        }
        LayoutCmd::Remove(name) => {
            if !store.list_layouts().iter().any(|n| n == &name) {
                return vec![hint_row(
                    format!("No saved layout named '{name}'"),
                    "'layout' lists saved layouts",
                )];
            }
            vec![ResultItem {
                id: format!("{ID_PREFIX}layout:remove:{name}"),
                title: format!("Remove layout '{name}'"),
                subtitle: Some("Delete this saved layout".to_string()),
                score: 1.0,
                provider_id: "windows".to_string(),
                icon: None,
                actions: vec![Action::destructive("remove", "Remove layout")],
            }]
        }
        LayoutCmd::Bad { usage } => vec![hint_row("Layouts", usage)],
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use palette_platform::windows::{Rect, WindowCaps};

    use super::*;

    const UUID_A: &str = "11111111-1111-4111-8111-111111111111";
    const UUID_B: &str = "22222222-2222-4222-8222-222222222222";
    const UUID_C: &str = "33333333-3333-4333-8333-333333333333";

    fn outputs() -> Vec<OutputInfo> {
        vec![
            OutputInfo {
                name: "DP-1".into(),
                geometry: Rect {
                    x: 0,
                    y: 0,
                    w: 2560,
                    h: 1440,
                },
                active: true,
            },
            OutputInfo {
                name: "DP-2".into(),
                geometry: Rect {
                    x: 2560,
                    y: 0,
                    w: 1920,
                    h: 1080,
                },
                active: false,
            },
        ]
    }

    fn window(id: &str, title: &str, class: &str, output: &str, geometry: Rect) -> WindowInfo {
        WindowInfo {
            id: id.into(),
            title: title.into(),
            app_class: class.into(),
            pid: Some(100),
            output: output.into(),
            geometry,
            minimized: false,
            active: false,
            keep_above: false,
            desktop: Some(1),
            fullscreen: false,
        }
    }

    fn snapshot() -> DesktopSnapshot {
        let mut kitty = window(
            UUID_A,
            "kitty — dev",
            "kitty",
            "DP-1",
            Rect {
                x: 0,
                y: 0,
                w: 800,
                h: 600,
            },
        );
        kitty.active = true;
        let mut chromium = window(
            UUID_B,
            "Palette Docs — Chromium",
            "chromium",
            "DP-2",
            Rect {
                x: 2600,
                y: 40,
                w: 1200,
                h: 900,
            },
        );
        chromium.minimized = true;
        DesktopSnapshot {
            windows: vec![kitty, chromium],
            outputs: outputs(),
            workspaces: 3,
            current_workspace: 1,
        }
    }

    #[derive(Clone, Copy)]
    enum FailMode {
        None,
        Gone,
        Timeout,
    }

    struct FakeBackend {
        snap: DesktopSnapshot,
        fail: FailMode,
        caps: WindowCaps,
        acts: StdMutex<Vec<(String, WindowAction)>>,
        switches: StdMutex<Vec<u32>>,
    }

    impl FakeBackend {
        fn new(fail: FailMode) -> Arc<Self> {
            Self::with_snapshot(fail, snapshot())
        }

        fn with_snapshot(fail: FailMode, snap: DesktopSnapshot) -> Arc<Self> {
            Self::with_caps(fail, snap, WindowCaps::all())
        }

        fn with_caps(fail: FailMode, snap: DesktopSnapshot, caps: WindowCaps) -> Arc<Self> {
            Arc::new(Self {
                snap,
                fail,
                caps,
                acts: StdMutex::new(vec![]),
                switches: StdMutex::new(vec![]),
            })
        }
    }

    #[async_trait]
    impl WindowBackend for FakeBackend {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn caps(&self) -> WindowCaps {
            self.caps
        }
        async fn snapshot(&self) -> Result<DesktopSnapshot, WindowError> {
            Ok(self.snap.clone())
        }
        async fn act(&self, window_id: &str, action: WindowAction) -> Result<(), WindowError> {
            self.acts
                .lock()
                .unwrap()
                .push((window_id.to_string(), action));
            match self.fail {
                FailMode::None => Ok(()),
                FailMode::Gone => Err(WindowError::WindowGone(window_id.to_string())),
                FailMode::Timeout => Err(WindowError::Timeout),
            }
        }
        async fn switch_workspace(&self, index: u32) -> Result<(), WindowError> {
            self.switches.lock().unwrap().push(index);
            match self.fail {
                FailMode::None => Ok(()),
                FailMode::Gone => Err(WindowError::Backend("no-such-workspace".into())),
                FailMode::Timeout => Err(WindowError::Timeout),
            }
        }
    }

    fn provider(fail: FailMode) -> (WindowsProvider, Arc<FakeBackend>) {
        let backend = FakeBackend::new(fail);
        (WindowsProvider::new(Some(backend.clone()), None), backend)
    }

    /// A provider wired to a real (temp-file) usage store for layout tests.
    fn provider_with_store(
        fail: FailMode,
    ) -> (WindowsProvider, Arc<FakeBackend>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = UsageStore::open(&dir.path().join("test.db")).expect("open store");
        let backend = FakeBackend::new(fail);
        (
            WindowsProvider::new(Some(backend.clone()), Some(store)),
            backend,
            dir,
        )
    }

    fn ctx(raw: &str) -> QueryContext {
        let parsed = palette_core::parse_query(raw);
        QueryContext {
            query_id: 1,
            raw: raw.to_string(),
            term: parsed.term,
            prefix: parsed.prefix,
            max_results: 32,
        }
    }

    fn exec(item_id: &str, action_id: &str) -> ExecuteRequest {
        ExecuteRequest {
            item_id: item_id.into(),
            action_id: action_id.into(),
            provider_id: "windows".into(),
            query_id: 1,
        }
    }

    // ---- capability gating ------------------------------------------

    /// The niri backend's advertised capability set (no minimize /
    /// maximize / keep-above / tile / pin / opacity / swap).
    fn niri_like_caps() -> WindowCaps {
        WindowCaps::LIST
            | WindowCaps::FOCUS
            | WindowCaps::CLOSE
            | WindowCaps::FULLSCREEN
            | WindowCaps::MOVE
            | WindowCaps::RESIZE
            | WindowCaps::MOVE_TO_OUTPUT
            | WindowCaps::WORKSPACES
    }

    fn provider_with_caps(caps: WindowCaps) -> WindowsProvider {
        let backend = FakeBackend::with_caps(FailMode::None, snapshot(), caps);
        WindowsProvider::new(Some(backend), None)
    }

    #[tokio::test]
    async fn unsupported_prefix_yields_one_hint_row() {
        let provider = provider_with_caps(niri_like_caps());
        for raw in [
            "pin kitty",
            "opacity kitty 80",
            "minimize kitty",
            "tile kitty left",
        ] {
            let items = provider
                .query(&ctx(raw), CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(items.len(), 1, "{raw}: expected one hint row");
            assert_eq!(items[0].id, HINT_ID, "{raw}");
            assert!(items[0].title.contains("isn't available"), "{raw}");
        }
    }

    #[tokio::test]
    async fn unsupported_arg_form_yields_hint_but_prefix_still_works() {
        // No WORKSPACES: `move X workspace N` gates, plain `move X DP-1`
        // still produces window rows.
        let caps = niri_like_caps() - WindowCaps::WORKSPACES;
        let provider = provider_with_caps(caps);
        let items = provider
            .query(&ctx("move kitty workspace 2"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, HINT_ID);

        let items = provider
            .query(&ctx("move kitty DP-1"), CancellationToken::new())
            .await
            .unwrap();
        assert!(!items.is_empty());
        assert_ne!(items[0].id, HINT_ID);
    }

    #[tokio::test]
    async fn general_action_set_prunes_to_caps() {
        let provider = provider_with_caps(niri_like_caps());
        let items = provider
            .query(&ctx("win kitty"), CancellationToken::new())
            .await
            .unwrap();
        let ids: Vec<&str> = items[0].actions.iter().map(|a| a.id.as_str()).collect();
        assert!(ids.contains(&"focus"));
        assert!(ids.contains(&"close"));
        assert!(!ids.contains(&"toggle-minimize"));
        assert!(!ids.contains(&"toggle-maximize"));
        assert!(!ids.contains(&"keep-above"));

        // Full caps keep the full set.
        let full = provider_with_caps(WindowCaps::all());
        let items = full
            .query(&ctx("win kitty"), CancellationToken::new())
            .await
            .unwrap();
        let ids: Vec<&str> = items[0].actions.iter().map(|a| a.id.as_str()).collect();
        assert!(ids.contains(&"toggle-minimize"));
        assert!(ids.contains(&"keep-above"));
    }

    #[tokio::test]
    async fn workspace_prefix_gates_on_caps() {
        let provider = provider_with_caps(niri_like_caps() - WindowCaps::WORKSPACES);
        let items = provider
            .query(&ctx("workspace 2"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, HINT_ID);
    }

    // ---- grammar ----------------------------------------------------

    #[test]
    fn grammar_table() {
        let outs = outputs();
        let cases: &[(Prefix, &str, &str, Option<PendingArg>)] = &[
            (Prefix::Win, "chrome", "chrome", None),
            (Prefix::Focus, "kitty dev", "kitty dev", None),
            (
                Prefix::Center,
                "kitty DP-1",
                "kitty",
                Some(PendingArg::Center {
                    output: "DP-1".into(),
                }),
            ),
            // Case-insensitive output match resolves to the canonical name.
            (
                Prefix::Center,
                "kitty dp-2",
                "kitty",
                Some(PendingArg::Center {
                    output: "DP-2".into(),
                }),
            ),
            // Last token not a known output stays in the needle.
            (Prefix::Center, "kitty banana", "kitty banana", None),
            (
                Prefix::Move,
                "chrome monitor 2",
                "chrome",
                Some(PendingArg::MoveToOutput {
                    output: "DP-2".into(),
                }),
            ),
            (
                Prefix::Move,
                "chrome monitor 1",
                "chrome",
                Some(PendingArg::MoveToOutput {
                    output: "DP-1".into(),
                }),
            ),
            // No third monitor: recognizable shape, but nothing to target.
            (Prefix::Move, "chrome monitor 3", "chrome monitor 3", None),
            (
                Prefix::Move,
                "chrome DP-2",
                "chrome",
                Some(PendingArg::MoveToOutput {
                    output: "DP-2".into(),
                }),
            ),
            (
                Prefix::Move,
                "x 200 300",
                "x",
                Some(PendingArg::MoveTo { x: 200, y: 300 }),
            ),
            (
                Prefix::Move,
                "term -100 50",
                "term",
                Some(PendingArg::MoveTo { x: -100, y: 50 }),
            ),
            // Bare coordinates without a needle are not a command.
            (Prefix::Move, "200 300", "200 300", None),
            (Prefix::Move, "chrome", "chrome", None),
            (
                Prefix::Resize,
                "terminal 1200 800",
                "terminal",
                Some(PendingArg::Resize { w: 1200, h: 800 }),
            ),
            (Prefix::Resize, "terminal", "terminal", None),
            // Zero and negative dimensions never parse as a resize.
            (Prefix::Resize, "kitty 0 100", "kitty 0 100", None),
            (Prefix::Resize, "kitty -900 600", "kitty -900 600", None),
            // move <needle> workspace <N> — bounded by the live count (3).
            (
                Prefix::Move,
                "discord workspace 2",
                "discord",
                Some(PendingArg::MoveToWorkspace { index: 2 }),
            ),
            (
                Prefix::Move,
                "discord workspace 5",
                "discord workspace 5",
                None,
            ),
            (
                Prefix::Move,
                "discord workspace 0",
                "discord workspace 0",
                None,
            ),
            // tile: every edge alias, last token.
            (
                Prefix::Tile,
                "chrome left",
                "chrome",
                Some(PendingArg::Tile {
                    edge: TileEdge::Left,
                }),
            ),
            (
                Prefix::Tile,
                "chrome RIGHT",
                "chrome",
                Some(PendingArg::Tile {
                    edge: TileEdge::Right,
                }),
            ),
            (
                Prefix::Tile,
                "kitty dev top",
                "kitty dev",
                Some(PendingArg::Tile {
                    edge: TileEdge::Top,
                }),
            ),
            (
                Prefix::Tile,
                "x bottom",
                "x",
                Some(PendingArg::Tile {
                    edge: TileEdge::Bottom,
                }),
            ),
            (
                Prefix::Tile,
                "x tl",
                "x",
                Some(PendingArg::Tile {
                    edge: TileEdge::TopLeft,
                }),
            ),
            (
                Prefix::Tile,
                "x tr",
                "x",
                Some(PendingArg::Tile {
                    edge: TileEdge::TopRight,
                }),
            ),
            (
                Prefix::Tile,
                "x bl",
                "x",
                Some(PendingArg::Tile {
                    edge: TileEdge::BottomLeft,
                }),
            ),
            (
                Prefix::Tile,
                "x br",
                "x",
                Some(PendingArg::Tile {
                    edge: TileEdge::BottomRight,
                }),
            ),
            // Bare edge: every window with the pending tile.
            (
                Prefix::Tile,
                "left",
                "",
                Some(PendingArg::Tile {
                    edge: TileEdge::Left,
                }),
            ),
            // Missing/invalid edge: the whole term stays in the needle
            // (the matched rows hint at the edge set).
            (Prefix::Tile, "chrome", "chrome", None),
            (Prefix::Tile, "chrome middle", "chrome middle", None),
            // opacity: bounded percent.
            (
                Prefix::Opacity,
                "kitty 80",
                "kitty",
                Some(PendingArg::Opacity { percent: 80 }),
            ),
            (
                Prefix::Opacity,
                "kitty 10",
                "kitty",
                Some(PendingArg::Opacity { percent: 10 }),
            ),
            (
                Prefix::Opacity,
                "kitty 100",
                "kitty",
                Some(PendingArg::Opacity { percent: 100 }),
            ),
            // Out-of-range percents drop out of the needle so the hint
            // row can show on the matched windows.
            (Prefix::Opacity, "kitty 5", "kitty", None),
            (Prefix::Opacity, "kitty 0", "kitty", None),
            (Prefix::Opacity, "kitty 101", "kitty", None),
            (Prefix::Opacity, "kitty 255", "kitty", None),
            (Prefix::Opacity, "kitty", "kitty", None),
            // Prefix-implied toggles carry their arg even with no needle.
            (
                Prefix::Fullscreen,
                "firefox",
                "firefox",
                Some(PendingArg::Fullscreen),
            ),
            (Prefix::Fullscreen, "", "", Some(PendingArg::Fullscreen)),
            (Prefix::Float, "spotify", "spotify", Some(PendingArg::Float)),
            (Prefix::Pin, "kitty", "kitty", Some(PendingArg::Pin)),
            // close/minimize rows are plain; the prefix picks the action.
            (Prefix::Close, "discord", "discord", None),
            (Prefix::Minimize, "steam", "steam", None),
        ];
        for (prefix, term, needle, arg) in cases {
            let got = parse_window_command(*prefix, term, &outs, 3);
            assert_eq!(&got.needle, needle, "needle for {prefix:?} {term:?}");
            assert_eq!(&got.arg, arg, "arg for {prefix:?} {term:?}");
        }
    }

    // ---- id encoding -------------------------------------------------

    #[test]
    fn item_id_round_trips_through_encode_and_parse() {
        let args = [
            None,
            Some(PendingArg::Center {
                output: "DP-1".into(),
            }),
            Some(PendingArg::MoveTo { x: -200, y: 300 }),
            Some(PendingArg::MoveToOutput {
                output: "DP-2".into(),
            }),
            Some(PendingArg::Resize { w: 1200, h: 800 }),
            Some(PendingArg::Tile {
                edge: TileEdge::TopLeft,
            }),
            Some(PendingArg::Fullscreen),
            Some(PendingArg::Float),
            Some(PendingArg::Pin),
            Some(PendingArg::Opacity { percent: 80 }),
            Some(PendingArg::MoveToWorkspace { index: 5 }),
            Some(PendingArg::Swap {
                other: UUID_B.into(),
            }),
        ];
        for arg in args {
            let id = encode_item_id(UUID_A, arg.as_ref());
            let parsed = parse_item_id(&id).unwrap_or_else(|| panic!("{id:?} should parse"));
            match parsed {
                ParsedItem::Window {
                    id: window,
                    arg: back,
                } => {
                    assert_eq!(window, UUID_A);
                    assert_eq!(back, arg, "round trip of {id:?}");
                }
                other => panic!("{id:?} decoded as {other:?}"),
            }
        }
    }

    /// Hyprland window addresses are the second legitimate id shape:
    /// they round-trip everywhere a uuid does, including as a swap's
    /// other id (and mixed with a uuid — backends are never mixed in
    /// practice, but the id grammar is backend-agnostic).
    #[test]
    fn hyprland_addresses_are_accepted_as_window_ids() {
        const ADDR_A: &str = "0x55f13ea11a20";
        const ADDR_B: &str = "0x1";
        for arg in [
            None,
            Some(PendingArg::Tile {
                edge: TileEdge::Left,
            }),
            Some(PendingArg::Opacity { percent: 40 }),
            Some(PendingArg::Swap {
                other: ADDR_B.into(),
            }),
            Some(PendingArg::Swap {
                other: UUID_B.into(),
            }),
        ] {
            let id = encode_item_id(ADDR_A, arg.as_ref());
            match parse_item_id(&id) {
                Some(ParsedItem::Window {
                    id: window,
                    arg: back,
                }) => {
                    assert_eq!(window, ADDR_A);
                    assert_eq!(back, arg, "round trip of {id:?}");
                }
                other => panic!("{id:?} decoded as {other:?}"),
            }
        }
        // And an address as a uuid-window's swap target.
        match parse_item_id(&format!("windows:{UUID_A}#swap:{ADDR_B}")) {
            Some(ParsedItem::Window { id: window, arg }) => {
                assert_eq!(window, UUID_A);
                assert_eq!(
                    arg,
                    Some(PendingArg::Swap {
                        other: ADDR_B.into()
                    })
                );
            }
            other => panic!("uuid#swap:address decoded as {other:?}"),
        }
    }

    #[test]
    fn workspace_and_layout_ids_parse() {
        assert_eq!(
            parse_item_id("windows:ws:3"),
            Some(ParsedItem::Workspace(3))
        );
        assert_eq!(
            parse_item_id("windows:layout:apply:coding"),
            Some(ParsedItem::Layout {
                verb: LayoutVerb::Apply,
                name: "coding"
            })
        );
        assert_eq!(
            parse_item_id("windows:layout:save:my_layout-2"),
            Some(ParsedItem::Layout {
                verb: LayoutVerb::Save,
                name: "my_layout-2"
            })
        );
        assert_eq!(
            parse_item_id("windows:layout:remove:coding"),
            Some(ParsedItem::Layout {
                verb: LayoutVerb::Remove,
                name: "coding"
            })
        );
        assert_eq!(parse_item_id("windows:hint"), Some(ParsedItem::Hint));
    }

    #[test]
    fn numeric_ids_are_accepted_for_niri_and_sway() {
        // Bare u64 ids (niri/sway backends) round-trip like uuid/address.
        for id in ["1", "42", "18446744073709551615"] {
            assert!(valid_window_id(id), "{id:?} should be a valid window id");
            let item = format!("windows:{id}");
            assert!(
                parse_item_id(&item).is_some(),
                "{item:?} should parse as a window item"
            );
        }
        for bad in [
            "",
            "-1",
            "+1",
            "1 ",
            " 1",
            "18446744073709551616", // u64::MAX + 1 → parse fails
            "1e5",
            "0x1g",
        ] {
            assert!(!valid_numeric_id(bad), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn hostile_item_ids_are_rejected() {
        let bad = [
            "apps:firefox.desktop",
            "windows:",
            "windows:not-a-uuid",
            "windows:11111111-1111-4111-8111-11111111111g", // non-hex
            &format!("windows:{UUID_A}#center:DP-1;rm -rf"),
            &format!("windows:{UUID_A}#center:"),
            &format!("windows:{UUID_A}#move:abc,3"),
            &format!("windows:{UUID_A}#move:1,2,3"),
            &format!("windows:{UUID_A}#move-output:DP 2"),
            &format!("windows:{UUID_A}#resize:0x600"),
            &format!("windows:{UUID_A}#resize:900x"),
            &format!("windows:{UUID_A}#resize:900x600x2"),
            &format!("windows:{UUID_A}#launch:x"),
            &format!("windows:{UUID_A}#"),
            "windows:\"});evil()//#center:DP-1",
            // New-fragment hostiles: out-of-vocabulary edges, unbounded
            // ints, non-uuid swap targets, bad layout verbs/names.
            &format!("windows:{UUID_A}#tile:middle"),
            &format!("windows:{UUID_A}#tile:LEFT"),
            &format!("windows:{UUID_A}#tile:"),
            &format!("windows:{UUID_A}#opacity:5"),
            &format!("windows:{UUID_A}#opacity:101"),
            &format!("windows:{UUID_A}#opacity:80;evil"),
            &format!("windows:{UUID_A}#workspace:0"),
            &format!("windows:{UUID_A}#workspace:-1"),
            &format!("windows:{UUID_A}#swap:not-a-uuid"),
            &format!("windows:{UUID_A}#swap:"),
            &format!("windows:{UUID_A}#fullscreen:x"),
            // Address-shaped hostiles: almost-but-not-quite the exact
            // `0x` + 1–16 lowercase hex digits Hyprland shape.
            "windows:0xZZ",
            "windows:0x",
            "windows:1x5f",
            "windows:0x5f;rm",
            "windows:0X5F",                // uppercase prefix
            "windows:0x5F",                // uppercase hex digit
            "windows:0x1ffffffffffffffff", // 17 digits
            "windows:0x5f 0x60",           // embedded space
            &format!("windows:{UUID_A}#swap:0xZZ"),
            &format!("windows:{UUID_A}#swap:0x"),
            &format!("windows:{UUID_A}#swap:0x5f;rm"),
            "windows:ws:0",
            "windows:ws:abc",
            "windows:ws:",
            "windows:layout:apply:Bad Name",
            "windows:layout:apply:save",
            "windows:layout:launch:coding",
            "windows:layout:apply:",
            "windows:layout:apply:-leading-dash",
            "windows:layout:apply:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", // 33 chars
            "windows:hint:extra",
        ];
        for id in bad {
            assert_eq!(parse_item_id(id), None, "{id:?} should be rejected");
        }
    }

    #[test]
    fn layout_name_validation() {
        for good in ["coding", "a", "0", "my-layout_2", "x".repeat(32).as_str()] {
            assert!(valid_layout_name(good), "{good:?} should be valid");
        }
        for bad in [
            "",
            "Coding",
            "-lead",
            "_lead",
            "has space",
            "save",
            "remove",
            "rm",
            "list",
            "x".repeat(33).as_str(),
            "emoji🐛",
        ] {
            assert!(!valid_layout_name(bad), "{bad:?} should be invalid");
        }
    }

    // ---- query -------------------------------------------------------

    #[tokio::test]
    async fn bare_win_lists_all_windows_in_mru_order() {
        let (provider, _) = provider(FailMode::None);
        let items = provider
            .query(&ctx("win"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, format!("windows:{UUID_A}"));
        assert_eq!(items[1].id, format!("windows:{UUID_B}"));
        assert!(items[0].score > items[1].score, "MRU order must win");
        assert_eq!(items[0].subtitle.as_deref(), Some("Focus — kitty on DP-1"));
        let ids: Vec<&str> = items[0].actions.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "focus",
                "close",
                "toggle-minimize",
                "toggle-maximize",
                "keep-above"
            ]
        );
        assert!(items[0].actions[1].destructive, "close is destructive");
        // The minimized window's toggle offers to restore instead.
        assert_eq!(items[1].actions[2].label, "Restore");
    }

    #[tokio::test]
    async fn focus_prefix_fuzzy_matches_title_and_class() {
        let (provider, _) = provider(FailMode::None);
        let items = provider
            .query(&ctx("focus chromi"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1, "only the chromium window matches");
        assert_eq!(items[0].id, format!("windows:{UUID_B}"));
        assert_eq!(items[0].icon, Some(IconHint::Named("chromium".into())));
    }

    #[tokio::test]
    async fn center_with_output_encodes_the_pending_action() {
        let (provider, _) = provider(FailMode::None);
        let items = provider
            .query(&ctx("center kitty DP-2"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, format!("windows:{UUID_A}#center:DP-2"));
        assert_eq!(items[0].subtitle.as_deref(), Some("Center on DP-2"));
        let ids: Vec<&str> = items[0].actions.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["center"], "argument rows carry exactly one action");
    }

    #[tokio::test]
    async fn incomplete_resize_hints_usage_and_only_focuses() {
        let (provider, _) = provider(FailMode::None);
        let items = provider
            .query(&ctx("resize kitty"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, format!("windows:{UUID_A}"));
        assert!(
            items[0]
                .subtitle
                .as_deref()
                .unwrap()
                .starts_with("Resize —")
        );
        assert_eq!(items[0].actions.len(), 1);
        assert_eq!(items[0].actions[0].id, "focus");
    }

    #[tokio::test]
    async fn no_backend_yields_empty_results_not_errors() {
        let provider = WindowsProvider::new(None, None);
        for raw in ["win", "focus kitty", "anything"] {
            let items = provider
                .query(&ctx(raw), CancellationToken::new())
                .await
                .unwrap();
            assert!(items.is_empty(), "{raw:?} should yield nothing");
        }
    }

    // ---- execute -----------------------------------------------------

    #[tokio::test]
    async fn execute_focus_hides_the_overlay_and_dispatches() {
        let (provider, backend) = provider(FailMode::None);
        let outcome = provider
            .execute(&exec(&format!("windows:{UUID_A}"), "focus"))
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::HideWindow);
        let acts = backend.acts.lock().unwrap();
        assert_eq!(acts.as_slice(), [(UUID_A.to_string(), WindowAction::Focus)]);
    }

    #[tokio::test]
    async fn execute_decodes_pending_actions() {
        let (provider, backend) = provider(FailMode::None);
        let cases = [
            (
                format!("windows:{UUID_A}#center:DP-2"),
                "center",
                WindowAction::Center {
                    output: Some("DP-2".into()),
                },
            ),
            (
                format!("windows:{UUID_A}#move:200,300"),
                "move",
                WindowAction::MoveTo { x: 200, y: 300 },
            ),
            (
                format!("windows:{UUID_A}#move-output:DP-2"),
                "move-output",
                WindowAction::MoveToOutput {
                    output: "DP-2".into(),
                },
            ),
            (
                format!("windows:{UUID_A}#resize:1200x800"),
                "resize",
                WindowAction::Resize { w: 1200, h: 800 },
            ),
            (
                format!("windows:{UUID_A}"),
                "center",
                WindowAction::Center { output: None },
            ),
        ];
        for (item_id, action_id, expected) in &cases {
            let outcome = provider.execute(&exec(item_id, action_id)).await.unwrap();
            assert_eq!(outcome, ExecOutcome::HideWindow);
            let last = backend.acts.lock().unwrap().last().cloned().unwrap();
            assert_eq!(&last.1, expected, "dispatch for {item_id:?}");
            assert_eq!(last.0, UUID_A);
        }
    }

    #[tokio::test]
    async fn execute_rejects_action_and_fragment_mismatches() {
        let (provider, backend) = provider(FailMode::None);
        let bad = [
            (format!("windows:{UUID_A}#resize:900x600"), "focus"),
            (format!("windows:{UUID_A}#center:DP-1"), "move"),
            (format!("windows:{UUID_A}"), "resize"),
            (format!("windows:{UUID_A}"), "launch"),
            (format!("windows:{UUID_A}#center:DP-1;x"), "center"),
            ("windows:not-a-uuid".to_string(), "focus"),
        ];
        for (item_id, action_id) in &bad {
            let err = provider
                .execute(&exec(item_id, action_id))
                .await
                .unwrap_err();
            assert!(
                matches!(err, ProviderError::UnknownItem(_)),
                "{item_id:?}/{action_id:?} gave {err:?}"
            );
        }
        assert!(
            backend.acts.lock().unwrap().is_empty(),
            "nothing may reach the backend"
        );
    }

    #[tokio::test]
    async fn window_gone_refreshes_instead_of_erroring() {
        let (provider, _) = provider(FailMode::Gone);
        let outcome = provider
            .execute(&exec(&format!("windows:{UUID_A}"), "close"))
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::RefreshQuery);
    }

    #[tokio::test]
    async fn backend_timeout_surfaces_as_unavailable() {
        let (provider, _) = provider(FailMode::Timeout);
        let err = provider
            .execute(&exec(&format!("windows:{UUID_A}"), "focus"))
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Unavailable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn execute_without_backend_is_unavailable() {
        let provider = WindowsProvider::new(None, None);
        let err = provider
            .execute(&exec(&format!("windows:{UUID_A}"), "focus"))
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Unavailable(_)), "{err:?}");
    }

    // ---- new verbs: query shape ---------------------------------------

    #[tokio::test]
    async fn tile_with_edge_encodes_the_pending_action() {
        let (provider, _) = provider(FailMode::None);
        let items = provider
            .query(&ctx("tile kitty left"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, format!("windows:{UUID_A}#tile:left"));
        assert_eq!(items[0].subtitle.as_deref(), Some("Tile left on DP-1"));
        assert_eq!(items[0].actions.len(), 1);
        assert_eq!(items[0].actions[0].id, "tile");
    }

    #[tokio::test]
    async fn tile_without_edge_hints_the_edge_set() {
        let (provider, _) = provider(FailMode::None);
        let items = provider
            .query(&ctx("tile kitty"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert!(
            items[0]
                .subtitle
                .as_deref()
                .unwrap()
                .contains("left|right|top|bottom|tl|tr|bl|br"),
            "{:?}",
            items[0].subtitle
        );
        assert_eq!(items[0].actions[0].id, "focus");
    }

    #[tokio::test]
    async fn out_of_range_opacity_hints_instead_of_matching_nothing() {
        let (provider, _) = provider(FailMode::None);
        let items = provider
            .query(&ctx("opacity kitty 5"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1, "the kitty row should still show");
        assert!(
            items[0].subtitle.as_deref().unwrap().contains("10–100"),
            "{:?}",
            items[0].subtitle
        );
        assert_eq!(items[0].actions[0].id, "focus", "hint rows only focus");
    }

    #[tokio::test]
    async fn close_prefix_close_action_is_not_destructive() {
        let (provider, _) = provider(FailMode::None);
        let items = provider
            .query(&ctx("close kitty"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].actions[0].id, "close");
        assert!(
            !items[0].actions[0].destructive,
            "the explicit close prefix is the intent — mirrors kill"
        );
        // …while under `win` the close action stays destructive.
        let items = provider
            .query(&ctx("win kitty"), CancellationToken::new())
            .await
            .unwrap();
        let close = items[0].actions.iter().find(|a| a.id == "close").unwrap();
        assert!(close.destructive);
    }

    #[tokio::test]
    async fn minimize_prefix_defaults_to_toggle_minimize() {
        let (provider, _) = provider(FailMode::None);
        let items = provider
            .query(&ctx("minimize chromium"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].actions[0].id, "toggle-minimize");
        // The chromium fixture window is minimized: offer restore.
        assert_eq!(items[0].actions[0].label, "Restore");
    }

    #[tokio::test]
    async fn fullscreen_pin_float_carry_their_fragments() {
        let (provider, _) = provider(FailMode::None);
        for (raw, fragment, action) in [
            ("fullscreen kitty", "#fullscreen", "fullscreen"),
            ("float kitty", "#float", "float"),
            ("pin kitty", "#pin", "pin"),
        ] {
            let items = provider
                .query(&ctx(raw), CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(items.len(), 1, "{raw}");
            assert_eq!(items[0].id, format!("windows:{UUID_A}{fragment}"));
            assert_eq!(items[0].actions[0].id, action);
        }
    }

    #[tokio::test]
    async fn bare_fullscreen_lists_every_window_with_the_pending_toggle() {
        let (provider, _) = provider(FailMode::None);
        let items = provider
            .query(&ctx("fullscreen"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| i.id.ends_with("#fullscreen")));
    }

    // ---- workspace rows ------------------------------------------------

    #[tokio::test]
    async fn bare_workspace_lists_all_with_current_marked() {
        let (provider, _) = provider(FailMode::None);
        let items = provider
            .query(&ctx("workspace"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].id, "windows:ws:1");
        assert!(
            items[0].subtitle.as_deref().unwrap().ends_with("— current"),
            "{:?}",
            items[0].subtitle
        );
        assert_eq!(items[0].actions[0].id, "noop", "current row is a no-op");
        assert_eq!(items[1].id, "windows:ws:2");
        assert_eq!(items[1].actions[0].id, "switch");
        assert!(items[0].score > items[1].score, "1..N order is preserved");
    }

    #[tokio::test]
    async fn workspace_with_index_yields_one_switch_row() {
        let (provider, backend) = provider(FailMode::None);
        let items = provider
            .query(&ctx("workspace 3"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "windows:ws:3");
        assert_eq!(items[0].subtitle.as_deref(), Some("Switch to workspace 3"));

        let outcome = provider
            .execute(&exec("windows:ws:3", "switch"))
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::HideWindow);
        assert_eq!(backend.switches.lock().unwrap().as_slice(), [3]);
    }

    #[tokio::test]
    async fn out_of_range_workspace_hints() {
        let (provider, _) = provider(FailMode::None);
        for raw in ["workspace 4", "workspace 0", "workspace abc"] {
            let items = provider
                .query(&ctx(raw), CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(items.len(), 1, "{raw}");
            assert_eq!(items[0].id, HINT_ID, "{raw}");
            assert!(items[0].subtitle.as_deref().unwrap().contains("1–3"));
        }
        // The hint's noop keeps the palette open.
        let outcome = provider.execute(&exec(HINT_ID, "noop")).await.unwrap();
        assert_eq!(outcome, ExecOutcome::KeepOpen);
    }

    #[tokio::test]
    async fn current_workspace_noop_keeps_open_and_never_switches() {
        let (provider, backend) = provider(FailMode::None);
        let outcome = provider
            .execute(&exec("windows:ws:1", "noop"))
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::KeepOpen);
        assert!(backend.switches.lock().unwrap().is_empty());
    }

    // ---- swap ----------------------------------------------------------

    fn swap_snapshot() -> DesktopSnapshot {
        let rect = |x| Rect {
            x,
            y: 0,
            w: 800,
            h: 600,
        };
        DesktopSnapshot {
            windows: vec![
                window(UUID_A, "kitty one", "kitty", "DP-1", rect(0)),
                window(UUID_B, "kitty two", "kitty", "DP-1", rect(100)),
                window(UUID_C, "Firefox — docs", "firefox", "DP-1", rect(200)),
            ],
            outputs: outputs(),
            workspaces: 2,
            current_workspace: 1,
        }
    }

    #[test]
    fn swap_resolves_the_two_token_case() {
        let snap = swap_snapshot();
        let (i, j) = resolve_swap_pair("kitty firefox", &snap.windows).unwrap();
        assert_eq!(snap.windows[i].app_class, "kitty");
        assert_eq!(snap.windows[j].app_class, "firefox");
        assert_eq!(i, 0, "equal kitty scores break by MRU order");
    }

    #[test]
    fn swap_resolves_a_three_token_ambiguous_case() {
        // Splits: "kitty" | "kitty two"  vs  "kitty kitty" | "two".
        // The second split's left half matches nothing, so the first
        // split's pair wins: (kitty one, kitty two).
        let snap = swap_snapshot();
        let (i, j) = resolve_swap_pair("kitty kitty two", &snap.windows).unwrap();
        assert_eq!(snap.windows[i].title, "kitty one");
        assert_eq!(snap.windows[j].title, "kitty two");
    }

    #[test]
    fn swap_requires_two_different_windows() {
        let snap = swap_snapshot();
        // Both halves can only mean the firefox window.
        assert_eq!(resolve_swap_pair("firefox firefox", &snap.windows), None);
        // Identical needles across two identical windows: deterministic
        // (MRU-ordered) pair, not a self-swap.
        let (i, j) = resolve_swap_pair("kitty kitty", &snap.windows).unwrap();
        assert_eq!((i, j), (0, 1));
        // One token can never be a swap.
        assert_eq!(resolve_swap_pair("kitty", &snap.windows), None);
        assert_eq!(resolve_swap_pair("", &snap.windows), None);
    }

    #[tokio::test]
    async fn swap_query_emits_one_row_and_execute_dispatches() {
        let backend = FakeBackend::with_snapshot(FailMode::None, swap_snapshot());
        let provider = WindowsProvider::new(Some(backend.clone()), None);
        let items = provider
            .query(&ctx("swap kitty firefox"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, format!("windows:{UUID_A}#swap:{UUID_C}"));
        assert_eq!(
            items[0].subtitle.as_deref(),
            Some("Swap with firefox — kitty ⇄ firefox")
        );
        let outcome = provider.execute(&exec(&items[0].id, "swap")).await.unwrap();
        assert_eq!(outcome, ExecOutcome::HideWindow);
        let acts = backend.acts.lock().unwrap();
        assert_eq!(
            acts.as_slice(),
            [(
                UUID_A.to_string(),
                WindowAction::Swap {
                    other_id: UUID_C.to_string()
                }
            )]
        );
    }

    #[tokio::test]
    async fn unresolvable_swap_falls_back_to_hint_rows() {
        let (provider, _) = provider(FailMode::None);
        let items = provider
            .query(&ctx("swap kitty"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].subtitle.as_deref().unwrap().starts_with("Swap —"));
        assert_eq!(items[0].actions[0].id, "focus");
    }

    // ---- new verbs: execute dispatch ------------------------------------

    #[tokio::test]
    async fn execute_decodes_the_new_pending_actions() {
        let (provider, backend) = provider(FailMode::None);
        let cases = [
            (
                format!("windows:{UUID_A}#tile:br"),
                "tile",
                WindowAction::Tile {
                    edge: TileEdge::BottomRight,
                },
            ),
            (
                format!("windows:{UUID_A}#fullscreen"),
                "fullscreen",
                WindowAction::ToggleFullscreen,
            ),
            (
                format!("windows:{UUID_A}#float"),
                "float",
                WindowAction::Float,
            ),
            (
                format!("windows:{UUID_A}#pin"),
                "pin",
                WindowAction::TogglePin,
            ),
            (
                format!("windows:{UUID_A}#opacity:80"),
                "opacity",
                WindowAction::Opacity { percent: 80 },
            ),
            (
                format!("windows:{UUID_A}#workspace:2"),
                "workspace",
                WindowAction::MoveToWorkspace { index: 2 },
            ),
        ];
        for (item_id, action_id, expected) in &cases {
            let outcome = provider.execute(&exec(item_id, action_id)).await.unwrap();
            assert_eq!(outcome, ExecOutcome::HideWindow);
            let last = backend.acts.lock().unwrap().last().cloned().unwrap();
            assert_eq!(&last.1, expected, "dispatch for {item_id:?}");
            assert_eq!(last.0, UUID_A);
        }
    }

    #[tokio::test]
    async fn execute_rejects_new_fragment_action_mismatches() {
        let (provider, backend) = provider(FailMode::None);
        let bad = [
            (format!("windows:{UUID_A}#tile:left"), "focus"),
            (format!("windows:{UUID_A}#fullscreen"), "float"),
            (format!("windows:{UUID_A}"), "tile"),
            (format!("windows:{UUID_A}#opacity:80"), "workspace"),
            (format!("windows:{UUID_A}#swap:{UUID_B}"), "focus"),
            ("windows:ws:2".to_string(), "focus"),
            ("windows:layout:apply:coding".to_string(), "save"),
            ("windows:layout:save:coding".to_string(), "apply"),
            ("windows:layout:save:coding".to_string(), "remove"),
            ("windows:hint".to_string(), "focus"),
        ];
        for (item_id, action_id) in &bad {
            let err = provider
                .execute(&exec(item_id, action_id))
                .await
                .unwrap_err();
            assert!(
                matches!(err, ProviderError::UnknownItem(_)),
                "{item_id:?}/{action_id:?} gave {err:?}"
            );
        }
        assert!(
            backend.acts.lock().unwrap().is_empty(),
            "nothing may reach the backend"
        );
        assert!(backend.switches.lock().unwrap().is_empty());
    }

    // ---- layout: grammar, spec, matching, math ---------------------------

    #[test]
    fn layout_grammar_table() {
        let cases: &[(&str, LayoutCmd)] = &[
            ("", LayoutCmd::List),
            ("list", LayoutCmd::List),
            ("save coding", LayoutCmd::Save("coding".into())),
            ("save CODING", LayoutCmd::Save("coding".into())),
            ("remove coding", LayoutCmd::Remove("coding".into())),
            ("rm coding", LayoutCmd::Remove("coding".into())),
            ("coding", LayoutCmd::Apply("coding".into())),
            ("coding v2", LayoutCmd::Apply("coding v2".into())),
            (
                "save",
                LayoutCmd::Bad {
                    usage: "layout save <name> — lowercase letters, digits, '-', '_' (max 32)",
                },
            ),
            (
                "save two words",
                LayoutCmd::Bad {
                    usage: "layout save <name> — lowercase letters, digits, '-', '_' (max 32)",
                },
            ),
            // Subcommand words are not valid names.
            (
                "save list",
                LayoutCmd::Bad {
                    usage: "layout save <name> — lowercase letters, digits, '-', '_' (max 32)",
                },
            ),
            (
                "save -bad",
                LayoutCmd::Bad {
                    usage: "layout save <name> — lowercase letters, digits, '-', '_' (max 32)",
                },
            ),
            (
                "rm",
                LayoutCmd::Bad {
                    usage: "layout remove <name>",
                },
            ),
        ];
        for (term, expected) in cases {
            assert_eq!(&parse_layout_command(term), expected, "{term:?}");
        }
    }

    #[test]
    fn layout_spec_serde_round_trips() {
        let spec = LayoutSpec {
            entries: vec![
                LayoutEntry {
                    class: "kitty".into(),
                    desktop: Some(2),
                    output: "DP-1".into(),
                    rel: RelRect {
                        x: 0.0,
                        y: 0.0,
                        w: 0.6,
                        h: 1.0,
                    },
                    fullscreen: false,
                    minimized: true,
                },
                LayoutEntry {
                    class: "firefox".into(),
                    desktop: None,
                    output: "DP-2".into(),
                    rel: RelRect {
                        x: 0.5,
                        y: 0.25,
                        w: 0.5,
                        h: 0.75,
                    },
                    fullscreen: true,
                    minimized: false,
                },
            ],
        };
        let json = serde_json::to_string(&spec).unwrap();
        let back: LayoutSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(spec, back);
        // The documented shape survives field omission (serde defaults).
        let sparse: LayoutSpec = serde_json::from_str(
            r#"{ "entries": [ { "class": "kitty", "output": "DP-1",
                 "rel": {"x":0.0,"y":0.0,"w":0.6,"h":1.0} } ] }"#,
        )
        .unwrap();
        assert_eq!(sparse.entries[0].desktop, None);
        assert!(!sparse.entries[0].fullscreen && !sparse.entries[0].minimized);
    }

    #[test]
    fn layout_matching_zips_same_class_in_order() {
        let entry = |class: &str| LayoutEntry {
            class: class.into(),
            desktop: None,
            output: "DP-1".into(),
            rel: RelRect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
            },
            fullscreen: false,
            minimized: false,
        };
        let rect = Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        };
        let windows = vec![
            window(UUID_A, "kitty one", "kitty", "DP-1", rect),
            window(UUID_B, "kitty two", "kitty", "DP-1", rect),
            window(UUID_C, "Firefox", "firefox", "DP-1", rect),
        ];

        // Two kitty entries claim the two kitty windows in MRU order.
        let entries = vec![entry("kitty"), entry("kitty"), entry("firefox")];
        let matched = match_layout(&entries, &windows);
        assert_eq!(
            matched,
            vec![
                (0, UUID_A.to_string()),
                (1, UUID_B.to_string()),
                (2, UUID_C.to_string()),
            ]
        );

        // Case-insensitive class comparison.
        let entries = vec![entry("KiTTy"), entry("FIREFOX")];
        let matched = match_layout(&entries, &windows);
        assert_eq!(
            matched,
            vec![(0, UUID_A.to_string()), (1, UUID_C.to_string())]
        );

        // Unmatched entries are skipped, order preserved.
        let entries = vec![entry("ghost"), entry("firefox"), entry("kitty")];
        let matched = match_layout(&entries, &windows);
        assert_eq!(
            matched,
            vec![(1, UUID_C.to_string()), (2, UUID_A.to_string())]
        );

        // A third kitty entry finds no third kitty window.
        let entries = vec![entry("kitty"), entry("kitty"), entry("kitty")];
        let matched = match_layout(&entries, &windows);
        assert_eq!(matched.len(), 2);
    }

    #[test]
    fn layout_capture_and_apply_math_round_trip() {
        let out = Rect {
            x: 2560,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let win = Rect {
            x: 2560 + 192,
            y: 108,
            w: 960,
            h: 540,
        };
        let rel = rel_rect(win, out);
        assert!((rel.x - 0.1).abs() < 1e-9);
        assert!((rel.y - 0.1).abs() < 1e-9);
        assert!((rel.w - 0.5).abs() < 1e-9);
        assert!((rel.h - 0.5).abs() < 1e-9);
        let (x, y, w, h) = abs_rect(&rel, out);
        assert_eq!((x, y, w, h), (win.x, win.y, win.w as u32, win.h as u32));

        // Same rel applied to a different output geometry scales.
        let other = Rect {
            x: 0,
            y: 0,
            w: 3840,
            h: 2160,
        };
        let (x, y, w, h) = abs_rect(&rel, other);
        assert_eq!((x, y, w, h), (384, 216, 1920, 1080));

        // Degenerate spec never yields a zero frame.
        let (_, _, w, h) = abs_rect(
            &RelRect {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 0.0,
            },
            out,
        );
        assert_eq!((w, h), (1, 1));
    }

    #[test]
    fn capture_layout_skips_windows_without_a_class() {
        let mut snap = snapshot();
        snap.windows[0].app_class = String::new();
        let spec = capture_layout(&snap);
        assert_eq!(spec.entries.len(), 1);
        assert_eq!(spec.entries[0].class, "chromium");
        assert_eq!(spec.entries[0].output, "DP-2");
        // chromium: 2600,40 1200x900 on DP-2 (2560,0 1920x1080).
        assert!((spec.entries[0].rel.x - 40.0 / 1920.0).abs() < 1e-9);
        assert!((spec.entries[0].rel.h - 900.0 / 1080.0).abs() < 1e-9);
        assert!(spec.entries[0].minimized);
    }

    // ---- layout: end-to-end through the store ---------------------------

    #[tokio::test]
    async fn layout_save_then_list_then_apply_dispatches_frames() {
        let (provider, backend, _dir) = provider_with_store(FailMode::None);

        // Save: the row states how many windows it captures.
        let items = provider
            .query(&ctx("layout save coding"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "windows:layout:save:coding");
        assert!(items[0].subtitle.as_deref().unwrap().contains("2 windows"));
        let outcome = provider
            .execute(&exec("windows:layout:save:coding", "save"))
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::HideWindow);

        // List: apply is the default action, remove the destructive one.
        let items = provider
            .query(&ctx("layout"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "windows:layout:apply:coding");
        assert_eq!(items[0].actions[0].id, "apply");
        assert!(!items[0].actions[0].destructive);
        assert_eq!(items[0].actions[1].id, "remove");
        assert!(items[0].actions[1].destructive);

        // Fuzzy apply lookup.
        let items = provider
            .query(&ctx("layout cod"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "windows:layout:apply:coding");

        // Apply: both fixture windows are matched by class; each gets a
        // SetFrame with its own captured geometry (identity round trip),
        // and the minimized chromium keeps its minimized flag (no toggle,
        // since the spec was captured from the same state).
        let outcome = provider
            .execute(&exec("windows:layout:apply:coding", "apply"))
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::HideWindow);
        let acts = backend.acts.lock().unwrap().clone();
        assert_eq!(
            acts,
            vec![
                (
                    UUID_A.to_string(),
                    WindowAction::MoveToWorkspace { index: 1 }
                ),
                (
                    UUID_A.to_string(),
                    WindowAction::SetFrame {
                        x: 0,
                        y: 0,
                        w: 800,
                        h: 600
                    }
                ),
                (
                    UUID_B.to_string(),
                    WindowAction::MoveToWorkspace { index: 1 }
                ),
                (
                    UUID_B.to_string(),
                    WindowAction::SetFrame {
                        x: 2600,
                        y: 40,
                        w: 1200,
                        h: 900
                    }
                ),
            ]
        );

        // Remove through the destructive secondary on the list row.
        let outcome = provider
            .execute(&exec("windows:layout:apply:coding", "remove"))
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::RefreshQuery);
        let items = provider
            .query(&ctx("layout"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items[0].id, HINT_ID, "no layouts left");
    }

    #[tokio::test]
    async fn layout_apply_with_corrupt_spec_errors_with_reason() {
        let (provider, _backend, dir) = provider_with_store(FailMode::None);
        let store = UsageStore::open(&dir.path().join("test.db")).unwrap();
        store.save_layout("broken", "{ not json").unwrap();
        let err = provider
            .execute(&exec("windows:layout:apply:broken", "apply"))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ProviderError::Exec(msg) if msg.contains("corrupt")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn layout_verbs_without_store_error_or_hint() {
        let (provider, _) = provider(FailMode::None); // no store
        let items = provider
            .query(&ctx("layout"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, HINT_ID);
        for (id, action) in [
            ("windows:layout:save:coding", "save"),
            ("windows:layout:apply:coding", "apply"),
            ("windows:layout:apply:coding", "remove"),
        ] {
            let err = provider.execute(&exec(id, action)).await.unwrap_err();
            assert!(
                matches!(&err, ProviderError::Exec(msg) if msg.contains("usage store")),
                "{id}/{action}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn layout_apply_missing_name_errors() {
        let (provider, _backend, _dir) = provider_with_store(FailMode::None);
        let err = provider
            .execute(&exec("windows:layout:apply:ghost", "apply"))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ProviderError::Exec(msg) if msg.contains("no saved layout")),
            "{err:?}"
        );
        let items = provider
            .query(&ctx("layout remove ghost"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items[0].id, HINT_ID, "removing a ghost hints instead");
    }

    #[tokio::test]
    async fn layout_bad_names_hint() {
        let (provider, _backend, _dir) = provider_with_store(FailMode::None);
        for raw in ["layout save save", "layout save two words", "layout save"] {
            let items = provider
                .query(&ctx(raw), CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(items.len(), 1, "{raw}");
            assert_eq!(items[0].id, HINT_ID, "{raw}");
        }
    }

    /// LIVE layout round trip against the running KWin session and a
    /// temp-db usage store (never the real one). Ignored by default; run
    /// manually with:
    /// `cargo test -p palette-providers -- --ignored windows_live_layout --nocapture`
    ///
    /// Spawns two kitty windows with a *unique window class* so the saved
    /// spec can only ever match them — pre-existing windows are never
    /// touched, even by a frame-restoring apply.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires a live KWin Wayland session; spawns and closes kitty windows"]
    async fn windows_live_layout_roundtrip() {
        use std::process::Stdio;

        const CLASS: &str = "palette-m12-layout";

        let Some(backend) = palette_platform::windows::detect_backend().await else {
            eprintln!("SKIP: org.kde.KWin not available on the session bus");
            return;
        };
        let dir = tempfile::tempdir().expect("temp dir");
        let store = UsageStore::open(&dir.path().join("live-test.db")).expect("open store");
        let provider = WindowsProvider::new(Some(backend.clone()), Some(store.clone()));

        let mut kids = Vec::new();
        for title in ["palette-m12-a", "palette-m12-b"] {
            match std::process::Command::new("kitty")
                .args(["--class", CLASS, "--title", title, "sh", "-c", "sleep 60"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => kids.push(child),
                Err(err) => {
                    eprintln!("SKIP: could not spawn kitty: {err}");
                    return;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let cleanup = |kids: &mut Vec<std::process::Child>, store: &UsageStore| {
            store.remove_layout("palette-m12-test");
            for child in kids.iter_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        };

        let snap = backend.snapshot().await.expect("snapshot");
        let ours: Vec<WindowInfo> = snap
            .windows
            .iter()
            .filter(|w| w.app_class == CLASS)
            .cloned()
            .collect();
        if ours.len() != 2 {
            cleanup(&mut kids, &store);
            panic!("expected 2 windows of class {CLASS}, found {}", ours.len());
        }
        let saved_geo: Vec<(String, Rect)> =
            ours.iter().map(|w| (w.id.clone(), w.geometry)).collect();
        eprintln!("live windows: {saved_geo:?}");

        // Save a spec containing ONLY our class (real capture math + real
        // store; the full-desktop save path is covered by unit tests).
        let mut spec = capture_layout(&snap);
        spec.entries.retain(|e| e.class == CLASS);
        assert_eq!(spec.entries.len(), 2);
        store
            .save_layout("palette-m12-test", &serde_json::to_string(&spec).unwrap())
            .expect("save layout");
        eprintln!("layout saved: 2 entries");

        // Scatter both windows.
        for (i, (id, _)) in saved_geo.iter().enumerate() {
            let (x, y) = (60 + 120 * i as i32, 60 + 120 * i as i32);
            if let Err(err) = backend
                .act(
                    id,
                    WindowAction::SetFrame {
                        x,
                        y,
                        w: 640,
                        h: 480,
                    },
                )
                .await
            {
                cleanup(&mut kids, &store);
                panic!("scatter failed: {err}");
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Apply through the provider's execute path (id re-validation,
        // matching, math, sequential act calls).
        match provider
            .execute(&exec("windows:layout:apply:palette-m12-test", "apply"))
            .await
        {
            Ok(outcome) => {
                eprintln!("layout apply: {outcome:?}");
                assert_eq!(outcome, ExecOutcome::HideWindow);
            }
            Err(err) => {
                cleanup(&mut kids, &store);
                panic!("layout apply failed: {err}");
            }
        }
        tokio::time::sleep(Duration::from_millis(600)).await;

        let after = backend.snapshot().await.expect("snapshot after apply");
        for (id, want) in &saved_geo {
            let Some(now) = after.windows.iter().find(|w| &w.id == id) else {
                cleanup(&mut kids, &store);
                panic!("window {id} vanished");
            };
            let got = now.geometry;
            eprintln!("restored {id}: {got:?} (want {want:?})");
            let ok = (got.x - want.x).abs() <= 2
                && (got.y - want.y).abs() <= 2
                && (got.w - want.w).abs() <= 2
                && (got.h - want.h).abs() <= 2;
            if !ok {
                cleanup(&mut kids, &store);
                panic!("geometry not restored: {got:?} vs {want:?}");
            }
        }

        // Store cleanup through the provider's remove path.
        let outcome = provider
            .execute(&exec("windows:layout:apply:palette-m12-test", "remove"))
            .await
            .expect("remove layout");
        assert_eq!(outcome, ExecOutcome::RefreshQuery);
        assert!(store.list_layouts().is_empty());
        eprintln!("layout removed; store clean");

        for (id, _) in &saved_geo {
            let _ = backend.act(id, WindowAction::Close).await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        cleanup(&mut kids, &store);
        eprintln!("live layout roundtrip: ok");
    }
}
