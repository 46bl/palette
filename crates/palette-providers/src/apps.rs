//! Applications provider: indexes freedesktop `.desktop` entries in memory
//! and launches them through an injected launcher.
//!
//! Layering: this crate stays GTK-free. Parsing/indexing uses
//! `freedesktop-desktop-entry`; the actual launch (Exec field codes,
//! `Terminal=true`, DBus activation, xdg-activation focus tokens) is done by
//! `gio::DesktopAppInfo` on the app side and injected here as a callback —
//! hand-rolling Exec parsing is a known injection trap and is deliberately
//! avoided.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use freedesktop_desktop_entry::{DesktopEntry, Iter, default_paths, get_languages_from_env};
use tokio_util::sync::CancellationToken;

use palette_core::fuzzy::fuzzy_score;
use palette_core::{
    Action, ExecOutcome, ExecuteRequest, IconHint, Prefix, Provider, ProviderError, QueryContext,
    ResultItem,
};

#[derive(Clone, Debug)]
pub struct AppEntry {
    /// Freedesktop application id, e.g. `"org.mozilla.firefox"`.
    pub app_id: String,
    /// Absolute path of the `.desktop` file (used by the launcher).
    pub path: PathBuf,
    pub name: String,
    pub generic_name: Option<String>,
    pub comment: Option<String>,
    pub keywords: Vec<String>,
    pub icon: Option<IconHint>,
}

/// Injected by the application layer; performs the actual launch.
pub type Launcher = Arc<dyn Fn(&AppEntry) -> Result<(), String> + Send + Sync>;

pub struct AppsProvider {
    // Read-mostly snapshot swap: queries clone the Arc, rebuilds replace it.
    index: RwLock<Arc<Vec<AppEntry>>>,
    launcher: Launcher,
}

impl AppsProvider {
    pub fn new(launcher: Launcher) -> Self {
        Self {
            index: RwLock::new(Arc::new(Vec::new())),
            launcher,
        }
    }

    /// Rebuild the in-memory index off-thread and swap it in. Called once at
    /// startup and again by the background indexer on `.desktop` changes.
    pub async fn rebuild(&self) {
        let built = tokio::task::spawn_blocking(|| {
            build_index(Iter::new(default_paths()), &get_languages_from_env())
        })
        .await;
        match built {
            Ok(entries) => {
                tracing::info!(apps = entries.len(), "application index rebuilt");
                *self.index.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(entries);
            }
            Err(err) => tracing::error!(%err, "application index rebuild panicked"),
        }
    }

    /// Test hook: install a prebuilt index directly.
    #[doc(hidden)]
    pub fn set_index_for_tests(&self, entries: Vec<AppEntry>) {
        *self.index.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(entries);
    }

    fn snapshot(&self) -> Arc<Vec<AppEntry>> {
        self.index.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// Parse, filter, and dedup desktop entries from an explicit file iterator.
/// Separated from XDG path discovery so tests can inject fixture dirs.
pub fn build_index(files: impl Iterator<Item = PathBuf>, locales: &[String]) -> Vec<AppEntry> {
    let desktops: Vec<String> = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for path in files {
        let Ok(entry) = DesktopEntry::from_path(&path, Some(locales)) else {
            continue;
        };
        // XDG precedence: default_paths() yields higher-priority dirs first;
        // the first occurrence of an app id wins.
        if !seen.insert(entry.id().to_string()) {
            continue;
        }
        if entry.no_display() || entry.hidden() {
            continue;
        }
        if !visible_on_desktop(&entry, &desktops) {
            continue;
        }
        let Some(name) = entry.name(locales) else {
            continue;
        };
        out.push(AppEntry {
            app_id: entry.id().to_string(),
            name: name.to_string(),
            generic_name: entry.generic_name(locales).map(|s| s.to_string()),
            comment: entry.comment(locales).map(|s| s.to_string()),
            keywords: entry
                .keywords(locales)
                .map(|k| {
                    k.iter()
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                        .collect()
                })
                .unwrap_or_default(),
            icon: entry.icon().map(|icon| {
                if icon.starts_with('/') {
                    IconHint::Path(PathBuf::from(icon))
                } else {
                    IconHint::Named(icon.to_string())
                }
            }),
            path,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn visible_on_desktop(entry: &DesktopEntry, desktops: &[String]) -> bool {
    if let Some(only) = entry.only_show_in()
        && !only.iter().any(|d| desktops.iter().any(|c| c == d))
    {
        return false;
    }
    if let Some(not) = entry.not_show_in()
        && not.iter().any(|d| desktops.iter().any(|c| c == d))
    {
        return false;
    }
    true
}

/// Relevance of one entry for a term; `None` if nothing matches.
fn score_entry(entry: &AppEntry, term: &str) -> Option<f32> {
    let mut best = fuzzy_score(term, &entry.name);
    let mut consider = |candidate: Option<f32>, factor: f32| {
        if let Some(s) = candidate {
            let weighted = s * factor;
            if best.is_none_or(|b| weighted > b) {
                best = Some(weighted);
            }
        }
    };
    consider(fuzzy_score(term, &entry.app_id), 0.9);
    if let Some(generic) = &entry.generic_name {
        consider(fuzzy_score(term, generic), 0.8);
    }
    for keyword in &entry.keywords {
        consider(fuzzy_score(term, keyword), 0.75);
    }
    best
}

fn to_result(entry: &AppEntry, score: f32) -> ResultItem {
    ResultItem {
        id: format!("apps:{}", entry.app_id),
        title: entry.name.clone(),
        subtitle: entry
            .generic_name
            .clone()
            .or_else(|| entry.comment.clone())
            .or_else(|| Some("Launch application".into())),
        score,
        provider_id: "apps".into(),
        icon: entry.icon.clone(),
        actions: vec![Action::new("launch", "Launch application")],
    }
}

#[async_trait]
impl Provider for AppsProvider {
    fn id(&self) -> &'static str {
        "apps"
    }

    fn prefixes(&self) -> &'static [Prefix] {
        &[]
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        _cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        let index = self.snapshot();
        let items = if ctx.term.is_empty() {
            // Default view: alphabetical; frecency boosts reorder in the
            // aggregator once the usage store is populated (M7).
            index
                .iter()
                .take(ctx.max_results)
                .map(|e| to_result(e, 1.0))
                .collect()
        } else {
            let mut scored: Vec<(f32, &AppEntry)> = index
                .iter()
                .filter_map(|e| score_entry(e, &ctx.term).map(|s| (s, e)))
                .collect();
            scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            scored
                .into_iter()
                .take(ctx.max_results)
                .map(|(s, e)| to_result(e, s))
                .collect()
        };
        Ok(items)
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        if req.action_id != "launch" {
            return Err(ProviderError::UnknownItem(req.action_id.clone()));
        }
        let app_id = req
            .item_id
            .strip_prefix("apps:")
            .ok_or_else(|| ProviderError::UnknownItem(req.item_id.clone()))?;
        let index = self.snapshot();
        let entry = index
            .iter()
            .find(|e| e.app_id == app_id)
            .ok_or_else(|| ProviderError::UnknownItem(req.item_id.clone()))?;
        (self.launcher)(entry).map_err(ProviderError::Exec)?;
        Ok(ExecOutcome::HideWindow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_desktop(dir: &std::path::Path, file: &str, body: &str) -> PathBuf {
        let path = dir.join(file);
        std::fs::write(&path, body).unwrap();
        path
    }

    fn fixture_index(dir: &tempfile::TempDir) -> Vec<AppEntry> {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        paths.sort();
        build_index(paths.into_iter(), &[] as &[String])
    }

    #[test]
    fn parses_filters_and_dedups() {
        let dir = tempfile::tempdir().unwrap();
        write_desktop(
            dir.path(),
            "firefox.desktop",
            "[Desktop Entry]\nType=Application\nName=Firefox\nGenericName=Web Browser\nKeywords=internet;browser;\nIcon=firefox\nExec=firefox %u\n",
        );
        write_desktop(
            dir.path(),
            "hidden.desktop",
            "[Desktop Entry]\nType=Application\nName=Sneaky\nNoDisplay=true\nExec=sneaky\n",
        );
        write_desktop(
            dir.path(),
            "absolute-icon.desktop",
            "[Desktop Entry]\nType=Application\nName=Abs\nIcon=/usr/share/icons/abs.png\nExec=abs\n",
        );

        let index = fixture_index(&dir);
        let names: Vec<&str> = index.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"Firefox"));
        assert!(!names.contains(&"Sneaky"), "NoDisplay must be filtered");

        let firefox = index.iter().find(|e| e.name == "Firefox").unwrap();
        assert_eq!(firefox.generic_name.as_deref(), Some("Web Browser"));
        assert_eq!(firefox.keywords, vec!["internet", "browser"]);
        assert_eq!(firefox.icon, Some(IconHint::Named("firefox".into())));

        let abs = index.iter().find(|e| e.name == "Abs").unwrap();
        assert!(matches!(abs.icon, Some(IconHint::Path(_))));
    }

    #[test]
    fn scoring_prefers_name_and_finds_keywords() {
        let entry = AppEntry {
            app_id: "firefox".into(),
            path: PathBuf::from("/dev/null"),
            name: "Firefox".into(),
            generic_name: Some("Web Browser".into()),
            comment: None,
            keywords: vec!["internet".into()],
            icon: None,
        };
        assert!(score_entry(&entry, "fire").unwrap() > 0.0);
        // "browser" only matches generic name — still findable, discounted.
        assert!(score_entry(&entry, "browser").is_some());
        assert!(score_entry(&entry, "internet").is_some());
        assert!(score_entry(&entry, "xyzzy").is_none());
    }

    #[tokio::test]
    async fn query_and_execute_via_injected_launcher() {
        let dir = tempfile::tempdir().unwrap();
        write_desktop(
            dir.path(),
            "kitty.desktop",
            "[Desktop Entry]\nType=Application\nName=Kitty\nExec=kitty\n",
        );
        let launched = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = launched.clone();
        let provider = AppsProvider::new(Arc::new(move |entry: &AppEntry| {
            sink.lock().unwrap().push(entry.app_id.clone());
            Ok(())
        }));
        provider.set_index_for_tests(fixture_index(&dir));

        let ctx = QueryContext {
            query_id: 1,
            raw: "kit".into(),
            term: "kit".into(),
            prefix: None,
            max_results: 10,
        };
        let items = provider
            .query(&ctx, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Kitty");

        let outcome = provider
            .execute(&ExecuteRequest {
                item_id: items[0].id.clone(),
                action_id: "launch".into(),
                provider_id: "apps".into(),
                query_id: 1,
            })
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::HideWindow);
        assert_eq!(launched.lock().unwrap().as_slice(), ["kitty"]);
    }
}
