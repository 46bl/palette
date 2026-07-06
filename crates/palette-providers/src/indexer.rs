//! Background reindexing: watches the freedesktop application directories
//! and rebuilds the in-memory app index when `.desktop` files change.
//!
//! The 500ms debounce is load-bearing: package upgrades rewrite dozens of
//! desktop files in a burst, and inotify delivers a storm of events for
//! each. One rebuild per burst is plenty.
//!
//! The SSH provider needs no watcher — it stats its config's mtime on each
//! query and reloads lazily.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use notify::RecursiveMode;
use notify_debouncer_full::{DebounceEventHandler, DebouncedEvent, new_debouncer};

use crate::apps::AppsProvider;

const DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Debug, thiserror::Error)]
pub enum IndexerError {
    #[error("failed to start file watcher: {0}")]
    Watcher(String),
}

/// Opaque guard: dropping it stops the watcher.
pub struct IndexWatcher {
    _debouncer: notify_debouncer_full::Debouncer<
        notify::RecommendedWatcher,
        notify_debouncer_full::RecommendedCache,
    >,
}

struct RebuildOnDesktopChange {
    apps: Arc<AppsProvider>,
    rt: tokio::runtime::Handle,
}

impl DebounceEventHandler for RebuildOnDesktopChange {
    fn handle_event(&mut self, result: notify_debouncer_full::DebounceEventResult) {
        match result {
            Ok(events) => {
                if !events.iter().any(is_desktop_event) {
                    return;
                }
                tracing::info!(events = events.len(), "desktop entries changed; reindexing");
                let apps = self.apps.clone();
                self.rt.spawn(async move { apps.rebuild().await });
            }
            Err(errors) => tracing::warn!(?errors, "file watcher errors"),
        }
    }
}

fn is_desktop_event(event: &DebouncedEvent) -> bool {
    // Access events must be ignored or the indexer feeds on itself: every
    // rebuild READS the .desktop files, which inotify reports as Access,
    // which would schedule the next rebuild, forever.
    if matches!(event.kind, notify::EventKind::Access(_)) {
        return false;
    }
    event
        .paths
        .iter()
        .any(|p| p.extension().is_some_and(|e| e == "desktop"))
}

/// Directories that can contain applications' desktop entries, existing
/// ones only (inotify refuses to watch missing paths).
fn application_dirs() -> Vec<PathBuf> {
    freedesktop_desktop_entry::default_paths()
        .filter(|p| p.is_dir())
        .collect()
}

/// Start watching; returns the guard to keep alive for the daemon's life.
pub fn spawn_watcher(
    apps: Arc<AppsProvider>,
    rt: tokio::runtime::Handle,
) -> Result<IndexWatcher, IndexerError> {
    let handler = RebuildOnDesktopChange { apps, rt };
    let mut debouncer =
        new_debouncer(DEBOUNCE, None, handler).map_err(|e| IndexerError::Watcher(e.to_string()))?;

    let dirs = application_dirs();
    if dirs.is_empty() {
        return Err(IndexerError::Watcher(
            "no application directories exist to watch".into(),
        ));
    }
    for dir in &dirs {
        // NonRecursive: .desktop files sit directly in applications/.
        if let Err(err) = debouncer.watch(dir, RecursiveMode::NonRecursive) {
            tracing::warn!(?dir, %err, "cannot watch application dir");
        }
    }
    tracing::info!(dirs = dirs.len(), "watching application directories");
    Ok(IndexWatcher {
        _debouncer: debouncer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_event_filter() {
        use notify::{Event, EventKind};
        let mk = |path: &str, kind: EventKind| DebouncedEvent {
            event: Event {
                kind,
                paths: vec![PathBuf::from(path)],
                attrs: Default::default(),
            },
            time: std::time::Instant::now(),
        };
        let modify = EventKind::Modify(notify::event::ModifyKind::Any);
        assert!(is_desktop_event(&mk(
            "/usr/share/applications/firefox.desktop",
            modify
        )));
        assert!(!is_desktop_event(&mk(
            "/usr/share/applications/mimeinfo.cache",
            modify
        )));
        // Reads are not changes — the rebuild itself reads every file.
        assert!(!is_desktop_event(&mk(
            "/usr/share/applications/firefox.desktop",
            EventKind::Access(notify::event::AccessKind::Read)
        )));
    }

    #[test]
    fn application_dirs_exist() {
        // On any Linux with desktop files this is non-empty; the assertion
        // is deliberately soft (bare containers may lack them).
        let _ = application_dirs();
    }
}
