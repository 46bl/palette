//! The overlay window: layer-shell setup, keyboard handling, show/hide.
//!
//! Invariant (risk #1 in the plan): a window with `KeyboardMode::Exclusive`
//! must never be mapped-but-invisible — every code path that stops showing
//! the palette must go through [`PaletteWindow::hide`].
//!
//! This module owns widgets only. What happens on a query or an execution
//! is injected by the app layer through the two callbacks — core logic
//! never lives in the UI.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4 as gtk;
use gtk4::{gdk, glib, prelude::*};
use gtk4_layer_shell::{KeyboardMode, Layer, LayerShell};

use palette_core::{EnterModifier, IconHint, ResultItem};

use super::results::ResultsList;

const DEFAULT_WIDTH: i32 = 640;
const DEFAULT_HEIGHT: i32 = 420;

/// Milliseconds SearchEntry waits after the last keystroke before emitting
/// `search-changed`. Low: the broker's cancellation handles churn; the UI
/// should feel immediate.
const SEARCH_DELAY_MS: u32 = 50;

type ExecuteHandler = dyn Fn(ResultItem, Option<EnterModifier>);
type ExpandHandler = dyn Fn(ResultItem);
/// Returns true when the back-navigation was consumed (a submode closed);
/// false lets the window fall back to hiding.
type BackHandler = dyn Fn() -> bool;

#[derive(Clone)]
pub struct PaletteWindow {
    pub window: gtk::ApplicationWindow,
    pub entry: gtk::SearchEntry,
    pub results: ResultsList,
    on_execute: Rc<RefCell<Option<Box<ExecuteHandler>>>>,
    on_expand: Rc<RefCell<Option<Box<ExpandHandler>>>>,
    on_back: Rc<RefCell<Option<Box<BackHandler>>>>,
}

impl PaletteWindow {
    pub fn new(app: &gtk::Application, width: i32, height: i32) -> Self {
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .default_width(if width > 0 { width } else { DEFAULT_WIDTH })
            .default_height(if height > 0 { height } else { DEFAULT_HEIGHT })
            .resizable(false)
            .css_classes(["palette-window"])
            .build();

        if gtk4_layer_shell::is_supported() {
            // Must run before the window is first realized.
            window.init_layer_shell();
            window.set_layer(Layer::Overlay);
            window.set_keyboard_mode(KeyboardMode::Exclusive);
            window.set_namespace(Some("palette"));
            // No anchors and no explicit monitor: the compositor centers the
            // surface on the active output (verified KWin behavior).
        } else {
            // Non-Wayland session (X11 dev run): plain centered window.
            // Proper X11 EWMH hints would come with a future X11 backend
            // (not yet implemented).
            tracing::warn!("layer-shell unsupported on this session; using a plain window");
        }

        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["palette-root"])
            .build();

        let entry = gtk::SearchEntry::builder()
            .placeholder_text(
                "Search apps, windows, files…   (= calc · kill · win · ssh · file · recent · ?)",
            )
            .search_delay(SEARCH_DELAY_MS)
            .css_classes(["palette-entry"])
            .build();

        let results = ResultsList::new();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .css_classes(["palette-results"])
            .child(&results.view)
            .build();

        root.append(&entry);
        root.append(&scroller);
        window.set_child(Some(&root));

        let this = Self {
            window,
            entry,
            results,
            on_execute: Rc::new(RefCell::new(None)),
            on_expand: Rc::new(RefCell::new(None)),
            on_back: Rc::new(RefCell::new(None)),
        };
        this.wire_keys();
        this.wire_focus_loss();
        this.wire_watchdog();
        this
    }

    /// Last line of defense for the scariest failure mode: an Exclusive-
    /// keyboard layer surface that is mapped but not the active window
    /// would hold the session's keyboard hostage. Two consecutive
    /// visible-but-inactive ticks force a hide.
    fn wire_watchdog(&self) {
        let window = self.window.clone();
        let strikes = Rc::new(Cell::new(0u8));
        glib::timeout_add_seconds_local(5, move || {
            if window.is_visible() && !window.is_active() {
                strikes.set(strikes.get() + 1);
                if strikes.get() >= 2 {
                    tracing::warn!("watchdog: visible but inactive for 10s — force hiding");
                    window.set_visible(false);
                    strikes.set(0);
                }
            } else {
                strikes.set(0);
            }
            glib::ControlFlow::Continue
        });
    }

    /// Install the handler invoked when the user activates the selected
    /// result (Enter or row activation). The app layer routes it to the
    /// broker; the window knows nothing about providers.
    pub fn set_on_execute(&self, handler: impl Fn(ResultItem, Option<EnterModifier>) + 'static) {
        *self.on_execute.borrow_mut() = Some(Box::new(handler));
    }

    /// Tab/Right on a result: the app layer opens the action menu.
    pub fn set_on_expand(&self, handler: impl Fn(ResultItem) + 'static) {
        *self.on_expand.borrow_mut() = Some(Box::new(handler));
    }

    /// Escape/Left: the app layer closes a submode; false → hide window.
    pub fn set_on_back(&self, handler: impl Fn() -> bool + 'static) {
        *self.on_back.borrow_mut() = Some(Box::new(handler));
    }

    /// Global key handling on the capture phase so Up/Down/Enter/Escape work
    /// no matter which child has focus.
    fn wire_keys(&self) {
        let controller = gtk::EventControllerKey::new();
        controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = self.clone();
        controller.connect_key_pressed(move |_, keyval, _, state| match keyval {
            gdk::Key::Escape => {
                if !this.back() {
                    this.hide();
                }
                glib::Propagation::Stop
            }
            gdk::Key::Down => {
                this.results.move_selection(1);
                glib::Propagation::Stop
            }
            gdk::Key::Up => {
                this.results.move_selection(-1);
                glib::Propagation::Stop
            }
            gdk::Key::Tab | gdk::Key::Right => {
                // Right only expands when the caret sits at the end of the
                // entry text, so cursor movement inside the query still works.
                if keyval == gdk::Key::Right && !this.caret_at_end() {
                    return glib::Propagation::Proceed;
                }
                if let Some(item) = this.results.selected_item()
                    && let Some(handler) = &*this.on_expand.borrow()
                {
                    handler(item);
                }
                glib::Propagation::Stop
            }
            gdk::Key::Left => {
                if this.caret_at_end() && this.back() {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
            gdk::Key::Return | gdk::Key::KP_Enter => {
                let modifier = if state.contains(gdk::ModifierType::CONTROL_MASK) {
                    Some(EnterModifier::Ctrl)
                } else if state.contains(gdk::ModifierType::ALT_MASK) {
                    Some(EnterModifier::Alt)
                } else {
                    None
                };
                this.activate_selected(modifier);
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        });
        self.window.add_controller(controller);
    }

    /// Defense-in-depth for the exclusive-keyboard risk: if the compositor
    /// takes focus away while we are visible, hide rather than linger.
    fn wire_focus_loss(&self) {
        let this = self.clone();
        self.window.connect_is_active_notify(move |w| {
            if !w.is_active() && w.is_visible() {
                this.hide();
            }
        });
    }

    fn activate_selected(&self, modifier: Option<EnterModifier>) {
        if let Some(item) = self.results.selected_item() {
            match &*self.on_execute.borrow() {
                Some(handler) => handler(item, modifier),
                None => tracing::warn!("no execute handler installed"),
            }
        }
    }

    fn back(&self) -> bool {
        match &*self.on_back.borrow() {
            Some(handler) => handler(),
            None => false,
        }
    }

    fn caret_at_end(&self) -> bool {
        let text_len = self.entry.text().chars().count() as i32;
        self.entry.position() >= text_len
    }

    pub fn show(&self) {
        self.entry.set_text("");
        self.window.present();
        self.entry.grab_focus();
        // set_text("") is signal-less when the entry was already empty;
        // force a fresh query so the default view is current every open.
        self.entry.emit_by_name::<()>("search-changed", &[]);
    }

    /// Show a single display-only error row and keep the overlay open, so a
    /// failed action (SSH terminal missing, window backend timeout, clipboard
    /// write error) is visible instead of silently swallowed. The row has no
    /// actions — Enter is inert on it (the controller no-ops when an item has
    /// no actions) — and the next keystroke re-queries and clears it.
    pub fn show_error(&self, message: &str) {
        self.results.set_items(&[ResultItem {
            id: "error".into(),
            title: message.to_string(),
            subtitle: Some("action failed — keep typing to dismiss".into()),
            score: 1.0,
            provider_id: String::new(),
            icon: Some(IconHint::Named("dialog-error".into())),
            actions: Vec::new(),
        }]);
    }

    pub fn hide(&self) {
        self.window.set_visible(false);
    }

    pub fn toggle(&self) {
        if self.window.is_visible() {
            self.hide();
        } else {
            self.show();
        }
    }
}
