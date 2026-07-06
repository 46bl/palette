//! Files & directories provider.
//!
//! ```text
//! report.pdf            → unprefixed, but only when the term LOOKS like a
//!                         file (known extension or a ~/ / path) — ordinary
//!                         app searches never touch the disk
//! file report           → fuzzy file search under the indexed roots
//! folder downloads      → same, directories only
//! ~/projects/affinity   → live path completion (shell-style)
//! recent pdf            → recently-used files, category/extension filtered
//! recent screenshots    → category: name or Screenshots/ directory
//! ```
//!
//! Actions: Enter opens (default app via gio on the app side), Ctrl+Enter
//! reveals in the file manager (`org.freedesktop.FileManager1`), Alt+Enter
//! copies the path, Tab lists everything.
//!
//! Corpus design — deliberately NOT a system indexer: a bounded walk
//! (depth ≤ 4, ≤ 30k entries, hidden/vendored dirs skipped) of $HOME plus
//! any XDG user dirs living outside it, cached for 60 s and warmed at
//! startup; GTK's `recently-used.xbel` for `recent`; a live `read_dir` for
//! path completion. Full-text/file-content search is out of scope.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use palette_core::fuzzy::fuzzy_score;
use palette_core::{
    Action, EnterModifier, ExecOutcome, ExecuteRequest, IconHint, Prefix, Provider, ProviderError,
    QueryContext, ResultItem,
};
use palette_platform::filemanager;

/// Injected by the application layer; opens a `file://` URI with the
/// default handler (same shape as the search provider's opener).
pub type FileOpener = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

const INDEX_TTL: Duration = Duration::from_secs(60);
const MAX_DEPTH: usize = 4;
const MAX_ENTRIES: usize = 30_000;
const MAX_WALK_TIME: Duration = Duration::from_secs(2);
const MAX_COMPLETIONS: usize = 500;

/// Directory names never descended into (hidden dirs are skipped anyway).
const SKIP_DIRS: &[&str] = &["node_modules", "target", "__pycache__", "venv", ".venv"];

/// Extensions that make an unprefixed term count as a file query.
const KNOWN_EXTS: &[&str] = &[
    "pdf", "txt", "md", "doc", "docx", "odt", "rtf", "xls", "xlsx", "ods", "csv", "ppt", "pptx",
    "odp", "png", "jpg", "jpeg", "webp", "gif", "svg", "bmp", "avif", "mp4", "mkv", "webm", "mov",
    "avi", "mp3", "flac", "ogg", "opus", "wav", "m4a", "zip", "tar", "gz", "xz", "zst", "7z",
    "rar", "rs", "py", "js", "ts", "c", "h", "cpp", "go", "java", "sh", "nix", "toml", "yaml",
    "yml", "json", "xml", "html", "css", "conf", "ini", "log", "iso", "deb", "rpm", "appimage",
];

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub mtime: i64,
}

pub struct FilesProvider {
    opener: FileOpener,
    home: PathBuf,
    roots: Vec<PathBuf>,
    recents_path: PathBuf,
    max_depth: usize,
    index: tokio::sync::Mutex<Option<(Instant, Arc<Vec<FileEntry>>)>>,
}

impl FilesProvider {
    /// `extra_roots` come from the config file (with `~` already meaningful
    /// here — expanded against the current home); `max_depth` overrides the
    /// default walk depth.
    pub fn new(opener: FileOpener, extra_roots: &[String], max_depth: Option<usize>) -> Self {
        let home = std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let mut roots = vec![home.clone()];
        // XDG user dirs relocated outside $HOME still get indexed.
        for dir in parse_user_dirs(&home) {
            if !dir.starts_with(&home) && dir.is_dir() {
                roots.push(dir);
            }
        }
        for raw in extra_roots {
            let path = if let Some(rest) = raw.strip_prefix("~/") {
                home.join(rest)
            } else {
                PathBuf::from(raw)
            };
            if path.is_dir() && !roots.contains(&path) {
                roots.push(path);
            } else if !path.is_dir() {
                tracing::warn!(root = %raw, "configured files root does not exist; skipped");
            }
        }
        let recents_path = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"))
            .join("recently-used.xbel");
        let mut this = Self::with_config(opener, home, roots, recents_path);
        if let Some(depth) = max_depth {
            this.max_depth = depth.clamp(1, 8);
        }
        this
    }

    /// Test hook: explicit roots, home, and recents file.
    pub fn with_config(
        opener: FileOpener,
        home: PathBuf,
        roots: Vec<PathBuf>,
        recents_path: PathBuf,
    ) -> Self {
        Self {
            opener,
            home,
            roots,
            recents_path,
            max_depth: MAX_DEPTH,
            index: tokio::sync::Mutex::new(None),
        }
    }

    /// Build the index off-thread ahead of the first query (called at
    /// daemon startup so a cold cache rarely meets the broker timeout).
    pub async fn warm(&self) {
        let _ = self.snapshot().await;
    }

    async fn snapshot(&self) -> Arc<Vec<FileEntry>> {
        let mut guard = self.index.lock().await;
        if let Some((taken, entries)) = guard.as_ref()
            && taken.elapsed() < INDEX_TTL
        {
            return entries.clone();
        }
        let roots = self.roots.clone();
        let depth = self.max_depth;
        let built = tokio::task::spawn_blocking(move || walk(&roots, depth))
            .await
            .unwrap_or_default();
        tracing::debug!(entries = built.len(), "file index rebuilt");
        let entries = Arc::new(built);
        *guard = Some((Instant::now(), entries.clone()));
        entries
    }

    fn to_result(&self, entry: &FileEntry, score: f32) -> ResultItem {
        result_row(entry, score, &self.home)
    }
}

/// Parse `~/.config/user-dirs.dirs` (KEY="$HOME/…" lines).
fn parse_user_dirs(home: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(home.join(".config/user-dirs.dirs")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.starts_with('#') {
                return None;
            }
            let (_, value) = line.split_once('=')?;
            let value = value.trim_matches('"');
            let path = value.strip_prefix("$HOME/").map(|rest| home.join(rest));
            path.or_else(|| value.starts_with('/').then(|| PathBuf::from(value)))
        })
        .collect()
}

/// Bounded breadth-first walk of the roots.
fn walk(roots: &[PathBuf], max_depth: usize) -> Vec<FileEntry> {
    let started = Instant::now();
    let mut out = Vec::new();
    let mut queue: std::collections::VecDeque<(PathBuf, usize)> =
        roots.iter().map(|r| (r.clone(), 0)).collect();

    while let Some((dir, depth)) = queue.pop_front() {
        if out.len() >= MAX_ENTRIES || started.elapsed() > MAX_WALK_TIME {
            tracing::debug!(entries = out.len(), "file walk hit its bound");
            break;
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let mtime = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let is_dir = file_type.is_dir();
            // Symlinked dirs are listed but never descended (loop safety).
            if is_dir && depth < max_depth && !SKIP_DIRS.contains(&name.as_str()) {
                queue.push_back((path.clone(), depth + 1));
            }
            out.push(FileEntry {
                path,
                name,
                is_dir,
                mtime,
            });
            if out.len() >= MAX_ENTRIES {
                break;
            }
        }
    }
    out
}

/// Percent-decode the path part of a `file://` URI.
fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(rest.len());
    let mut chars = rest.bytes();
    while let Some(b) = chars.next() {
        if b == b'%' {
            let hi = chars.next()?;
            let lo = chars.next()?;
            let hex = [hi, lo];
            let hex = std::str::from_utf8(&hex).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
        } else {
            bytes.push(b);
        }
    }
    Some(PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Minimal `recently-used.xbel` extraction: `<bookmark href="…"
/// modified="…">` attributes, newest first. Attribute order in the GTK
/// writer is stable, but we parse both attributes independently anyway.
fn parse_recents(xbel: &str) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    for chunk in xbel.split("<bookmark ").skip(1) {
        let tag_end = chunk.find('>').unwrap_or(chunk.len());
        let tag = &chunk[..tag_end];
        let attr = |name: &str| -> Option<&str> {
            let start = tag.find(&format!("{name}=\""))? + name.len() + 2;
            let end = tag[start..].find('"')? + start;
            Some(&tag[start..end])
        };
        let Some(href) = attr("href") else { continue };
        let Some(path) = decode_file_uri(href) else {
            continue;
        };
        let modified = attr("modified").unwrap_or("").to_string();
        out.push((path, modified));
    }
    // ISO-8601 UTC timestamps sort lexicographically.
    out.sort_by(|a, b| b.1.cmp(&a.1));
    out
}

/// What a `recent <term>` filters by.
#[derive(Debug, PartialEq)]
enum RecentFilter {
    All,
    Ext(Vec<&'static str>),
    Screenshots,
    Fuzzy(String),
}

fn recent_filter(term: &str) -> RecentFilter {
    let t = term.trim().to_lowercase();
    match t.as_str() {
        "" => RecentFilter::All,
        "pdf" | "pdfs" => RecentFilter::Ext(vec!["pdf"]),
        "screenshot" | "screenshots" => RecentFilter::Screenshots,
        "image" | "images" | "picture" | "pictures" | "pic" | "pics" => RecentFilter::Ext(vec![
            "png", "jpg", "jpeg", "webp", "gif", "svg", "bmp", "avif",
        ]),
        "video" | "videos" => RecentFilter::Ext(vec!["mp4", "mkv", "webm", "mov", "avi"]),
        "audio" | "music" => RecentFilter::Ext(vec!["mp3", "flac", "ogg", "opus", "wav", "m4a"]),
        "doc" | "docs" | "document" | "documents" => {
            RecentFilter::Ext(vec!["pdf", "doc", "docx", "odt", "md", "txt", "rtf"])
        }
        "archive" | "archives" => {
            RecentFilter::Ext(vec!["zip", "tar", "gz", "xz", "zst", "7z", "rar"])
        }
        _ if KNOWN_EXTS.contains(&t.as_str()) => RecentFilter::Ext(vec![
            KNOWN_EXTS[KNOWN_EXTS.iter().position(|e| *e == t).unwrap()],
        ]),
        _ => RecentFilter::Fuzzy(term.trim().to_string()),
    }
}

fn matches_recent(path: &Path, name: &str, filter: &RecentFilter) -> Option<f32> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match filter {
        RecentFilter::All => Some(1.0),
        RecentFilter::Ext(exts) => exts.contains(&ext.as_str()).then_some(1.0),
        RecentFilter::Screenshots => {
            let by_name = name.to_lowercase().contains("screenshot");
            let by_dir = path
                .parent()
                .is_some_and(|p| p.to_string_lossy().to_lowercase().contains("screenshot"));
            (by_name || by_dir).then_some(1.0)
        }
        RecentFilter::Fuzzy(needle) => fuzzy_score(needle, name),
    }
}

/// Does an unprefixed term deserve file results? Paths always; otherwise
/// only terms ending in a known extension ("report.pdf" yes, "1.5" no).
fn looks_like_file_query(term: &str) -> bool {
    if term.starts_with('~') || term.starts_with('/') {
        return true;
    }
    let Some((_, ext)) = term.rsplit_once('.') else {
        return false;
    };
    let ext = ext.to_lowercase();
    !ext.is_empty() && ext.len() <= 8 && KNOWN_EXTS.contains(&ext.as_str())
}

/// Expand `~` and split a path-ish term into (directory to list, needle).
fn split_path_term(term: &str, home: &Path) -> Option<(PathBuf, String)> {
    let expanded = if term == "~" {
        home.to_path_buf()
    } else if let Some(rest) = term.strip_prefix("~/") {
        home.join(rest)
    } else if term.starts_with('/') {
        PathBuf::from(term)
    } else {
        return None;
    };
    if term.ends_with('/') || expanded == *home && term == "~" {
        return Some((expanded, String::new()));
    }
    let needle = expanded
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let parent = expanded.parent()?.to_path_buf();
    Some((parent, needle))
}

/// Shell-style completion: list `dir`, fuzzy-filtered by `needle`.
/// Hidden entries only appear when the needle asks for them.
fn complete_path(dir: &Path, needle: &str) -> Vec<(FileEntry, f32)> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let show_hidden = needle.starts_with('.');
    let mut out = Vec::new();
    for entry in read.flatten().take(MAX_COMPLETIONS) {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') && !show_hidden {
            continue;
        }
        let score = if needle.is_empty() {
            Some(1.0)
        } else {
            fuzzy_score(needle, &name)
        };
        let Some(score) = score else { continue };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        out.push((
            FileEntry {
                path: entry.path(),
                name,
                is_dir: file_type.is_dir(),
                mtime,
            },
            score,
        ));
    }
    out.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.name.cmp(&b.0.name))
    });
    out
}

fn icon_for(entry: &FileEntry) -> IconHint {
    if entry.is_dir {
        return IconHint::Named("folder".into());
    }
    let ext = entry
        .path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let name = match ext.as_str() {
        "pdf" => "application-pdf",
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg" | "bmp" | "avif" => "image-x-generic",
        "mp4" | "mkv" | "webm" | "mov" | "avi" => "video-x-generic",
        "mp3" | "flac" | "ogg" | "opus" | "wav" | "m4a" => "audio-x-generic",
        "zip" | "tar" | "gz" | "xz" | "zst" | "7z" | "rar" => "package-x-generic",
        _ => "text-x-generic",
    };
    IconHint::Named(name.into())
}

fn display_path(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rel) => format!("~/{}", rel.display()),
        Err(_) => path.display().to_string(),
    }
}

fn file_actions(is_dir: bool) -> Vec<Action> {
    let mut actions = vec![
        Action::new(
            "open",
            if is_dir {
                "Open in file manager"
            } else {
                "Open"
            },
        ),
        Action::new("reveal", "Reveal in file manager").on_modifier(EnterModifier::Ctrl),
        Action::new("copy-path", "Copy path").on_modifier(EnterModifier::Alt),
        Action::new("copy-name", "Copy file name"),
    ];
    if !is_dir {
        actions.push(Action::new("open-dir", "Open containing folder"));
    }
    actions
}

fn result_row(entry: &FileEntry, score: f32, home: &Path) -> ResultItem {
    ResultItem {
        id: format!("files:{}", entry.path.display()),
        title: entry.name.clone(),
        subtitle: entry
            .path
            .parent()
            .map(|p| display_path(p, home))
            .or_else(|| Some("/".into())),
        score,
        provider_id: "files".into(),
        icon: Some(icon_for(entry)),
        actions: file_actions(entry.is_dir),
    }
}

/// Tiny recency epsilon: orders equal fuzzy scores by freshness without
/// ever outweighing a real match-quality difference.
fn recency_epsilon(mtime: i64) -> f32 {
    (mtime.max(0) as f32) / 1e13
}

#[async_trait]
impl Provider for FilesProvider {
    fn id(&self) -> &'static str {
        "files"
    }

    fn prefixes(&self) -> &'static [Prefix] {
        &[Prefix::File, Prefix::Folder, Prefix::Recent]
    }

    fn runs_unprefixed(&self) -> bool {
        true
    }

    fn weight(&self, prefix: Option<Prefix>) -> f32 {
        match prefix {
            Some(_) => 1.0,
            // Slightly above apps: the unprefixed heuristic only fires on
            // clearly file-shaped terms, which should win the top slot.
            None => 1.05,
        }
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        _cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        let term = ctx.term.trim();

        // Path completion applies under any prefix and unprefixed.
        if term.starts_with('~') || term.starts_with('/') {
            let Some((dir, needle)) = split_path_term(term, &self.home) else {
                return Ok(Vec::new());
            };
            let dirs_only = ctx.prefix == Some(Prefix::Folder);
            let items = complete_path(&dir, &needle)
                .into_iter()
                .filter(|(e, _)| !dirs_only || e.is_dir)
                .take(ctx.max_results)
                .map(|(e, score)| self.to_result(&e, score + recency_epsilon(e.mtime)))
                .collect();
            return Ok(items);
        }

        match ctx.prefix {
            Some(Prefix::Recent) => {
                let filter = recent_filter(term);
                let xbel = tokio::fs::read_to_string(&self.recents_path)
                    .await
                    .unwrap_or_default();
                let items = parse_recents(&xbel)
                    .into_iter()
                    .filter_map(|(path, _)| {
                        if !path.exists() {
                            return None;
                        }
                        let name = path.file_name()?.to_string_lossy().to_string();
                        let score = matches_recent(&path, &name, &filter)?;
                        let is_dir = path.is_dir();
                        let mtime = 0;
                        Some((
                            FileEntry {
                                path,
                                name,
                                is_dir,
                                mtime,
                            },
                            score,
                        ))
                    })
                    .take(ctx.max_results)
                    .enumerate()
                    // Preserve recency order among equal filter scores.
                    .map(|(i, (e, score))| self.to_result(&e, score * 1000.0 - i as f32))
                    .collect();
                Ok(items)
            }
            Some(Prefix::File) | Some(Prefix::Folder) | None => {
                if ctx.prefix.is_none() && !looks_like_file_query(term) {
                    return Ok(Vec::new());
                }
                let dirs_only = ctx.prefix == Some(Prefix::Folder);
                let index = self.snapshot().await;
                let mut scored: Vec<(f32, &FileEntry)> = index
                    .iter()
                    .filter(|e| !dirs_only || e.is_dir)
                    .filter_map(|e| {
                        let score = if term.is_empty() {
                            // Bare `file`/`folder`: freshest entries first.
                            Some(e.mtime as f32 / 1e9)
                        } else {
                            fuzzy_score(term, &e.name)
                        };
                        score.map(|s| (s + recency_epsilon(e.mtime), e))
                    })
                    .collect();
                scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                Ok(scored
                    .into_iter()
                    .take(ctx.max_results)
                    .map(|(s, e)| self.to_result(e, s))
                    .collect())
            }
            _ => Ok(Vec::new()),
        }
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        let path_str = req
            .item_id
            .strip_prefix("files:")
            .ok_or_else(|| ProviderError::UnknownItem(req.item_id.clone()))?;
        let path = PathBuf::from(path_str);
        if !path.is_absolute() {
            return Err(ProviderError::UnknownItem(req.item_id.clone()));
        }

        match req.action_id.as_str() {
            "copy-path" => return Ok(ExecOutcome::CopyToClipboard(path_str.to_string())),
            "copy-name" => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| path_str.to_string());
                return Ok(ExecOutcome::CopyToClipboard(name));
            }
            _ => {}
        }

        if !path.exists() {
            tracing::info!(?path, "file vanished; refreshing");
            return Ok(ExecOutcome::RefreshQuery);
        }

        match req.action_id.as_str() {
            "open" => {
                (self.opener)(&filemanager::path_to_file_uri(&path))
                    .map_err(ProviderError::Exec)?;
                Ok(ExecOutcome::HideWindow)
            }
            "open-dir" => {
                let parent = path.parent().unwrap_or(Path::new("/"));
                (self.opener)(&filemanager::path_to_file_uri(parent))
                    .map_err(ProviderError::Exec)?;
                Ok(ExecOutcome::HideWindow)
            }
            "reveal" => {
                match filemanager::reveal(&path).await {
                    Ok(()) => {}
                    Err(err) => {
                        // No FileManager1 implementation: open the parent.
                        tracing::warn!(%err, "reveal failed; opening parent instead");
                        let parent = path.parent().unwrap_or(Path::new("/"));
                        (self.opener)(&filemanager::path_to_file_uri(parent))
                            .map_err(ProviderError::Exec)?;
                    }
                }
                Ok(ExecOutcome::HideWindow)
            }
            other => Err(ProviderError::UnknownItem(other.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        std::fs::write(path, b"x").unwrap();
    }

    /// A provider rooted in a fixture tree:
    /// root/
    ///   report.pdf, notes.md, Downloads/, Downloads/setup.iso,
    ///   projects/affinity/design.svg, node_modules/dep.js, .hidden/secret
    fn fixture(opener: Option<FileOpener>) -> (tempfile::TempDir, FilesProvider) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        touch(&root.join("report.pdf"));
        touch(&root.join("notes.md"));
        std::fs::create_dir_all(root.join("Downloads")).unwrap();
        touch(&root.join("Downloads/setup.iso"));
        std::fs::create_dir_all(root.join("projects/affinity")).unwrap();
        touch(&root.join("projects/affinity/design.svg"));
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        touch(&root.join("node_modules/dep.js"));
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        touch(&root.join(".hidden/secret"));

        let opener = opener.unwrap_or_else(|| Arc::new(|_: &str| Ok(())));
        let provider = FilesProvider::with_config(
            opener,
            root.to_path_buf(),
            vec![root.to_path_buf()],
            root.join("recently-used.xbel"),
        );
        (dir, provider)
    }

    fn ctx(term: &str, prefix: Option<Prefix>) -> QueryContext {
        QueryContext {
            query_id: 1,
            raw: term.into(),
            term: term.into(),
            prefix,
            max_results: 32,
        }
    }

    #[test]
    fn walk_respects_hidden_and_skip_dirs() {
        let (dir, _) = fixture(None);
        let entries = walk(&[dir.path().to_path_buf()], MAX_DEPTH);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"report.pdf"));
        assert!(names.contains(&"design.svg"), "depth-3 file indexed");
        assert!(names.contains(&"Downloads"), "dirs are entries too");
        assert!(!names.contains(&"secret"), "hidden dirs not descended");
        assert!(!names.contains(&"dep.js"), "node_modules not descended");
        assert!(names.contains(&"node_modules"), "…but listed as a dir");
    }

    #[test]
    fn file_query_heuristic() {
        assert!(looks_like_file_query("report.pdf"));
        assert!(looks_like_file_query("archive.tar.gz"));
        assert!(looks_like_file_query("~/projects/affinity"));
        assert!(looks_like_file_query("/etc/hosts"));
        assert!(!looks_like_file_query("report"));
        assert!(!looks_like_file_query("1.5"));
        assert!(!looks_like_file_query("firefox"));
    }

    #[test]
    fn recent_filters() {
        assert_eq!(recent_filter("pdf"), RecentFilter::Ext(vec!["pdf"]));
        assert_eq!(recent_filter("screenshots"), RecentFilter::Screenshots);
        assert_eq!(recent_filter(""), RecentFilter::All);
        assert!(matches!(recent_filter("quarterly"), RecentFilter::Fuzzy(_)));

        let shot = Path::new("/home/x/Pictures/Screenshots/area.png");
        assert!(matches_recent(shot, "area.png", &RecentFilter::Screenshots).is_some());
        let named = Path::new("/tmp/Screenshot_2026.png");
        assert!(matches_recent(named, "Screenshot_2026.png", &RecentFilter::Screenshots).is_some());
        let other = Path::new("/tmp/photo.png");
        assert!(matches_recent(other, "photo.png", &RecentFilter::Screenshots).is_none());
    }

    #[test]
    fn xbel_parsing_orders_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old file.txt");
        let new = dir.path().join("new.pdf");
        touch(&old);
        touch(&new);
        let xbel = format!(
            r#"<?xml version="1.0"?>
<xbel version="1.0">
  <bookmark href="{}" added="2026-01-01T00:00:00Z" modified="2026-01-02T00:00:00Z" visited="2026-01-02T00:00:00Z"></bookmark>
  <bookmark href="{}" added="2026-07-01T00:00:00Z" modified="2026-07-02T00:00:00Z" visited="2026-07-02T00:00:00Z"></bookmark>
  <bookmark href="https://not-a-file.example/x" modified="2026-08-01T00:00:00Z"></bookmark>
</xbel>"#,
            filemanager::path_to_file_uri(&old),
            filemanager::path_to_file_uri(&new),
        );
        let recents = parse_recents(&xbel);
        assert_eq!(recents.len(), 2, "non-file scheme skipped");
        assert_eq!(recents[0].0, new, "newest first");
        assert_eq!(recents[1].0, old, "percent-encoded space decoded");
    }

    #[tokio::test]
    async fn prefixed_and_unprefixed_queries() {
        let (_dir, provider) = fixture(None);

        // file report → report.pdf
        let items = provider
            .query(&ctx("report", Some(Prefix::File)), CancellationToken::new())
            .await
            .unwrap();
        assert!(items.iter().any(|i| i.title == "report.pdf"));

        // folder downloads → the Downloads dir, dirs only
        let items = provider
            .query(
                &ctx("downloads", Some(Prefix::Folder)),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Downloads");

        // unprefixed "report.pdf" fires the heuristic…
        let items = provider
            .query(&ctx("report.pdf", None), CancellationToken::new())
            .await
            .unwrap();
        assert!(!items.is_empty());
        // …but bare "report" stays silent unprefixed.
        let items = provider
            .query(&ctx("report", None), CancellationToken::new())
            .await
            .unwrap();
        assert!(items.is_empty());
    }

    #[tokio::test]
    async fn path_completion_lists_matching_entries() {
        let (_dir, provider) = fixture(None);
        // "~/projects/aff" → the affinity dir under the fixture home.
        let items = provider
            .query(&ctx("~/projects/aff", None), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "affinity");

        // Trailing slash lists contents.
        let items = provider
            .query(&ctx("~/projects/affinity/", None), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "design.svg");
    }

    #[tokio::test]
    async fn recent_query_reads_xbel() {
        let (dir, provider) = fixture(None);
        let pdf = dir.path().join("report.pdf");
        let md = dir.path().join("notes.md");
        let xbel = format!(
            r#"<xbel><bookmark href="{}" modified="2026-07-01T10:00:00Z"></bookmark>
<bookmark href="{}" modified="2026-07-02T10:00:00Z"></bookmark></xbel>"#,
            filemanager::path_to_file_uri(&pdf),
            filemanager::path_to_file_uri(&md),
        );
        std::fs::write(dir.path().join("recently-used.xbel"), xbel).unwrap();

        let items = provider
            .query(&ctx("pdf", Some(Prefix::Recent)), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "report.pdf");

        let items = provider
            .query(&ctx("", Some(Prefix::Recent)), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "notes.md", "newest first");
    }

    #[tokio::test]
    async fn actions_and_modifier_slots() {
        let (_dir, provider) = fixture(None);
        let items = provider
            .query(&ctx("report", Some(Prefix::File)), CancellationToken::new())
            .await
            .unwrap();
        let actions = &items[0].actions;
        assert_eq!(actions[0].id, "open", "Enter opens");
        let reveal = actions.iter().find(|a| a.id == "reveal").unwrap();
        assert_eq!(reveal.enter_modifier, Some(EnterModifier::Ctrl));
        let copy = actions.iter().find(|a| a.id == "copy-path").unwrap();
        assert_eq!(copy.enter_modifier, Some(EnterModifier::Alt));
    }

    #[tokio::test]
    async fn execute_open_and_copy() {
        let opened = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = opened.clone();
        let (dir, provider) = fixture(Some(Arc::new(move |uri: &str| {
            sink.lock().unwrap().push(uri.to_string());
            Ok(())
        })));
        let pdf = dir.path().join("report.pdf");

        let outcome = provider
            .execute(&ExecuteRequest {
                item_id: format!("files:{}", pdf.display()),
                action_id: "open".into(),
                provider_id: "files".into(),
                query_id: 1,
            })
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::HideWindow);
        assert_eq!(
            opened.lock().unwrap().as_slice(),
            [filemanager::path_to_file_uri(&pdf)]
        );

        let outcome = provider
            .execute(&ExecuteRequest {
                item_id: format!("files:{}", pdf.display()),
                action_id: "copy-path".into(),
                provider_id: "files".into(),
                query_id: 1,
            })
            .await
            .unwrap();
        assert_eq!(
            outcome,
            ExecOutcome::CopyToClipboard(pdf.display().to_string())
        );

        // Vanished file → refresh, not an error; relative ids rejected.
        let outcome = provider
            .execute(&ExecuteRequest {
                item_id: "files:/nonexistent/x.pdf".into(),
                action_id: "open".into(),
                provider_id: "files".into(),
                query_id: 1,
            })
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::RefreshQuery);
        let err = provider
            .execute(&ExecuteRequest {
                item_id: "files:relative/path".into(),
                action_id: "open".into(),
                provider_id: "files".into(),
                query_id: 1,
            })
            .await;
        assert!(err.is_err());
    }
}
