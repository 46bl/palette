//! The tokio<->glib bridge.
//!
//! GTK owns the main thread and its GLib main loop. One global tokio
//! multi-thread runtime runs everything async (portal hotkey, providers,
//! DBus). Events cross into the UI through a single `async_channel`, whose
//! receiver is awaitable on the GLib executor via `glib::spawn_future_local`.

use std::sync::OnceLock;

use tokio::runtime::Runtime;

/// The process-wide tokio runtime. Initialized on first use, before any
/// async work is spawned; lives for the daemon's lifetime.
pub fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        // Runtime construction only fails on OS resource exhaustion at
        // process start; there is no meaningful recovery path for a daemon.
        Runtime::new().expect("failed to start tokio runtime")
    })
}
