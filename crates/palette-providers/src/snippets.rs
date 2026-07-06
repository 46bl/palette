//! Saved text snippets under the `snip` prefix: save small pieces of text
//! by name and copy them back to the clipboard from the palette.
//!
//! ```text
//! snip                          → list all snippets (Enter copies)
//! snip list                     → same as above
//! snip add addr 42 Main St, 4B  → save (or replace) snippet 'addr'
//! snip remove addr              → remove snippet 'addr' (alias: rm)
//! snip main st                  → fuzzy search over names and text
//! ```
//!
//! Names are short lowercase identifiers (`[a-z0-9][a-z0-9_-]{0,31}`);
//! subcommand words (`add`/`remove`/`rm`/`list`) are refused as names. The
//! snippet text is everything after the name with its inner spacing intact
//! (the core parser preserves inner whitespace in `term`). The save id
//! embeds the text after the name (`snippets:save:<name>:<text>`) and is
//! parsed with a single-split on `:`, so text containing colons round-trips;
//! the name is re-validated at execute time because ids travel through the UI.
//!
//! SECURITY / PRIVACY: snippet text is persisted as plaintext rows in
//! `palette.db` (the same SQLite file as the usage history) with no
//! encryption at rest. Do not store passwords, tokens, or other secrets in
//! snippets — use a real secret manager for those.

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use palette_core::fuzzy::fuzzy_score;
use palette_core::{
    Action, ExecOutcome, ExecuteRequest, IconHint, Prefix, Provider, ProviderError, QueryContext,
    ResultItem,
};

use crate::store::UsageStore;

/// Subcommand words that can never be snippet names — `snip remove list`
/// must stay unambiguous.
const RESERVED_NAMES: &[&str] = &["add", "remove", "rm", "list"];

/// Fuzzy matches against the snippet *text* count less than name matches.
const TEXT_WEIGHT: f32 = 0.7;

/// Subtitle previews show at most this many chars of the text.
const PREVIEW_CHARS: usize = 60;

pub struct SnippetsProvider {
    store: Option<UsageStore>,
}

#[derive(Debug, PartialEq)]
enum Intent {
    List,
    Add {
        name: String,
        text: String,
    },
    Remove {
        name: String,
    },
    Fuzzy {
        needle: String,
    },
    /// Grammar or validation problems worth explaining inline.
    Help(String),
}

impl SnippetsProvider {
    pub fn new(store: Option<UsageStore>) -> Self {
        Self { store }
    }
}

fn parse(term: &str) -> Intent {
    let term = term.trim();
    if term.is_empty() {
        return Intent::List;
    }
    let (token, rest) = split_token(term);
    match token.to_lowercase().as_str() {
        "list" if rest.is_empty() => Intent::List,
        "add" => parse_add(rest),
        "remove" | "rm" => {
            let (name, _) = split_token(rest);
            if name.is_empty() {
                Intent::Help("usage: snip remove <name>".into())
            } else {
                Intent::Remove {
                    name: name.to_lowercase(),
                }
            }
        }
        _ => Intent::Fuzzy {
            needle: term.to_string(),
        },
    }
}

fn parse_add(rest: &str) -> Intent {
    let (name, text) = split_token(rest);
    if name.is_empty() {
        return Intent::Help("usage: snip add <name> <text>".into());
    }
    let name = name.to_lowercase();
    if let Err(reason) = validate_name(&name) {
        return Intent::Help(reason);
    }
    if text.is_empty() {
        return Intent::Help(format!("missing snippet text for '{name}'"));
    }
    Intent::Add {
        name,
        text: text.to_string(),
    }
}

/// First whitespace-delimited token plus the remainder with the *separating*
/// whitespace stripped but inner spacing preserved (`str::split_once`, not
/// `split_whitespace`, so snippet text keeps its exact spacing).
fn split_token(s: &str) -> (&str, &str) {
    match s.split_once(char::is_whitespace) {
        Some((token, rest)) => (token, rest.trim_start()),
        None => (s, ""),
    }
}

/// `^[a-z0-9][a-z0-9_-]{0,31}$`, minus the subcommand words. Callers
/// lowercase first; execute-time callers get hostile ids rejected here.
fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 32 {
        return Err("name must be 1–32 characters".into());
    }
    if !name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        || !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err("name must be lowercase alphanumeric (plus - and _)".into());
    }
    if RESERVED_NAMES.contains(&name) {
        return Err(format!("'{name}' is a snip subcommand, pick another name"));
    }
    Ok(())
}

/// First ~[`PREVIEW_CHARS`] chars of the text on a single line; newlines
/// render as ␤ so multi-line snippets stay one row tall.
fn preview(text: &str) -> String {
    let flat = text.replace("\r\n", "\n");
    let mut out = String::new();
    for (i, c) in flat.chars().enumerate() {
        if i == PREVIEW_CHARS {
            out.push('…');
            break;
        }
        out.push(match c {
            '\n' | '\r' => '␤',
            other => other,
        });
    }
    out
}

fn snippet_row(name: &str, text: &str, score: f32) -> ResultItem {
    ResultItem {
        id: format!("snippets:copy:{name}"),
        title: name.to_string(),
        subtitle: Some(preview(text)),
        score,
        provider_id: "snippets".into(),
        icon: Some(IconHint::Named("edit-copy".into())),
        actions: vec![
            Action::new("copy", "Copy snippet"),
            Action::destructive("remove", "Remove snippet"),
        ],
    }
}

fn help_row(message: String) -> ResultItem {
    ResultItem {
        id: "snippets:help".into(),
        title: message,
        subtitle: Some("snip add <name> <text> · snip remove <name> · snip list".into()),
        score: 1.0,
        provider_id: "snippets".into(),
        icon: Some(IconHint::Named("dialog-information".into())),
        actions: vec![Action::new("noop", "Dismiss")],
    }
}

#[async_trait]
impl Provider for SnippetsProvider {
    fn id(&self) -> &'static str {
        "snippets"
    }

    fn prefixes(&self) -> &'static [Prefix] {
        &[Prefix::Snip]
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        _cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        // Without the store there is nothing to list or save; explain
        // instead of silently showing nothing.
        let Some(store) = &self.store else {
            return Ok(vec![help_row(
                "snippet store unavailable — snippet management needs palette.db".into(),
            )]);
        };

        let items = match parse(&ctx.term) {
            Intent::List => {
                let mut rows: Vec<ResultItem> = store
                    .list_snippets()
                    .iter()
                    .map(|(name, text)| snippet_row(name, text, 1.0))
                    .collect();
                rows.push(ResultItem {
                    id: "snippets:help".into(),
                    title: "snip add <name> <text>".into(),
                    subtitle: Some(
                        "Save a snippet; Enter copies it later. Stored in plaintext — not for secrets".into(),
                    ),
                    score: 0.1,
                    provider_id: "snippets".into(),
                    icon: Some(IconHint::Named("list-add".into())),
                    actions: vec![Action::new("noop", "Dismiss")],
                });
                rows
            }
            Intent::Add { name, text } => vec![ResultItem {
                id: format!("snippets:save:{name}:{text}"),
                title: format!("Save snippet '{name}'"),
                subtitle: Some(preview(&text)),
                score: 1.0,
                provider_id: "snippets".into(),
                icon: Some(IconHint::Named("list-add".into())),
                actions: vec![Action::new("save", "Save snippet")],
            }],
            Intent::Remove { name } => {
                match store.list_snippets().into_iter().find(|(n, _)| *n == name) {
                    Some((_, text)) => vec![ResultItem {
                        id: format!("snippets:remove:{name}"),
                        title: format!("Remove snippet '{name}'"),
                        subtitle: Some(preview(&text)),
                        score: 1.0,
                        provider_id: "snippets".into(),
                        icon: Some(IconHint::Named("list-remove".into())),
                        actions: vec![Action::destructive("remove", "Remove snippet")],
                    }],
                    None => vec![help_row(format!("no snippet named '{name}'"))],
                }
            }
            Intent::Fuzzy { needle } => {
                let mut scored: Vec<(f32, String, String)> = store
                    .list_snippets()
                    .into_iter()
                    .filter_map(|(name, text)| {
                        let by_name = fuzzy_score(&needle, &name);
                        let by_text = fuzzy_score(&needle, &text).map(|s| s * TEXT_WEIGHT);
                        let best = match (by_name, by_text) {
                            (Some(a), Some(b)) => a.max(b),
                            (Some(a), None) => a,
                            (None, Some(b)) => b,
                            (None, None) => return None,
                        };
                        Some((best, name, text))
                    })
                    .collect();
                scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                scored
                    .into_iter()
                    .take(ctx.max_results)
                    .map(|(score, name, text)| snippet_row(&name, &text, score))
                    .collect()
            }
            Intent::Help(message) => vec![help_row(message)],
        };
        Ok(items)
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        let rest = req
            .item_id
            .strip_prefix("snippets:")
            .ok_or_else(|| ProviderError::UnknownItem(req.item_id.clone()))?;

        if rest == "help" {
            return Ok(ExecOutcome::KeepOpen);
        }

        let store = self
            .store
            .as_ref()
            .ok_or_else(|| ProviderError::Unavailable("usage store unavailable".into()))?;

        if let Some(spec) = rest.strip_prefix("save:") {
            // Text may itself contain colons: split only at the first one.
            let (name, text) = spec
                .split_once(':')
                .ok_or_else(|| ProviderError::UnknownItem(req.item_id.clone()))?;
            // Defense in depth: the id round-tripped through the UI.
            validate_name(name).map_err(ProviderError::Exec)?;
            if text.is_empty() {
                return Err(ProviderError::UnknownItem(req.item_id.clone()));
            }
            store.add_snippet(name, text).map_err(ProviderError::Exec)?;
            tracing::info!(name, "snippet saved");
            return Ok(ExecOutcome::HideWindow);
        }

        if let Some(name) = rest.strip_prefix("copy:") {
            validate_name(name).map_err(ProviderError::Exec)?;
            return match req.action_id.as_str() {
                "copy" => {
                    let text = store
                        .list_snippets()
                        .into_iter()
                        .find_map(|(n, t)| (n == name).then_some(t));
                    match text {
                        Some(text) => Ok(ExecOutcome::CopyToClipboard(text)),
                        // Deleted underneath us: refresh instead of erroring.
                        None => Ok(ExecOutcome::RefreshQuery),
                    }
                }
                "remove" => {
                    if store.remove_snippet(name) {
                        tracing::info!(name, "snippet removed");
                    }
                    Ok(ExecOutcome::RefreshQuery)
                }
                other => Err(ProviderError::UnknownItem(other.to_string())),
            };
        }

        if let Some(name) = rest.strip_prefix("remove:") {
            validate_name(name).map_err(ProviderError::Exec)?;
            if store.remove_snippet(name) {
                tracing::info!(name, "snippet removed");
            }
            return Ok(ExecOutcome::RefreshQuery);
        }

        Err(ProviderError::UnknownItem(req.item_id.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(term: &str) -> QueryContext {
        QueryContext {
            query_id: 1,
            raw: format!("snip {term}"),
            term: term.into(),
            prefix: Some(Prefix::Snip),
            max_results: 32,
        }
    }

    fn store_in(dir: &tempfile::TempDir) -> UsageStore {
        UsageStore::open(&dir.path().join("t.db")).unwrap()
    }

    async fn exec(
        p: &SnippetsProvider,
        item_id: &str,
        action_id: &str,
    ) -> Result<ExecOutcome, ProviderError> {
        p.execute(&ExecuteRequest {
            item_id: item_id.into(),
            action_id: action_id.into(),
            provider_id: "snippets".into(),
            query_id: 1,
        })
        .await
    }

    #[test]
    fn name_validation_table() {
        for good in ["a", "z9", "0", "addr", "my-snip_2", &"a".repeat(32) as &str] {
            assert!(validate_name(good).is_ok(), "{good:?} should be valid");
        }
        for bad in [
            "",
            "A",
            "Addr",
            "-x",
            "_x",
            "a b",
            "a:b",
            "añ",
            &"a".repeat(33) as &str,
            "add",
            "remove",
            "rm",
            "list",
        ] {
            assert!(validate_name(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn parse_grammar() {
        assert_eq!(parse(""), Intent::List);
        assert_eq!(parse("list"), Intent::List);
        assert_eq!(
            parse("add addr 42 Main St"),
            Intent::Add {
                name: "addr".into(),
                text: "42 Main St".into()
            }
        );
        // Names are lowercased; text spacing is preserved verbatim.
        assert_eq!(
            parse("add ADDR 42  Main   St"),
            Intent::Add {
                name: "addr".into(),
                text: "42  Main   St".into()
            }
        );
        assert_eq!(
            parse("remove addr"),
            Intent::Remove {
                name: "addr".into()
            }
        );
        assert_eq!(
            parse("rm ADDR"),
            Intent::Remove {
                name: "addr".into()
            }
        );
        assert_eq!(
            parse("42 main"),
            Intent::Fuzzy {
                needle: "42 main".into()
            }
        );
        // "list <something>" is a search, not the list subcommand.
        assert_eq!(
            parse("list extra"),
            Intent::Fuzzy {
                needle: "list extra".into()
            }
        );
        // Missing pieces and bad names are explained, not guessed at.
        assert!(matches!(parse("add"), Intent::Help(_)));
        assert!(matches!(parse("add addr"), Intent::Help(_)));
        assert!(matches!(parse("add add x"), Intent::Help(_)));
        assert!(matches!(parse("add Bad!Name x"), Intent::Help(_)));
        assert!(matches!(parse("remove"), Intent::Help(_)));
        assert!(matches!(parse("rm"), Intent::Help(_)));
    }

    #[test]
    fn preview_flattens_and_truncates() {
        assert_eq!(preview("42 Main St"), "42 Main St");
        assert_eq!(preview("line1\nline2\r\nline3"), "line1␤line2␤line3");
        let exact = "y".repeat(60);
        assert_eq!(preview(&exact), exact);
        let long = "x".repeat(100);
        let p = preview(&long);
        assert_eq!(p.chars().count(), 61);
        assert!(p.ends_with('…'));
        assert!(p.starts_with(&"x".repeat(60)));
    }

    #[tokio::test]
    async fn multiword_multi_colon_text_round_trips_through_id() {
        let dir = tempfile::tempdir().unwrap();
        let p = SnippetsProvider::new(Some(store_in(&dir)));

        let text = "hello:  world::again  end";
        let items = p
            .query(&ctx(&format!("add motd {text}")), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, format!("snippets:save:motd:{text}"));
        assert_eq!(items[0].actions[0].id, "save");

        let outcome = exec(&p, &items[0].id, "save").await.unwrap();
        assert_eq!(outcome, ExecOutcome::HideWindow);
        assert_eq!(
            p.store.as_ref().unwrap().list_snippets(),
            vec![("motd".to_string(), text.to_string())]
        );
    }

    #[tokio::test]
    async fn add_list_copy_remove_flow() {
        let dir = tempfile::tempdir().unwrap();
        let p = SnippetsProvider::new(Some(store_in(&dir)));

        // add → save row → execute persists.
        let items = p
            .query(&ctx("add addr 42 Main St"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Save snippet 'addr'");
        assert_eq!(
            exec(&p, &items[0].id, "save").await.unwrap(),
            ExecOutcome::HideWindow
        );

        // list ("" and "list") shows the snippet plus the usage help row.
        for term in ["", "list"] {
            let items = p.query(&ctx(term), CancellationToken::new()).await.unwrap();
            assert_eq!(items.len(), 2, "snippet row + help row for {term:?}");
            let row = items.iter().find(|i| i.id == "snippets:copy:addr").unwrap();
            assert_eq!(row.title, "addr");
            assert_eq!(row.subtitle.as_deref(), Some("42 Main St"));
            assert_eq!(row.actions[0].id, "copy");
            assert!(
                row.actions
                    .iter()
                    .any(|a| a.id == "remove" && a.destructive)
            );
        }

        // Enter copies the text.
        assert_eq!(
            exec(&p, "snippets:copy:addr", "copy").await.unwrap(),
            ExecOutcome::CopyToClipboard("42 Main St".into())
        );

        // remove → destructive row → execute deletes.
        let items = p
            .query(&ctx("remove addr"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "snippets:remove:addr");
        assert!(items[0].actions[0].destructive);
        assert_eq!(
            exec(&p, &items[0].id, "remove").await.unwrap(),
            ExecOutcome::RefreshQuery
        );
        let items = p.query(&ctx(""), CancellationToken::new()).await.unwrap();
        assert_eq!(items.len(), 1, "only the help row remains");
        assert_eq!(items[0].id, "snippets:help");

        // Copying a now-missing snippet refreshes instead of erroring.
        assert_eq!(
            exec(&p, "snippets:copy:addr", "copy").await.unwrap(),
            ExecOutcome::RefreshQuery
        );

        // Removing something unknown gets a help row, not an empty list.
        let items = p
            .query(&ctx("remove nope"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "snippets:help");
    }

    #[tokio::test]
    async fn fuzzy_matches_names_and_text() {
        let dir = tempfile::tempdir().unwrap();
        let p = SnippetsProvider::new(Some(store_in(&dir)));
        let store = p.store.as_ref().unwrap();
        store.add_snippet("addr", "42 Main St").unwrap();
        store.add_snippet("sig", "Best regards, John").unwrap();
        store.add_snippet("regards", "something else").unwrap();

        // Text-only match.
        let items = p
            .query(&ctx("main"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "snippets:copy:addr");
        assert_eq!(items[0].actions[0].id, "copy");

        // Name-only match ("addr" is no subsequence of any snippet text).
        let items = p
            .query(&ctx("addr"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "snippets:copy:addr");

        // A name match outranks a text match for the same needle.
        let items = p
            .query(&ctx("regards"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "snippets:copy:regards");
        assert_eq!(items[1].id, "snippets:copy:sig");
        assert!(items[0].score > items[1].score);

        // No match → no rows (no noise).
        let items = p
            .query(&ctx("zzz"), CancellationToken::new())
            .await
            .unwrap();
        assert!(items.is_empty());
    }

    #[tokio::test]
    async fn storeless_provider_helps_and_refuses_to_execute() {
        let p = SnippetsProvider::new(None);
        for term in ["", "list", "add addr 42 Main St", "remove addr", "main"] {
            let items = p.query(&ctx(term), CancellationToken::new()).await.unwrap();
            assert_eq!(items.len(), 1, "one help row for {term:?}");
            assert_eq!(items[0].id, "snippets:help");
            assert_eq!(items[0].actions[0].id, "noop");
        }

        // The help row itself is inert but fine to "execute".
        assert_eq!(
            exec(&p, "snippets:help", "noop").await.unwrap(),
            ExecOutcome::KeepOpen
        );

        // Anything touching the store is unavailable.
        for id in [
            "snippets:copy:addr",
            "snippets:save:addr:42 Main St",
            "snippets:remove:addr",
        ] {
            let err = exec(&p, id, "copy").await.unwrap_err();
            assert!(
                matches!(err, ProviderError::Unavailable(_)),
                "expected Unavailable for {id:?}, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn hostile_ids_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = SnippetsProvider::new(Some(store_in(&dir)));

        for (id, action) in [
            ("snippets:save:Bad Name:x", "save"),
            ("snippets:save:add:x", "save"),  // reserved word as name
            ("snippets:save:noname", "save"), // no name/text separator
            ("snippets:save:name:", "save"),  // empty text
            ("snippets:copy:", "copy"),       // empty name
            ("snippets:copy:UPPER", "copy"),
            ("snippets:remove:Bad", "remove"),
            ("snippets:bogus", "copy"),
            ("notsnippets:copy:addr", "copy"),
        ] {
            assert!(
                exec(&p, id, action).await.is_err(),
                "{id:?} should be rejected"
            );
        }
        assert!(
            p.store.as_ref().unwrap().list_snippets().is_empty(),
            "hostile ids must not write to the store"
        );
    }
}
