//! GTK application wiring: single GTK instance owning the overlay window,
//! kept alive while hidden (resident-daemon model for instant show).
//!
//! IPC design: GApplication already owns the well-known bus name
//! (`dev.palette.Palette`) and forwards activation and GActions from
//! secondary invocations to the primary instance. The CLI verbs
//! (`palette toggle|show|hide`) ride that mechanism instead of a second,
//! hand-rolled DBus service fighting GTK for the name.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk4 as gtk;
use gtk4::{gio, glib, prelude::*};

use palette_core::{
    Action, BrokerConfig, ConfigStatus, EnterModifier, ExecOutcome, ExecuteRequest, IconHint,
    PaletteConfig, Provider, ProviderGroup, QueryBroker, ResultItem, ToggleSource, UiMsg,
    aggregate,
};
use palette_platform::hotkey::{self, HotkeyEvent};
use palette_providers::CalcProvider;
use palette_providers::apps::{AppEntry, AppsProvider};
use palette_providers::files::FilesProvider;
use palette_providers::port::PortProvider;
use palette_providers::procs::ProcsProvider;
use palette_providers::search::SearchProvider;
use palette_providers::snippets::SnippetsProvider;
use palette_providers::ssh::SshProvider;
use palette_providers::store::UsageStore;
use palette_providers::system::SystemProvider;
use palette_providers::timers::TimersProvider;
use palette_providers::windows::WindowsProvider;

use crate::bridge;
use crate::ui::PaletteWindow;

pub const APP_ID: &str = "dev.palette.Palette";

/// Two hotkey events inside this window are treated as one (key repeat,
/// portal double-delivery).
const TOGGLE_DEBOUNCE: Duration = Duration::from_millis(200);

pub fn run_daemon() -> anyhow::Result<()> {
    let app = gtk::Application::builder().application_id(APP_ID).build();

    app.connect_startup(|_| load_css());

    let window_cell: Rc<OnceCell<PaletteWindow>> = Rc::new(OnceCell::new());
    app.connect_activate(move |app| {
        if let Some(existing) = window_cell.get() {
            // Secondary `palette daemon` invocations land here via
            // GApplication activation forwarding.
            existing.toggle();
            return;
        }

        // Keep the process alive while the window is hidden.
        std::mem::forget(app.hold());

        let config = load_config();
        palette_platform::terminal::set_terminal_override(config.terminal.program.clone());
        palette_platform::clipboard::set_history_backend_override(
            config.backends.clipboard_history.clone(),
        );

        let palette = PaletteWindow::new(app, config.ui.width, config.ui.height);
        let (tx, rx) = async_channel::unbounded::<UiMsg>();

        // Usage history is a ranking enhancement and holds user-defined
        // search engines — a broken store degrades those features, never
        // the palette.
        let usage_store = match UsageStore::open_default() {
            Ok(store) => Some(store),
            Err(err) => {
                tracing::error!(%err, "usage store unavailable; frecency + custom engines disabled");
                None
            }
        };

        let (providers, apps) = build_providers(usage_store.clone(), &config);
        // Populate the application index off-thread; queries before it
        // completes simply see an empty index.
        {
            let apps = apps.clone();
            bridge::runtime().spawn(async move { apps.rebuild().await });
        }
        // Background reindexing on .desktop changes. Daemon-lifetime
        // resource, deliberately leaked like app.hold().
        match palette_providers::indexer::spawn_watcher(apps, bridge::runtime().handle().clone()) {
            Ok(watcher) => std::mem::forget(watcher),
            Err(err) => tracing::warn!(%err, "background reindexing disabled"),
        }

        let store = usage_store.map(Rc::new);

        let broker = Rc::new(QueryBroker::new(
            providers,
            tx.clone(),
            bridge::runtime().handle().clone(),
            BrokerConfig {
                provider_timeout: Duration::from_millis(config.general.provider_timeout_ms),
                max_results: config.general.max_results,
                weight_overrides: config.providers.weights.clone(),
            },
        ));
        let state = Rc::new(QueryState::default());
        let mode = Rc::new(RefCell::new(Mode::Results));

        // Refresh the frecency snapshot once per palette-open (not per
        // keystroke): visible-notify fires on every show.
        if let Some(store) = &store {
            state.set_frecency(store.frecency_snapshot());
            state.set_query_rows(store.query_launches());
            let store = store.clone();
            let state = state.clone();
            palette.window.connect_visible_notify(move |w| {
                if w.is_visible() {
                    state.set_frecency(store.frecency_snapshot());
                    state.set_query_rows(store.query_launches());
                }
            });
        }

        wire_controller(&palette, &broker, &state, &mode);
        register_actions(app, &palette, &tx);
        spawn_hotkey_task(tx.clone(), config.hotkey.trigger.clone());
        spawn_ui_pump(palette.clone(), state, mode, store, rx);

        palette.show();
        window_cell
            .set(palette)
            .unwrap_or_else(|_| unreachable!("activate builds the window exactly once"));
        tracing::info!("palette daemon ready (Alt+Space once bound, or `palette toggle`)");
    });

    // GTK must not parse our CLI args (clap already did).
    let exit = app.run_with_args::<&str>(&[]);
    if exit == glib::ExitCode::SUCCESS {
        Ok(())
    } else {
        anyhow::bail!("gtk application exited with {exit:?}")
    }
}

/// The v1 provider set. Returns the apps provider separately so the caller
/// can trigger index rebuilds (startup + file-watch reindexing).
fn build_providers(
    store: Option<UsageStore>,
    config: &PaletteConfig,
) -> (Vec<Arc<dyn Provider>>, Arc<AppsProvider>) {
    let apps = Arc::new(AppsProvider::new(gio_launcher()));
    // Backend detection is one DBus name check; blocking startup on it is
    // cheaper than plumbing an async constructor through GTK activate.
    let windows = bridge::runtime().block_on(WindowsProvider::detect_with_override(
        store.clone(),
        config.backends.windows.as_deref(),
    ));
    let files = Arc::new(FilesProvider::new(
        gio_url_opener(),
        &config.files.extra_roots,
        config.files.max_depth,
    ));
    {
        // Warm the bounded home walk so the first file query hits a cache.
        let files = files.clone();
        bridge::runtime().spawn(async move { files.warm().await });
    }
    // Timer completions notify via the desktop notification service; the
    // notifier hop keeps the provider crate free of DBus specifics.
    let notifier: palette_providers::timers::Notifier = Arc::new(|summary, body| {
        bridge::runtime().spawn(async move {
            if let Err(err) = palette_platform::notify::notify(&summary, &body).await {
                tracing::error!(%err, "timer notification failed");
            }
        });
    });
    let mut providers: Vec<Arc<dyn Provider>> = vec![
        apps.clone(),
        Arc::new(CalcProvider),
        Arc::new(ProcsProvider::new()),
        Arc::new(SshProvider::new()),
        Arc::new(windows),
        Arc::new(SearchProvider::new(store.clone(), gio_url_opener())),
        files,
        Arc::new(PortProvider::new()),
        Arc::new(TimersProvider::new(notifier)),
        Arc::new(SnippetsProvider::new(store)),
        Arc::new(SystemProvider::new()),
        Arc::new(palette_providers::clip::ClipProvider::new()),
    ];
    if !config.providers.disabled.is_empty() {
        providers.retain(|p| {
            let keep = !config.providers.disabled.iter().any(|d| d == p.id());
            if !keep {
                tracing::info!(provider = p.id(), "disabled by config");
            }
            keep
        });
    }
    (providers, apps)
}

/// Load `palette.toml`, writing the commented sample on first run so the
/// config is discoverable. Never fails — defaults on any problem.
fn load_config() -> PaletteConfig {
    let (config, status) = PaletteConfig::load();
    match &status {
        ConfigStatus::Loaded(path) => tracing::info!(path = %path.display(), "config loaded"),
        ConfigStatus::MissingUsingDefaults(path) => {
            tracing::info!(path = %path.display(), "no config file; writing commented sample");
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Err(err) = std::fs::write(path, palette_core::config::SAMPLE) {
                tracing::warn!(%err, "could not write sample config");
            }
        }
        ConfigStatus::InvalidUsingDefaults { path, error } => {
            tracing::error!(path = %path.display(), %error, "config invalid; using defaults");
        }
        ConfigStatus::NoConfigDir => tracing::warn!("no config directory resolvable"),
    }
    config
}

/// Open URLs with the default browser through gio (activation token on
/// Wayland, no shell). Same main-loop hop as app launching.
fn gio_url_opener() -> palette_providers::search::UrlOpener {
    Arc::new(|url: &str| {
        let url = url.to_string();
        glib::MainContext::default().invoke(move || {
            let context = gtk4::gdk::Display::default().map(|d| d.app_launch_context());
            match gio::AppInfo::launch_default_for_uri(&url, context.as_ref()) {
                Ok(()) => tracing::info!(%url, "opened in browser"),
                Err(err) => tracing::error!(%url, %err, "browser launch failed"),
            }
        });
        Ok(())
    })
}

/// Launch desktop apps through gio so Exec field codes, `Terminal=true`,
/// DBus activation, and xdg-activation focus tokens are all handled by
/// GLib instead of hand-rolled string processing. Providers call this from
/// tokio threads, so the actual launch hops onto the GTK main loop.
///
/// gio 0.22 no longer binds GDesktopAppInfo, so the entry is located
/// through `AppInfo::all()` by desktop id (a GDesktopAppInfo underneath);
/// launches are rare, the O(n) scan is irrelevant.
fn gio_launcher() -> palette_providers::apps::Launcher {
    Arc::new(|entry: &AppEntry| {
        let app_id = entry.app_id.clone();
        let name = entry.name.clone();
        glib::MainContext::default().invoke(move || {
            let wanted = format!("{app_id}.desktop");
            let Some(info) = gio::AppInfo::all()
                .into_iter()
                .find(|a| a.id().is_some_and(|id| id == wanted || id == app_id))
            else {
                tracing::error!(app_id, "gio does not know this desktop id");
                return;
            };
            let context = gtk4::gdk::Display::default().map(|d| d.app_launch_context());
            match info.launch(&[], context.as_ref()) {
                Ok(()) => tracing::info!(app = %name, "launched"),
                Err(err) => tracing::error!(app = %name, %err, "launch failed"),
            }
        });
        Ok(())
    })
}

/// Per-generation UI state. The `current` check here is the single point of
/// stale-result rejection in the whole system (see broker.rs docs).
#[derive(Default)]
struct QueryState {
    current: Cell<u64>,
    by_provider: RefCell<BTreeMap<&'static str, (f32, Vec<ResultItem>)>>,
    frecency: RefCell<std::collections::HashMap<String, f32>>,
    /// Query-tagged launch history (query, item, age-weight) for the
    /// per-query learning boost; refreshed per palette-open.
    query_rows: RefCell<Vec<(String, String, f32)>>,
    /// Raw query text per recent generation, so ExecDone can attribute the
    /// launch to the query that produced it (ranking learning).
    raw_by_gen: RefCell<std::collections::HashMap<u64, String>>,
}

/// A query-specific launch counts this much more than a global one: past
/// selections for the *same typed prefix* are the strongest signal we have.
const QUERY_LEARNING_FACTOR: f32 = 4.0;

impl QueryState {
    fn begin(&self, query_id: u64, raw: &str) {
        self.current.set(query_id);
        self.by_provider.borrow_mut().clear();
        let mut raws = self.raw_by_gen.borrow_mut();
        raws.insert(query_id, raw.to_string());
        if raws.len() > 8 {
            let oldest = raws.keys().min().copied();
            if let Some(oldest) = oldest {
                raws.remove(&oldest);
            }
        }
    }

    fn raw_for(&self, query_id: u64) -> String {
        self.raw_by_gen
            .borrow()
            .get(&query_id)
            .cloned()
            .unwrap_or_default()
    }

    fn set_query_rows(&self, rows: Vec<(String, String, f32)>) {
        *self.query_rows.borrow_mut() = rows;
    }

    /// Accept a provider's results if they belong to the current generation.
    /// Returns false (and logs) for stale deliveries.
    fn accept(
        &self,
        query_id: u64,
        provider_id: &'static str,
        weight: f32,
        items: Vec<ResultItem>,
    ) -> bool {
        if query_id != self.current.get() {
            tracing::debug!(
                query_id,
                current = self.current.get(),
                provider_id,
                "stale results rejected"
            );
            return false;
        }
        self.by_provider
            .borrow_mut()
            .insert(provider_id, (weight, items));
        true
    }

    fn set_frecency(&self, snapshot: std::collections::HashMap<String, f32>) {
        *self.frecency.borrow_mut() = snapshot;
    }

    /// Aggregate everything received for the current generation. The mass
    /// fed to the frecency boost is the global launch mass plus a heavier
    /// query-specific term: launches recorded under a query that is a
    /// prefix of the current one (or vice versa) count 4x.
    fn merged(&self) -> Vec<ResultItem> {
        let groups: Vec<ProviderGroup> = self
            .by_provider
            .borrow()
            .iter()
            .map(|(provider_id, (weight, items))| ProviderGroup {
                provider_id,
                weight: *weight,
                items: items.clone(),
            })
            .collect();
        let frecency = self.frecency.borrow();
        let query_rows = self.query_rows.borrow();
        let term = self.raw_for(self.current.get()).trim().to_lowercase();
        aggregate(&groups, &|id| {
            let global = frecency.get(id).copied().unwrap_or(0.0);
            if term.is_empty() {
                return global;
            }
            let learned: f32 = query_rows
                .iter()
                .filter(|(query, item, _)| {
                    item == id && (query.starts_with(&term) || term.starts_with(query.as_str()))
                })
                .map(|(_, _, weight)| weight)
                .sum();
            global + QUERY_LEARNING_FACTOR * learned
        })
    }
}

/// Interaction modes of the result list. `Results` shows aggregated query
/// results; Tab/Right drills into one item's action list; destructive
/// actions insert an explicit confirm step that names the target (spec:
/// searching must never kill anything without a deliberate second step).
enum Mode {
    Results,
    Actions { parent: ResultItem },
    Confirm { parent: ResultItem, action: Action },
}

/// Keystrokes → broker; Enter/Tab/Escape → mode machine → broker.execute.
fn wire_controller(
    palette: &PaletteWindow,
    broker: &Rc<QueryBroker>,
    state: &Rc<QueryState>,
    mode: &Rc<RefCell<Mode>>,
) {
    {
        let broker = broker.clone();
        let state = state.clone();
        let mode = mode.clone();
        palette.entry.connect_search_changed(move |entry| {
            *mode.borrow_mut() = Mode::Results;
            let text = entry.text();
            let query_id = broker.submit(&text);
            state.begin(query_id, &text);
        });
    }
    {
        let broker = broker.clone();
        let state = state.clone();
        let mode = mode.clone();
        let palette2 = palette.clone();
        palette.set_on_execute(
            move |view_item: ResultItem, modifier: Option<EnterModifier>| {
                let current = std::mem::replace(&mut *mode.borrow_mut(), Mode::Results);
                match current {
                    Mode::Results => {
                        // Modified Enter selects the action bound to that
                        // modifier; unbound modifiers fall back to the default.
                        let bound = modifier.and_then(|m| {
                            view_item
                                .actions
                                .iter()
                                .find(|a| a.enter_modifier == Some(m))
                                .cloned()
                        });
                        let Some(action) = bound.or_else(|| view_item.actions.first().cloned())
                        else {
                            tracing::warn!(id = %view_item.id, "item has no actions");
                            return;
                        };
                        arm_or_execute(&palette2, &broker, &state, &mode, view_item, action);
                    }
                    Mode::Actions { parent } => {
                        let Some(action) = parent
                            .actions
                            .iter()
                            .find(|a| a.id == view_item.id)
                            .cloned()
                        else {
                            return;
                        };
                        arm_or_execute(&palette2, &broker, &state, &mode, parent, action);
                    }
                    Mode::Confirm { parent, action } => {
                        // Second Enter: the user saw the named target and agreed.
                        broker.execute(ExecuteRequest {
                            item_id: parent.id.clone(),
                            action_id: action.id.clone(),
                            provider_id: parent.provider_id.clone(),
                            query_id: state.current.get(),
                        });
                    }
                }
            },
        );
    }
    {
        let mode = mode.clone();
        let palette2 = palette.clone();
        palette.set_on_expand(move |view_item: ResultItem| {
            if !matches!(&*mode.borrow(), Mode::Results) {
                return;
            }
            if view_item.actions.len() <= 1 {
                return;
            }
            palette2.results.set_items(&action_rows(&view_item));
            *mode.borrow_mut() = Mode::Actions { parent: view_item };
        });
    }
    {
        let mode = mode.clone();
        let state = state.clone();
        let palette2 = palette.clone();
        palette.set_on_back(move || {
            let was_submode = !matches!(&*mode.borrow(), Mode::Results);
            if was_submode {
                *mode.borrow_mut() = Mode::Results;
                palette2.results.set_items(&state.merged());
            }
            was_submode
        });
    }
}

/// Destructive actions get an explicit confirm row naming the target;
/// everything else executes immediately.
fn arm_or_execute(
    palette: &PaletteWindow,
    broker: &Rc<QueryBroker>,
    state: &Rc<QueryState>,
    mode: &Rc<RefCell<Mode>>,
    parent: ResultItem,
    action: Action,
) {
    if action.destructive {
        palette.results.set_items(&[ResultItem {
            id: "confirm".into(),
            title: format!("{} — {}?", action.label, parent.title),
            subtitle: Some("Enter to confirm · Esc to cancel".into()),
            score: 1.0,
            provider_id: parent.provider_id.clone(),
            icon: Some(IconHint::Named("dialog-warning".into())),
            actions: vec![action.clone()],
        }]);
        *mode.borrow_mut() = Mode::Confirm { parent, action };
    } else {
        broker.execute(ExecuteRequest {
            item_id: parent.id.clone(),
            action_id: action.id.clone(),
            provider_id: parent.provider_id.clone(),
            query_id: state.current.get(),
        });
    }
}

/// Render one item's actions as list rows (drill-in view).
fn action_rows(parent: &ResultItem) -> Vec<ResultItem> {
    parent
        .actions
        .iter()
        .map(|action| ResultItem {
            id: action.id.clone(),
            title: match action.enter_modifier {
                Some(EnterModifier::Ctrl) => format!("{} — Ctrl+Enter", action.label),
                Some(EnterModifier::Alt) => format!("{} — Alt+Enter", action.label),
                None => action.label.clone(),
            },
            subtitle: Some(parent.title.clone()),
            score: 1.0,
            provider_id: parent.provider_id.clone(),
            icon: if action.destructive {
                Some(IconHint::Named("dialog-warning".into()))
            } else {
                parent.icon.clone()
            },
            actions: vec![action.clone()],
        })
        .collect()
}

/// GActions exposed on the session bus through GApplication; these are the
/// IPC surface behind `palette toggle|show|hide`.
fn register_actions(
    app: &gtk::Application,
    palette: &PaletteWindow,
    tx: &async_channel::Sender<UiMsg>,
) {
    let toggle = gio::SimpleAction::new("toggle", None);
    let toggle_tx = tx.clone();
    toggle.connect_activate(move |_, _| {
        // Route through the pump so debounce applies uniformly.
        let _ = toggle_tx.send_blocking(UiMsg::Toggle {
            source: ToggleSource::Ipc,
        });
    });
    app.add_action(&toggle);

    let show = gio::SimpleAction::new("show", None);
    let show_palette = palette.clone();
    show.connect_activate(move |_, _| show_palette.show());
    app.add_action(&show);

    let hide = gio::SimpleAction::new("hide", None);
    let hide_palette = palette.clone();
    hide.connect_activate(move |_, _| hide_palette.hide());
    app.add_action(&hide);
}

/// Portal hotkey loop on the tokio runtime, with retry: a portal restart
/// ends the signal stream, after which we re-create the session and re-bind
/// (silent after the first consent).
fn spawn_hotkey_task(ui_tx: async_channel::Sender<UiMsg>, trigger: String) {
    bridge::runtime().spawn(async move {
        let (event_tx, event_rx) = async_channel::unbounded::<HotkeyEvent>();

        let forward_tx = ui_tx.clone();
        tokio::spawn(async move {
            while let Ok(event) = event_rx.recv().await {
                let msg = match event {
                    HotkeyEvent::Activated => UiMsg::Toggle {
                        source: ToggleSource::Portal,
                    },
                    HotkeyEvent::TriggerChanged(trigger) => UiMsg::TriggerChanged(trigger),
                };
                if forward_tx.send(msg).await.is_err() {
                    break;
                }
            }
        });

        loop {
            match hotkey::portal::run(APP_ID, &trigger, event_tx.clone()).await {
                Ok(()) => break,
                Err(hotkey::HotkeyError::ReceiverGone) => break,
                Err(err) => {
                    tracing::warn!(%err, "hotkey backend stopped; retrying in 5s");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    });
}

/// The single consumer of [`UiMsg`] on the GTK thread.
fn spawn_ui_pump(
    palette: PaletteWindow,
    state: Rc<QueryState>,
    mode: Rc<RefCell<Mode>>,
    store: Option<Rc<UsageStore>>,
    rx: async_channel::Receiver<UiMsg>,
) {
    glib::spawn_future_local(async move {
        let mut last_toggle = Instant::now() - TOGGLE_DEBOUNCE;
        while let Ok(msg) = rx.recv().await {
            match msg {
                UiMsg::Results {
                    query_id,
                    provider_id,
                    weight,
                    items,
                } => {
                    if state.accept(query_id, provider_id, weight, items)
                        && matches!(&*mode.borrow(), Mode::Results)
                    {
                        // Never clobber an open action menu / confirm row.
                        palette.results.set_items(&state.merged());
                    }
                }
                UiMsg::ProviderFailed { .. } | UiMsg::QueryDone { .. } => {
                    // Already logged broker-side; diagnostics UI lands in M11.
                }
                UiMsg::ExecDone { request, outcome } => {
                    if outcome.is_ok()
                        && let Some(store) = &store
                    {
                        let query = state.raw_for(request.query_id);
                        store.record_launch(&request.item_id, &request.provider_id, &query);
                    }
                    handle_exec_outcome(&palette, request, outcome);
                }
                UiMsg::Toggle { source } => {
                    if last_toggle.elapsed() < TOGGLE_DEBOUNCE {
                        tracing::debug!(?source, "toggle debounced");
                        continue;
                    }
                    last_toggle = Instant::now();
                    tracing::debug!(?source, "toggle");
                    palette.toggle();
                }
                UiMsg::TriggerChanged(trigger) => {
                    let hint = match trigger {
                        Some(t) => format!("{t} toggles this palette"),
                        None => "No global shortcut bound — use `palette toggle`".to_string(),
                    };
                    palette.entry.set_placeholder_text(Some(&format!(
                        "Search apps, windows, processes…   ({hint})"
                    )));
                }
            }
        }
    });
}

fn handle_exec_outcome(
    palette: &PaletteWindow,
    request: ExecuteRequest,
    outcome: Result<ExecOutcome, String>,
) {
    match outcome {
        Ok(ExecOutcome::HideWindow) => palette.hide(),
        Ok(ExecOutcome::KeepOpen) => {}
        Ok(ExecOutcome::CopyToClipboard(text)) => {
            match palette_platform::clipboard::set_text(&text) {
                Ok(()) => palette.hide(),
                Err(err) => {
                    tracing::error!(%err, "clipboard write failed");
                    palette.show_error(&format!("Clipboard write failed: {err}"));
                }
            }
        }
        Ok(ExecOutcome::RefreshQuery) => {
            // Underlying data changed (e.g. process killed): re-run in place.
            let text = palette.entry.text();
            palette.entry.emit_by_name::<()>("search-changed", &[]);
            tracing::debug!(query = %text, "refreshing after action");
        }
        Err(err) => {
            tracing::error!(item = %request.item_id, action = %request.action_id, %err,
                "action failed");
            // Keep the overlay open and name the failure instead of
            // silently swallowing it (spec: user-facing action errors).
            palette.show_error(&format!("Action failed: {err}"));
        }
    }
}

fn load_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(include_str!("../../../data/style.css"));
    if let Some(display) = gtk4::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}
