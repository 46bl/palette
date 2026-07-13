//! Clipboard history under the `clip` prefix: browse and restore recent
//! clipboard entries pulled live from the detected history backend —
//! KDE's klipper or cliphist (Hyprland/niri/sway setups).
//!
//! ```text
//! clip                → list clipboard history, most-recent first
//! clip nixos flake    → fuzzy-search the entries' previews
//! ```
//! Enter re-copies the selected entry to the clipboard.
//!
//! PRIVACY: clipboard history is surfaced *only* under the explicit `clip`
//! prefix. It is never passively indexed, never mixed into unprefixed
//! results, and never written to `palette.db` — the palette holds nothing;
//! every entry is fetched live from the backend for the duration of one
//! query and dropped afterwards. The usage store only ever sees the row id
//! (`clip:<n>`, a position — see below), which carries no clipboard
//! content. klipper omits entries that applications mark secret (password
//! managers, etc.), so those never reach the palette either; cliphist users
//! get the same effect from `wl-paste`'s sensitive-content handling.
//!
//! The row id encodes the entry's *position* in the fetched list
//! (`clip:<n>`), never the entry text and never the backend token — cliphist
//! tokens embed preview text, which must not leak into ids (ids round-trip
//! through the UI and reach the usage store). On execute the CURRENT entry
//! list is re-fetched and position `n` is resolved to that list's token;
//! [`palette_platform::clipboard::set_history_item`] then re-fetches the
//! FULL original text behind the token (previews are truncated — copying a
//! preview would corrupt the user's data). History can shift between query
//! and execute; the race is benign: worst case the user copies whatever
//! entry now occupies that slot, and an out-of-range position simply
//! refreshes the query.

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use palette_core::fuzzy::fuzzy_score;
use palette_core::{
    Action, ExecOutcome, ExecuteRequest, IconHint, Prefix, Provider, ProviderError, QueryContext,
    ResultItem,
};

use palette_platform::clipboard::{self, HistoryBackend, HistoryEntry};
use palette_platform::env::{self, EnvKind};

/// Never fetch more than this many entries from the backend for one query.
const HISTORY_LIMIT: usize = 50;

/// Row titles show at most this many chars of the (flattened) preview.
const PREVIEW_CHARS: usize = 70;

/// Help row shown when history is unavailable on a klipper-shaped setup.
const KLIPPER_HELP: (&str, &str) = (
    "Clipboard history unavailable (is klipper running?)",
    "klipper provides clipboard history on KDE Plasma",
);

/// Help row shown when history is unavailable on a cliphist-shaped setup.
const CLIPHIST_HELP: (&str, &str) = (
    "Clipboard history unavailable (is cliphist installed?)",
    "Install cliphist and add `wl-paste --watch cliphist store` to your compositor config",
);

pub struct ClipProvider;

impl ClipProvider {
    pub fn new() -> Self {
        Self
    }
}

impl Default for ClipProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// Flatten a preview to a single line and truncate it for display: every
/// run of whitespace (newlines, tabs, spaces) collapses to a single space,
/// and the result is cut to [`PREVIEW_CHARS`] characters with a trailing
/// ellipsis. Truncation is on `char` boundaries, so multi-byte text is
/// never sliced mid-character.
fn preview(text: &str) -> String {
    // Collapse any whitespace run into one space; trim the ends.
    let mut flat = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            in_space = true;
        } else {
            if in_space && !flat.is_empty() {
                flat.push(' ');
            }
            in_space = false;
            flat.push(c);
        }
    }

    if flat.chars().count() <= PREVIEW_CHARS {
        return flat;
    }
    let mut out: String = flat.chars().take(PREVIEW_CHARS).collect();
    out.push('…');
    out
}

/// `clip:<position>` where position is a base-10 `usize` index into the
/// fetched entry list. Tokens and entry text never appear here (see the
/// module docs), so arbitrary clipboard bytes can never corrupt an id.
fn encode_id(index: usize) -> String {
    format!("clip:{index}")
}

/// Strict inverse of [`encode_id`]: only a plain non-negative decimal index
/// is accepted. Hostile ids (`clip:abc`, `clip:`, `clip:-1`, `clip:1 `) are
/// rejected so tampered ids can never reach a backend.
fn parse_id(id: &str) -> Option<usize> {
    id.strip_prefix("clip:")?.parse::<usize>().ok()
}

fn history_row(index: usize, entry: &HistoryEntry) -> ResultItem {
    ResultItem {
        id: encode_id(index),
        title: preview(&entry.preview),
        // No char-count subtitle any more: both backends hand out truncated
        // previews, so the full length is unknown until execute.
        subtitle: None,
        // Preserve backend order: index 0 (most recent) scores highest.
        score: (HISTORY_LIMIT - index.min(HISTORY_LIMIT)) as f32,
        provider_id: "clip".into(),
        icon: Some(IconHint::Named("edit-paste".into())),
        actions: vec![Action::new("paste", "Copy to clipboard")],
    }
}

/// Pure help-text chooser, unit-testable with injected environments. `None`
/// backend = history disabled/undetected: KDE setups get klipper guidance,
/// everything else gets the cliphist install hint. `Some(backend)` =
/// detection picked a backend but it stopped answering: guidance follows
/// the backend actually in use, whatever the desktop looks like.
fn help_text(env: EnvKind, backend: Option<HistoryBackend>) -> (&'static str, &'static str) {
    match backend {
        Some(HistoryBackend::Klipper) => KLIPPER_HELP,
        Some(HistoryBackend::Cliphist) => CLIPHIST_HELP,
        None => match env {
            EnvKind::Kde => KLIPPER_HELP,
            _ => CLIPHIST_HELP,
        },
    }
}

fn help_row(env: EnvKind, backend: Option<HistoryBackend>) -> ResultItem {
    let (title, subtitle) = help_text(env, backend);
    ResultItem {
        id: "clip:help".into(),
        title: title.into(),
        subtitle: Some(subtitle.into()),
        score: 1.0,
        provider_id: "clip".into(),
        icon: Some(IconHint::Named("dialog-information".into())),
        actions: vec![Action::new("noop", "Dismiss")],
    }
}

/// Shown when a backend is reachable but has nothing recorded yet (e.g.
/// cliphist before its watch loop stores the first copy).
fn empty_row() -> ResultItem {
    ResultItem {
        id: "clip:empty".into(),
        title: "Clipboard history is empty".into(),
        subtitle: Some("Copied text will show up here".into()),
        score: 1.0,
        provider_id: "clip".into(),
        icon: Some(IconHint::Named("edit-paste".into())),
        actions: vec![Action::new("noop", "Dismiss")],
    }
}

/// Pure row-building over fetched entries, factored out so query logic is
/// testable without touching a real backend. Empty term → backend order
/// (most-recent first); otherwise fuzzy-filter over each entry's preview,
/// best matches first, capped at `max`.
fn build_rows(entries: &[HistoryEntry], term: &str, max: usize) -> Vec<ResultItem> {
    let term = term.trim();
    if term.is_empty() {
        return entries
            .iter()
            .take(max)
            .enumerate()
            .map(|(i, entry)| history_row(i, entry))
            .collect();
    }

    let mut scored: Vec<(f32, usize, &HistoryEntry)> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| fuzzy_score(term, &entry.preview).map(|s| (s, i, entry)))
        .collect();
    // Higher score first; ties keep the backend's recency order (lower index).
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(max)
        .map(|(_, i, entry)| history_row(i, entry))
        .collect()
}

#[async_trait]
impl Provider for ClipProvider {
    fn id(&self) -> &'static str {
        "clip"
    }

    fn prefixes(&self) -> &'static [Prefix] {
        &[Prefix::Clip]
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        _cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        // No backend at all (nothing detected, or disabled by config): one
        // environment-appropriate help row, never an error or a crash.
        let Some(backend) = clipboard::history_backend().await else {
            return Ok(vec![help_row(env::current(), None)]);
        };
        let entries = match clipboard::history(HISTORY_LIMIT).await {
            Ok(entries) => entries,
            // Backend detected but not answering (e.g. klipper quit since
            // startup): guidance for that backend.
            Err(_) => return Ok(vec![help_row(env::current(), Some(backend))]),
        };
        if entries.is_empty() && ctx.term.trim().is_empty() {
            return Ok(vec![empty_row()]);
        }
        Ok(build_rows(&entries, &ctx.term, ctx.max_results))
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        if req.item_id == "clip:help" || req.item_id == "clip:empty" {
            return Ok(ExecOutcome::KeepOpen);
        }

        let index = parse_id(&req.item_id)
            .ok_or_else(|| ProviderError::UnknownItem(req.item_id.clone()))?;

        // Re-fetch live: history may have shifted since the query, and the
        // id deliberately carries only a position (see module docs). If the
        // backend is now unreachable, refresh rather than error.
        let entries = match clipboard::history(HISTORY_LIMIT).await {
            Ok(entries) => entries,
            Err(_) => return Ok(ExecOutcome::RefreshQuery),
        };
        let Some(entry) = entries.get(index) else {
            // The slot no longer exists (entries removed): refresh the list.
            return Ok(ExecOutcome::RefreshQuery);
        };
        // set_history_item resolves the token to the FULL original text
        // before writing the clipboard — previews are truncated and must
        // never be what lands there.
        clipboard::set_history_item(&entry.token)
            .await
            .map_err(|e| ProviderError::Exec(e.to_string()))?;
        Ok(ExecOutcome::HideWindow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(token: &str, preview: &str) -> HistoryEntry {
        HistoryEntry {
            token: token.into(),
            preview: preview.into(),
        }
    }

    /// Mixed-backend-shaped fixture: klipper-style index tokens would be
    /// "0","1",…; cliphist-style tokens are "id\tpreview". Rows must treat
    /// tokens as fully opaque, so the shape must not matter.
    fn entries() -> Vec<HistoryEntry> {
        vec![
            entry("101\tmost recent entry", "most recent entry"),
            entry("87\tsecond\nline entry", "second\nline entry"),
            entry("53\tnixos flake config", "nixos flake config"),
            entry("12\tsome\t\ttabbed   text", "some\t\ttabbed   text"),
        ]
    }

    #[test]
    fn preview_flattens_whitespace_runs() {
        assert_eq!(preview("plain text"), "plain text");
        assert_eq!(preview("line1\nline2\r\nline3"), "line1 line2 line3");
        assert_eq!(preview("a\t\tb   c"), "a b c");
        assert_eq!(preview("  leading and trailing  "), "leading and trailing");
        // A whitespace-only preview collapses to nothing.
        assert_eq!(preview("\n\t  \n"), "");
    }

    #[test]
    fn preview_truncates_at_char_boundary_with_ellipsis() {
        let exact = "y".repeat(PREVIEW_CHARS);
        assert_eq!(preview(&exact), exact);

        let long = "x".repeat(100);
        let p = preview(&long);
        assert_eq!(p.chars().count(), PREVIEW_CHARS + 1);
        assert!(p.ends_with('…'));
        assert!(p.starts_with(&"x".repeat(PREVIEW_CHARS)));
    }

    #[test]
    fn preview_is_unicode_safe_never_slices_mid_char() {
        // Every char is multi-byte; truncation must land on a char boundary.
        let long = "é".repeat(100);
        let p = preview(&long);
        assert_eq!(p.chars().count(), PREVIEW_CHARS + 1);
        assert!(p.ends_with('…'));
        assert!(p.starts_with(&"é".repeat(PREVIEW_CHARS)));

        // Emoji (4-byte, and grapheme-heavy) must not panic either.
        let emoji = "🦀".repeat(80);
        let p = preview(&emoji);
        assert_eq!(p.chars().count(), PREVIEW_CHARS + 1);
    }

    #[test]
    fn id_encode_parse_round_trips() {
        for i in [0usize, 1, 7, 49, 12345] {
            assert_eq!(parse_id(&encode_id(i)), Some(i));
        }
    }

    #[test]
    fn hostile_ids_are_rejected() {
        for bad in [
            "clip:abc",
            "clip:",
            "clip:-1",
            "clip:1.0",
            "clip: 1",
            "clip:1 ",
            "clip:0x1",
            "clip:help",
            "clip:empty",
            "clip",
            "notclip:1",
            "clip:1:2",
            "clip:1\ttoken-shaped",
        ] {
            assert_eq!(parse_id(bad), None, "{bad:?} must be rejected");
        }
    }

    #[test]
    fn empty_term_lists_most_recent_first_in_backend_order() {
        let entries = entries();
        let rows = build_rows(&entries, "", 32);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].id, "clip:0");
        assert_eq!(rows[0].title, "most recent entry");
        assert_eq!(rows[1].id, "clip:1");
        // Display preview flattens the embedded newline.
        assert_eq!(rows[1].title, "second line entry");
        assert_eq!(rows[3].id, "clip:3");
        assert_eq!(rows[3].title, "some tabbed text");
        // Recency ordering: index 0 outranks later entries.
        assert!(rows[0].score > rows[1].score);
        assert!(rows[1].score > rows[2].score);
    }

    #[test]
    fn empty_term_respects_max_results() {
        let entries = entries();
        let rows = build_rows(&entries, "", 2);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "clip:0");
        assert_eq!(rows[1].id, "clip:1");
    }

    #[test]
    fn ids_carry_positions_never_tokens() {
        // PRIVACY: cliphist tokens embed preview text; ids round-trip
        // through the UI and the usage store, so tokens must never leak
        // into them.
        let entries = entries();
        let rows = build_rows(&entries, "", 32);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.id, format!("clip:{i}"));
            assert!(!row.id.contains('\t'));
        }
    }

    #[test]
    fn nonempty_term_fuzzy_filters_previews() {
        let entries = entries();
        let rows = build_rows(&entries, "nixos", 32);
        assert_eq!(rows.len(), 1);
        // The id carries the original list position, preserved through
        // filtering (execute re-fetches and indexes into the fresh list).
        assert_eq!(rows[0].id, "clip:2");
        assert_eq!(rows[0].title, "nixos flake config");

        // No match → no rows (no noise).
        let rows = build_rows(&entries, "zzzqqq", 32);
        assert!(rows.is_empty());
    }

    #[test]
    fn fuzzy_matches_index_stays_bound_to_original_slot() {
        // An entry that only matches at a non-zero position must keep that
        // position in its id, since execute resolves position → token
        // against the freshly fetched list.
        let entries = vec![
            entry("3\tapple", "apple"),
            entry("2\tbanana", "banana"),
            entry("1\tcherry", "cherry"),
        ];
        let rows = build_rows(&entries, "cherry", 32);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "clip:2");
        assert_eq!(parse_id(&rows[0].id), Some(2));
    }

    #[test]
    fn actions_and_icon_are_stable() {
        let rows = build_rows(&entries(), "", 32);
        assert_eq!(rows[0].actions.len(), 1);
        assert_eq!(rows[0].actions[0].id, "paste");
        assert!(!rows[0].actions[0].destructive);
        assert_eq!(rows[0].icon, Some(IconHint::Named("edit-paste".into())));
        assert_eq!(rows[0].provider_id, "clip");
        // Length subtitles are gone: previews are backend-truncated, so a
        // char count would lie about the full entry.
        assert_eq!(rows[0].subtitle, None);
    }

    #[test]
    fn help_text_disabled_on_kde_points_at_klipper() {
        let (title, subtitle) = help_text(EnvKind::Kde, None);
        assert!(title.contains("klipper"));
        assert!(subtitle.contains("KDE Plasma"));
    }

    #[test]
    fn help_text_disabled_off_kde_points_at_cliphist_install() {
        for env in [
            EnvKind::Hyprland,
            EnvKind::Niri,
            EnvKind::Sway,
            EnvKind::Gnome,
            EnvKind::Unknown,
        ] {
            let (title, subtitle) = help_text(env, None);
            assert!(title.contains("cliphist"), "{env:?}");
            assert!(
                subtitle.contains("wl-paste --watch cliphist store"),
                "{env:?}: install guidance must include the watch loop"
            );
        }
    }

    #[test]
    fn help_text_follows_the_selected_backend_over_the_environment() {
        // klipper selected but gone (even on a weird env): klipper guidance.
        let (title, _) = help_text(EnvKind::Unknown, Some(HistoryBackend::Klipper));
        assert!(title.contains("klipper"));
        // cliphist selected but erroring on KDE: cliphist guidance.
        let (title, subtitle) = help_text(EnvKind::Kde, Some(HistoryBackend::Cliphist));
        assert!(title.contains("cliphist"));
        assert!(subtitle.contains("wl-paste"));
    }

    #[test]
    fn help_row_shape_is_inert() {
        let row = help_row(EnvKind::Kde, None);
        assert_eq!(row.id, "clip:help");
        assert_eq!(row.provider_id, "clip");
        assert_eq!(row.actions.len(), 1);
        assert_eq!(row.actions[0].id, "noop");
    }

    #[test]
    fn empty_row_says_history_is_empty() {
        let row = empty_row();
        assert_eq!(row.id, "clip:empty");
        assert_eq!(row.title, "Clipboard history is empty");
        assert_eq!(row.actions[0].id, "noop");
    }
}
