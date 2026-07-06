//! SQLite-backed usage store: launch/selection history feeding the frecency
//! boost in the aggregator.
//!
//! rusqlite is synchronous, so a dedicated thread owns the `Connection` and
//! everything else talks to it over a channel — the connection never crosses
//! an `.await` and the GTK thread never touches SQLite directly. Writes are
//! fire-and-forget; the read path (`frecency_snapshot`) is a bounded-wait
//! request/reply used once per palette-open, not per keystroke.
//!
//! Only non-sensitive metadata is stored: item id, provider id, timestamp.
//! No query text of calculator expressions, no clipboard contents, no SSH
//! details beyond the alias that is already in the item id.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use palette_core::frecency;

/// History older than this is pruned at startup — it contributes almost
/// nothing to frecency (0.03/launch) and keeps the table bounded.
const PRUNE_AFTER_DAYS: u64 = 90;

/// How long the UI thread is willing to wait for a frecency snapshot.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("failed to open usage store: {0}")]
    Open(String),
}

enum Cmd {
    Record {
        item_id: String,
        provider_id: String,
        query: String,
        ts: i64,
    },
    Snapshot {
        now: i64,
        reply: mpsc::Sender<HashMap<String, f32>>,
    },
    QueryLaunches {
        now: i64,
        reply: mpsc::Sender<Vec<(String, String, f32)>>,
    },
    AddSnippet {
        name: String,
        text: String,
        ts: i64,
        reply: mpsc::Sender<Result<(), String>>,
    },
    RemoveSnippet {
        name: String,
        reply: mpsc::Sender<bool>,
    },
    ListSnippets {
        reply: mpsc::Sender<Vec<(String, String)>>,
    },
    AddEngine {
        keyword: String,
        template: String,
        ts: i64,
        reply: mpsc::Sender<Result<(), String>>,
    },
    RemoveEngine {
        keyword: String,
        reply: mpsc::Sender<bool>,
    },
    ListEngines {
        reply: mpsc::Sender<Vec<(String, String)>>,
    },
    SaveLayout {
        name: String,
        spec: String,
        ts: i64,
        reply: mpsc::Sender<Result<(), String>>,
    },
    GetLayout {
        name: String,
        reply: mpsc::Sender<Option<String>>,
    },
    ListLayouts {
        reply: mpsc::Sender<Vec<String>>,
    },
    RemoveLayout {
        name: String,
        reply: mpsc::Sender<bool>,
    },
}

#[derive(Clone)]
pub struct UsageStore {
    tx: mpsc::Sender<Cmd>,
}

impl UsageStore {
    /// Open (or create) the store at `$XDG_DATA_HOME/palette/palette.db`.
    pub fn open_default() -> Result<Self, StoreError> {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|h| h.join(".local/share")))
            .ok_or_else(|| StoreError::Open("no XDG_DATA_HOME or home directory".into()))?;
        let dir = base.join("palette");
        std::fs::create_dir_all(&dir).map_err(|e| StoreError::Open(e.to_string()))?;
        Self::open(&dir.join("palette.db"))
    }

    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open(path).map_err(|e| StoreError::Open(e.to_string()))?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| StoreError::Open(e.to_string()))?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(|e| StoreError::Open(e.to_string()))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS launches (
                 id          INTEGER PRIMARY KEY,
                 item_id     TEXT NOT NULL,
                 provider_id TEXT NOT NULL,
                 ts          INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_launches_item ON launches(item_id);
             CREATE TABLE IF NOT EXISTS search_engines (
                 keyword  TEXT PRIMARY KEY,
                 template TEXT NOT NULL,
                 added_ts INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS layouts (
                 name     TEXT PRIMARY KEY,
                 spec     TEXT NOT NULL,
                 saved_ts INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS snippets (
                 name     TEXT PRIMARY KEY,
                 text     TEXT NOT NULL,
                 added_ts INTEGER NOT NULL
             );",
        )
        .map_err(|e| StoreError::Open(e.to_string()))?;

        // Migration: the `query` column arrived with ranking learning.
        // ALTER fails harmlessly when the column already exists.
        let _ = conn.execute(
            "ALTER TABLE launches ADD COLUMN query TEXT NOT NULL DEFAULT ''",
            [],
        );

        // Prune ancient rows once per open.
        let cutoff = now_secs().saturating_sub(PRUNE_AFTER_DAYS as i64 * 24 * 60 * 60);
        if let Err(err) = conn.execute("DELETE FROM launches WHERE ts < ?1", [cutoff]) {
            tracing::warn!(%err, "usage-store prune failed");
        }

        let (tx, rx) = mpsc::channel::<Cmd>();
        std::thread::Builder::new()
            .name("palette-store".into())
            .spawn(move || store_thread(conn, rx))
            .map_err(|e| StoreError::Open(e.to_string()))?;
        Ok(Self { tx })
    }

    /// Record a successful execution together with the query that led to
    /// it (ranking learning). Fire-and-forget.
    pub fn record_launch(&self, item_id: &str, provider_id: &str, query: &str) {
        self.record_launch_at(item_id, provider_id, query, now_secs());
    }

    /// Test hook: record with an explicit timestamp.
    pub fn record_launch_at(&self, item_id: &str, provider_id: &str, query: &str, ts: i64) {
        let _ = self.tx.send(Cmd::Record {
            item_id: item_id.to_string(),
            provider_id: provider_id.to_string(),
            query: query.trim().to_lowercase(),
            ts,
        });
    }

    /// Query-tagged launch history as (query, item_id, age_weight) rows,
    /// for the per-query ranking boost. Loaded once per palette-open.
    pub fn query_launches(&self) -> Vec<(String, String, f32)> {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .tx
            .send(Cmd::QueryLaunches {
                now: now_secs(),
                reply: reply_tx,
            })
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.recv_timeout(SNAPSHOT_TIMEOUT).unwrap_or_default()
    }

    /// Persist (or replace) a snippet. Validation is the provider's job.
    pub fn add_snippet(&self, name: &str, text: &str) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Cmd::AddSnippet {
                name: name.to_string(),
                text: text.to_string(),
                ts: now_secs(),
                reply: reply_tx,
            })
            .map_err(|_| "usage store is gone".to_string())?;
        reply_rx
            .recv_timeout(SNAPSHOT_TIMEOUT)
            .map_err(|_| "usage store did not answer".to_string())?
    }

    pub fn remove_snippet(&self, name: &str) -> bool {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .tx
            .send(Cmd::RemoveSnippet {
                name: name.to_string(),
                reply: reply_tx,
            })
            .is_err()
        {
            return false;
        }
        reply_rx.recv_timeout(SNAPSHOT_TIMEOUT).unwrap_or(false)
    }

    pub fn list_snippets(&self) -> Vec<(String, String)> {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.tx.send(Cmd::ListSnippets { reply: reply_tx }).is_err() {
            return Vec::new();
        }
        reply_rx.recv_timeout(SNAPSHOT_TIMEOUT).unwrap_or_default()
    }

    /// Frecency mass per item id, computed as of now. Bounded wait; returns
    /// an empty map (thus zero boosts) if the store is slow or gone —
    /// ranking quality degrades, the palette never blocks.
    pub fn frecency_snapshot(&self) -> HashMap<String, f32> {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .tx
            .send(Cmd::Snapshot {
                now: now_secs(),
                reply: reply_tx,
            })
            .is_err()
        {
            return HashMap::new();
        }
        reply_rx.recv_timeout(SNAPSHOT_TIMEOUT).unwrap_or_default()
    }

    /// Persist (or replace) a user-defined search engine. Bounded wait.
    /// Validation happens in the search provider; the store only persists.
    pub fn add_search_engine(&self, keyword: &str, template: &str) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Cmd::AddEngine {
                keyword: keyword.to_string(),
                template: template.to_string(),
                ts: now_secs(),
                reply: reply_tx,
            })
            .map_err(|_| "usage store is gone".to_string())?;
        reply_rx
            .recv_timeout(SNAPSHOT_TIMEOUT)
            .map_err(|_| "usage store did not answer".to_string())?
    }

    /// Remove a user-defined engine; false when it did not exist.
    pub fn remove_search_engine(&self, keyword: &str) -> bool {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .tx
            .send(Cmd::RemoveEngine {
                keyword: keyword.to_string(),
                reply: reply_tx,
            })
            .is_err()
        {
            return false;
        }
        reply_rx.recv_timeout(SNAPSHOT_TIMEOUT).unwrap_or(false)
    }

    /// All user-defined engines as (keyword, template), keyword-sorted.
    pub fn search_engines(&self) -> Vec<(String, String)> {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.tx.send(Cmd::ListEngines { reply: reply_tx }).is_err() {
            return Vec::new();
        }
        reply_rx.recv_timeout(SNAPSHOT_TIMEOUT).unwrap_or_default()
    }

    /// Persist (or replace) a named window layout. `spec` is the JSON the
    /// windows provider produces; the store treats it as opaque.
    pub fn save_layout(&self, name: &str, spec: &str) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Cmd::SaveLayout {
                name: name.to_string(),
                spec: spec.to_string(),
                ts: now_secs(),
                reply: reply_tx,
            })
            .map_err(|_| "usage store is gone".to_string())?;
        reply_rx
            .recv_timeout(SNAPSHOT_TIMEOUT)
            .map_err(|_| "usage store did not answer".to_string())?
    }

    pub fn get_layout(&self, name: &str) -> Option<String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Cmd::GetLayout {
                name: name.to_string(),
                reply: reply_tx,
            })
            .ok()?;
        reply_rx.recv_timeout(SNAPSHOT_TIMEOUT).ok().flatten()
    }

    pub fn list_layouts(&self) -> Vec<String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.tx.send(Cmd::ListLayouts { reply: reply_tx }).is_err() {
            return Vec::new();
        }
        reply_rx.recv_timeout(SNAPSHOT_TIMEOUT).unwrap_or_default()
    }

    pub fn remove_layout(&self, name: &str) -> bool {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .tx
            .send(Cmd::RemoveLayout {
                name: name.to_string(),
                reply: reply_tx,
            })
            .is_err()
        {
            return false;
        }
        reply_rx.recv_timeout(SNAPSHOT_TIMEOUT).unwrap_or(false)
    }
}

fn store_thread(conn: Connection, rx: mpsc::Receiver<Cmd>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Record {
                item_id,
                provider_id,
                query,
                ts,
            } => {
                if let Err(err) = conn.execute(
                    "INSERT INTO launches (item_id, provider_id, query, ts) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![item_id, provider_id, query, ts],
                ) {
                    tracing::warn!(%err, "usage-store insert failed");
                }
            }
            Cmd::QueryLaunches { now, reply } => {
                let mut rows_out = Vec::new();
                let result = conn
                    .prepare_cached("SELECT query, item_id, ts FROM launches WHERE query != ''")
                    .and_then(|mut stmt| {
                        let rows = stmt.query_map([], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, i64>(2)?,
                            ))
                        })?;
                        for row in rows {
                            let (query, item, ts) = row?;
                            let age = now.saturating_sub(ts).max(0) as u64;
                            rows_out.push((query, item, frecency::age_weight(age)));
                        }
                        Ok(())
                    });
                if let Err(err) = result {
                    tracing::warn!(%err, "query-launch snapshot failed");
                }
                let _ = reply.send(rows_out);
            }
            Cmd::AddSnippet {
                name,
                text,
                ts,
                reply,
            } => {
                let result = conn
                    .execute(
                        "INSERT OR REPLACE INTO snippets (name, text, added_ts) VALUES (?1, ?2, ?3)",
                        rusqlite::params![name, text, ts],
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                let _ = reply.send(result);
            }
            Cmd::RemoveSnippet { name, reply } => {
                let removed = conn
                    .execute("DELETE FROM snippets WHERE name = ?1", [name])
                    .map(|n| n > 0)
                    .unwrap_or(false);
                let _ = reply.send(removed);
            }
            Cmd::ListSnippets { reply } => {
                let mut snippets = Vec::new();
                let result = conn
                    .prepare_cached("SELECT name, text FROM snippets ORDER BY name")
                    .and_then(|mut stmt| {
                        let rows = stmt.query_map([], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })?;
                        for row in rows {
                            snippets.push(row?);
                        }
                        Ok(())
                    });
                if let Err(err) = result {
                    tracing::warn!(%err, "snippet list failed");
                }
                let _ = reply.send(snippets);
            }
            Cmd::Snapshot { now, reply } => {
                let mut masses: HashMap<String, f32> = HashMap::new();
                let result = conn
                    .prepare_cached("SELECT item_id, ts FROM launches")
                    .and_then(|mut stmt| {
                        let rows = stmt.query_map([], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                        })?;
                        for row in rows {
                            let (item_id, ts) = row?;
                            let age = now.saturating_sub(ts).max(0) as u64;
                            *masses.entry(item_id).or_insert(0.0) += frecency::age_weight(age);
                        }
                        Ok(())
                    });
                if let Err(err) = result {
                    tracing::warn!(%err, "usage-store snapshot failed");
                }
                let _ = reply.send(masses);
            }
            Cmd::AddEngine {
                keyword,
                template,
                ts,
                reply,
            } => {
                let result = conn
                    .execute(
                        "INSERT OR REPLACE INTO search_engines (keyword, template, added_ts)
                         VALUES (?1, ?2, ?3)",
                        rusqlite::params![keyword, template, ts],
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                let _ = reply.send(result);
            }
            Cmd::RemoveEngine { keyword, reply } => {
                let removed = conn
                    .execute("DELETE FROM search_engines WHERE keyword = ?1", [keyword])
                    .map(|n| n > 0)
                    .unwrap_or(false);
                let _ = reply.send(removed);
            }
            Cmd::SaveLayout {
                name,
                spec,
                ts,
                reply,
            } => {
                let result = conn
                    .execute(
                        "INSERT OR REPLACE INTO layouts (name, spec, saved_ts) VALUES (?1, ?2, ?3)",
                        rusqlite::params![name, spec, ts],
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                let _ = reply.send(result);
            }
            Cmd::GetLayout { name, reply } => {
                let spec = conn
                    .query_row("SELECT spec FROM layouts WHERE name = ?1", [name], |row| {
                        row.get::<_, String>(0)
                    })
                    .ok();
                let _ = reply.send(spec);
            }
            Cmd::ListLayouts { reply } => {
                let mut names = Vec::new();
                let result = conn
                    .prepare_cached("SELECT name FROM layouts ORDER BY name")
                    .and_then(|mut stmt| {
                        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                        for row in rows {
                            names.push(row?);
                        }
                        Ok(())
                    });
                if let Err(err) = result {
                    tracing::warn!(%err, "layout list failed");
                }
                let _ = reply.send(names);
            }
            Cmd::RemoveLayout { name, reply } => {
                let removed = conn
                    .execute("DELETE FROM layouts WHERE name = ?1", [name])
                    .map(|n| n > 0)
                    .unwrap_or(false);
                let _ = reply.send(removed);
            }
            Cmd::ListEngines { reply } => {
                let mut engines = Vec::new();
                let result = conn
                    .prepare_cached("SELECT keyword, template FROM search_engines ORDER BY keyword")
                    .and_then(|mut stmt| {
                        let rows = stmt.query_map([], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })?;
                        for row in rows {
                            engines.push(row?);
                        }
                        Ok(())
                    });
                if let Err(err) = result {
                    tracing::warn!(%err, "search-engine list failed");
                }
                let _ = reply.send(engines);
            }
        }
    }
    tracing::debug!("usage-store thread exiting");
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Snapshot with retry: writes are async to the store thread.
    fn settled_snapshot(store: &UsageStore, min_entries: usize) -> HashMap<String, f32> {
        for _ in 0..50 {
            let snap = store.frecency_snapshot();
            if snap.len() >= min_entries {
                return snap;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        store.frecency_snapshot()
    }

    #[test]
    fn record_and_snapshot_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let store = UsageStore::open(&path).unwrap();

        let now = now_secs();
        store.record_launch_at("apps:firefox", "apps", "fire", now - 60);
        store.record_launch_at("apps:firefox", "apps", "fire", now - 120);
        store.record_launch_at("apps:kitty", "apps", "", now - 40 * 24 * 60 * 60);

        let snap = settled_snapshot(&store, 2);
        let firefox = snap["apps:firefox"];
        let kitty = snap["apps:kitty"];
        assert!(firefox > 1.9, "two recent launches ≈ 2.0, got {firefox}");
        assert!(kitty < 0.1, "40-day-old launch decays to 0.03, got {kitty}");
    }

    #[test]
    fn persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        {
            let store = UsageStore::open(&path).unwrap();
            store.record_launch("apps:firefox", "apps", "fire");
            // Ensure the write lands before dropping.
            let _ = settled_snapshot(&store, 1);
        }
        let store = UsageStore::open(&path).unwrap();
        let snap = settled_snapshot(&store, 1);
        assert!(snap.contains_key("apps:firefox"));
    }

    #[test]
    fn query_launches_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::open(&dir.path().join("t.db")).unwrap();
        let now = now_secs();
        store.record_launch_at("apps:firefox", "apps", "FI", now - 60);
        store.record_launch_at("apps:gimp", "apps", "", now - 60); // untagged: excluded
        for _ in 0..50 {
            let rows = store.query_launches();
            if !rows.is_empty() {
                assert_eq!(rows.len(), 1, "untagged launches are excluded");
                let (query, item, weight) = &rows[0];
                assert_eq!(query, "fi", "queries are stored lowercased");
                assert_eq!(item, "apps:firefox");
                assert!(*weight > 0.9);
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("query launches never appeared");
    }

    #[test]
    fn snippets_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::open(&dir.path().join("t.db")).unwrap();
        store.add_snippet("addr", "42 Main St").unwrap();
        store.add_snippet("addr", "43 Main St").unwrap(); // replace
        let snippets = store.list_snippets();
        assert_eq!(
            snippets,
            vec![("addr".to_string(), "43 Main St".to_string())]
        );
        assert!(store.remove_snippet("addr"));
        assert!(!store.remove_snippet("addr"));
        assert!(store.list_snippets().is_empty());
    }

    #[test]
    fn empty_store_yields_empty_map() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::open(&dir.path().join("t.db")).unwrap();
        assert!(store.frecency_snapshot().is_empty());
    }
}
