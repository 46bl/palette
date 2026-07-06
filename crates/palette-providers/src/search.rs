//! Web-search provider: keyword-routed search engines ("bangs") with
//! user-defined additions.
//!
//! ```text
//! ? best nixos hyprland flakes      → default engine (DuckDuckGo unless
//!                                     the user defined `default`)
//! g rust borrow checker             → Google
//! gh hyprland dotfiles              → GitHub
//! yt nixos tutorial                 → YouTube
//! maps coffee                       → Google Maps
//! search add nixos https://search.nixos.org/packages?query={query}
//! nixos firefox                     → the engine defined above
//! search                            → list engines (remove via actions)
//! ```
//!
//! Routing note: this provider deliberately runs *unprefixed* and matches
//! the first token against its own engine table — the same pattern the
//! windows provider uses for its argument grammar. The core `Prefix` enum
//! stays a small closed set; dynamic user keywords live entirely here.
//!
//! Safety: the query is percent-encoded before substitution into the URL
//! template, templates must be http(s) and contain `{query}`, keywords are
//! charset-restricted and may not shadow the core grammar, and opening the
//! URL goes through an injected opener (gio on the app side) — never a
//! shell.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use palette_core::prefix::is_reserved_keyword;
use palette_core::{
    Action, ExecOutcome, ExecuteRequest, IconHint, Prefix, Provider, ProviderError, QueryContext,
    ResultItem,
};

use crate::store::UsageStore;

/// Injected by the application layer; opens a URL in the default browser.
pub type UrlOpener = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Fallback for `?` when the user has not defined a `default` engine.
const DEFAULT_TEMPLATE: &str = "https://duckduckgo.com/?q={query}";

const BUILTINS: &[(&str, &str, &str)] = &[
    ("g", "Google", "https://www.google.com/search?q={query}"),
    ("gh", "GitHub", "https://github.com/search?q={query}"),
    (
        "yt",
        "YouTube",
        "https://www.youtube.com/results?search_query={query}",
    ),
    (
        "maps",
        "Google Maps",
        "https://www.google.com/maps/search/{query}",
    ),
];

/// The management keyword and `?` are reserved in addition to the core
/// grammar keywords.
const LOCAL_RESERVED: &[&str] = &["search", "default"];

pub struct SearchProvider {
    store: Option<UsageStore>,
    opener: UrlOpener,
}

#[derive(Clone, Debug, PartialEq)]
struct Engine {
    keyword: String,
    display: String,
    template: String,
}

#[derive(Debug, PartialEq)]
enum Intent {
    /// First token resolved to an engine and a non-empty query follows.
    Query {
        keyword: String,
        query: String,
    },
    List,
    Add {
        keyword: String,
        template: String,
    },
    Remove {
        keyword: String,
    },
    /// `search add`/`remove` with problems worth explaining inline.
    ManageError(String),
    None,
}

impl SearchProvider {
    pub fn new(store: Option<UsageStore>, opener: UrlOpener) -> Self {
        Self { store, opener }
    }

    /// Built-ins overlaid with user-defined engines (user wins on clashes,
    /// so `search add g …` can retarget Google if someone insists).
    fn engines(&self) -> HashMap<String, Engine> {
        let mut map: HashMap<String, Engine> = BUILTINS
            .iter()
            .map(|(kw, display, template)| {
                (
                    (*kw).to_string(),
                    Engine {
                        keyword: (*kw).to_string(),
                        display: (*display).to_string(),
                        template: (*template).to_string(),
                    },
                )
            })
            .collect();
        if let Some(store) = &self.store {
            for (keyword, template) in store.search_engines() {
                map.insert(
                    keyword.clone(),
                    Engine {
                        display: keyword.clone(),
                        keyword,
                        template,
                    },
                );
            }
        }
        map
    }

    fn default_engine(&self, engines: &HashMap<String, Engine>) -> Engine {
        engines.get("default").cloned().unwrap_or(Engine {
            keyword: "default".into(),
            display: "DuckDuckGo".into(),
            template: DEFAULT_TEMPLATE.into(),
        })
    }

    fn parse(&self, term: &str, engines: &HashMap<String, Engine>) -> Intent {
        let term = term.trim();
        if term.is_empty() {
            return Intent::None;
        }

        // `?` binds with or without a following space: "? q" and "?q".
        if let Some(rest) = term.strip_prefix('?') {
            let query = rest.trim();
            return if query.is_empty() {
                Intent::None
            } else {
                Intent::Query {
                    keyword: "?".into(),
                    query: query.to_string(),
                }
            };
        }

        let (token, rest) = match term.find(char::is_whitespace) {
            Some(at) => (&term[..at], term[at..].trim_start()),
            None => (term, ""),
        };
        let token_lower = token.to_lowercase();

        if token_lower == "search" {
            return parse_manage(rest);
        }
        if !rest.is_empty() && engines.contains_key(&token_lower) {
            return Intent::Query {
                keyword: token_lower,
                query: rest.to_string(),
            };
        }
        Intent::None
    }
}

fn parse_manage(rest: &str) -> Intent {
    let mut words = rest.split_whitespace();
    match words.next() {
        None | Some("list") => Intent::List,
        Some("add") => {
            let Some(keyword) = words.next() else {
                return Intent::ManageError(
                    "usage: search add <keyword> <https://…{query}…>".into(),
                );
            };
            let Some(template) = words.next() else {
                return Intent::ManageError(format!(
                    "missing URL template for '{keyword}' (must contain {{query}})"
                ));
            };
            if words.next().is_some() {
                return Intent::ManageError("URL template must not contain spaces".into());
            }
            let keyword = keyword.to_lowercase();
            if let Err(reason) = validate_keyword(&keyword) {
                return Intent::ManageError(reason);
            }
            if let Err(reason) = validate_template(template) {
                return Intent::ManageError(reason);
            }
            Intent::Add {
                keyword,
                template: template.to_string(),
            }
        }
        Some("remove") | Some("rm") => match words.next() {
            Some(keyword) => Intent::Remove {
                keyword: keyword.to_lowercase(),
            },
            None => Intent::ManageError("usage: search remove <keyword>".into()),
        },
        Some(other) => Intent::ManageError(format!(
            "unknown subcommand '{other}' (try: search add/remove/list)"
        )),
    }
}

fn validate_keyword(keyword: &str) -> Result<(), String> {
    if keyword.is_empty() || keyword.len() > 16 {
        return Err("keyword must be 1–16 characters".into());
    }
    if !keyword
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        || !keyword
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("keyword must be alphanumeric (plus - and _)".into());
    }
    if is_reserved_keyword(keyword) || LOCAL_RESERVED.contains(&keyword) && keyword != "default" {
        return Err(format!("'{keyword}' is reserved by the palette grammar"));
    }
    Ok(())
}

fn validate_template(template: &str) -> Result<(), String> {
    if !(template.starts_with("https://") || template.starts_with("http://")) {
        return Err("template must start with http:// or https://".into());
    }
    if !template.contains("{query}") {
        return Err("template must contain the {query} placeholder".into());
    }
    if template.len() > 2048 {
        return Err("template is too long".into());
    }
    Ok(())
}

/// RFC 3986 percent-encoding: everything but unreserved characters.
fn encode_query(query: &str) -> String {
    let mut out = String::with_capacity(query.len() * 3);
    for byte in query.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn build_url(template: &str, query: &str) -> String {
    template.replace("{query}", &encode_query(query))
}

fn open_row(engine: &Engine, query: &str) -> ResultItem {
    let url = build_url(&engine.template, query);
    ResultItem {
        id: format!("search:open:{url}"),
        title: query.to_string(),
        subtitle: Some(format!("Search {} — Enter opens browser", engine.display)),
        score: 1.0,
        provider_id: "search".into(),
        icon: Some(IconHint::Named("internet-web-browser".into())),
        actions: vec![
            Action::new("open", "Open in browser"),
            Action::new("copy-url", "Copy URL"),
        ],
    }
}

#[async_trait]
impl Provider for SearchProvider {
    fn id(&self) -> &'static str {
        "search"
    }

    fn prefixes(&self) -> &'static [Prefix] {
        &[]
    }

    fn runs_unprefixed(&self) -> bool {
        true
    }

    /// Slightly above apps so an explicit engine token wins the top slot;
    /// invisible otherwise (no token match → no results at all).
    fn weight(&self, _prefix: Option<Prefix>) -> f32 {
        1.1
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        _cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        let engines = self.engines();
        let items = match self.parse(&ctx.term, &engines) {
            Intent::None => Vec::new(),
            Intent::Query { keyword, query } => {
                let engine = if keyword == "?" {
                    self.default_engine(&engines)
                } else {
                    match engines.get(&keyword) {
                        Some(engine) => engine.clone(),
                        None => return Ok(Vec::new()),
                    }
                };
                vec![open_row(&engine, &query)]
            }
            Intent::List => {
                let mut rows: Vec<ResultItem> = engines
                    .values()
                    .map(|engine| ResultItem {
                        id: format!("search:engine:{}", engine.keyword),
                        title: format!("{} — {}", engine.keyword, engine.display),
                        subtitle: Some(engine.template.clone()),
                        score: 1.0,
                        provider_id: "search".into(),
                        icon: Some(IconHint::Named("edit-find".into())),
                        actions: vec![
                            Action::new("copy-template", "Copy URL template"),
                            Action::destructive("remove", "Remove engine"),
                        ],
                    })
                    .collect();
                rows.sort_by(|a, b| a.title.cmp(&b.title));
                rows.push(ResultItem {
                    id: "search:help".into(),
                    title: "search add <keyword> <url>".into(),
                    subtitle: Some("Add a custom engine; URL must contain {query}".into()),
                    score: 0.1,
                    provider_id: "search".into(),
                    icon: Some(IconHint::Named("list-add".into())),
                    actions: vec![Action::new("noop", "Dismiss")],
                });
                rows
            }
            Intent::Add { keyword, template } => vec![ResultItem {
                id: format!("search:add:{keyword}:{template}"),
                title: format!("Add search engine '{keyword}'"),
                subtitle: Some(template.clone()),
                score: 1.0,
                provider_id: "search".into(),
                icon: Some(IconHint::Named("list-add".into())),
                actions: vec![Action::new("add", "Save engine")],
            }],
            Intent::Remove { keyword } => {
                if engines.contains_key(&keyword) {
                    vec![ResultItem {
                        id: format!("search:remove:{keyword}"),
                        title: format!("Remove search engine '{keyword}'"),
                        subtitle: engines.get(&keyword).map(|e| e.template.clone()),
                        score: 1.0,
                        provider_id: "search".into(),
                        icon: Some(IconHint::Named("list-remove".into())),
                        actions: vec![Action::destructive("remove", "Remove engine")],
                    }]
                } else {
                    vec![help_row(format!("no engine named '{keyword}'"))]
                }
            }
            Intent::ManageError(message) => vec![help_row(message)],
        };
        Ok(items)
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        let rest = req
            .item_id
            .strip_prefix("search:")
            .ok_or_else(|| ProviderError::UnknownItem(req.item_id.clone()))?;

        if rest == "help" {
            return Ok(ExecOutcome::KeepOpen);
        }

        if let Some(url) = rest.strip_prefix("open:") {
            // The id round-trips through the UI: re-validate before use.
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return Err(ProviderError::UnknownItem(req.item_id.clone()));
            }
            return match req.action_id.as_str() {
                "open" => {
                    (self.opener)(url).map_err(ProviderError::Exec)?;
                    Ok(ExecOutcome::HideWindow)
                }
                "copy-url" => Ok(ExecOutcome::CopyToClipboard(url.to_string())),
                other => Err(ProviderError::UnknownItem(other.to_string())),
            };
        }

        let store = || {
            self.store
                .as_ref()
                .ok_or_else(|| ProviderError::Unavailable("usage store unavailable".into()))
        };

        if let Some(spec) = rest.strip_prefix("add:") {
            let (keyword, template) = spec
                .split_once(':')
                .ok_or_else(|| ProviderError::UnknownItem(req.item_id.clone()))?;
            // Defense in depth: the id came back through the UI.
            validate_keyword(keyword).map_err(ProviderError::Exec)?;
            validate_template(template).map_err(ProviderError::Exec)?;
            store()?
                .add_search_engine(keyword, template)
                .map_err(ProviderError::Exec)?;
            tracing::info!(keyword, template, "search engine added");
            return Ok(ExecOutcome::HideWindow);
        }

        if let Some(keyword) = rest.strip_prefix("remove:") {
            if store()?.remove_search_engine(keyword) {
                tracing::info!(keyword, "search engine removed");
            }
            return Ok(ExecOutcome::RefreshQuery);
        }

        if let Some(keyword) = rest.strip_prefix("engine:") {
            return match req.action_id.as_str() {
                "copy-template" => {
                    let engines = self.engines();
                    let template = engines
                        .get(keyword)
                        .map(|e| e.template.clone())
                        .ok_or_else(|| ProviderError::UnknownItem(keyword.to_string()))?;
                    Ok(ExecOutcome::CopyToClipboard(template))
                }
                "remove" => {
                    if store()?.remove_search_engine(keyword) {
                        Ok(ExecOutcome::RefreshQuery)
                    } else {
                        Err(ProviderError::Exec(format!(
                            "'{keyword}' is a built-in engine and cannot be removed"
                        )))
                    }
                }
                other => Err(ProviderError::UnknownItem(other.to_string())),
            };
        }

        Err(ProviderError::UnknownItem(req.item_id.clone()))
    }
}

fn help_row(message: String) -> ResultItem {
    ResultItem {
        id: "search:help".into(),
        title: message,
        subtitle: Some("search add <keyword> <https://…{query}…>".into()),
        score: 1.0,
        provider_id: "search".into(),
        icon: Some(IconHint::Named("dialog-information".into())),
        actions: vec![Action::new("noop", "Dismiss")],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider_with(
        store: Option<UsageStore>,
    ) -> (SearchProvider, Arc<std::sync::Mutex<Vec<String>>>) {
        let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = opened.clone();
        let provider = SearchProvider::new(
            store,
            Arc::new(move |url: &str| {
                sink.lock().unwrap().push(url.to_string());
                Ok(())
            }),
        );
        (provider, opened)
    }

    fn ctx(term: &str) -> QueryContext {
        QueryContext {
            query_id: 1,
            raw: term.into(),
            term: term.into(),
            prefix: None,
            max_results: 32,
        }
    }

    fn store_in(dir: &tempfile::TempDir) -> UsageStore {
        UsageStore::open(&dir.path().join("t.db")).unwrap()
    }

    #[test]
    fn encoding_is_conservative() {
        assert_eq!(
            encode_query("rust borrow checker"),
            "rust%20borrow%20checker"
        );
        assert_eq!(encode_query("a&b=c/d?e"), "a%26b%3Dc%2Fd%3Fe");
        assert_eq!(encode_query("naïve"), "na%C3%AFve");
        assert_eq!(encode_query("safe-._~AZ09"), "safe-._~AZ09");
    }

    #[test]
    fn url_building() {
        assert_eq!(
            build_url(
                "https://www.google.com/search?q={query}",
                "rust borrow checker"
            ),
            "https://www.google.com/search?q=rust%20borrow%20checker"
        );
    }

    #[test]
    fn parse_routes_builtins_and_question_mark() {
        let (p, _) = provider_with(None);
        let engines = p.engines();
        assert_eq!(
            p.parse("g rust borrow checker", &engines),
            Intent::Query {
                keyword: "g".into(),
                query: "rust borrow checker".into()
            }
        );
        assert_eq!(
            p.parse("? best nixos hyprland flakes", &engines),
            Intent::Query {
                keyword: "?".into(),
                query: "best nixos hyprland flakes".into()
            }
        );
        assert_eq!(
            p.parse("?glued query", &engines),
            Intent::Query {
                keyword: "?".into(),
                query: "glued query".into()
            }
        );
        // Bare tokens and non-engine tokens stay silent (no noise in
        // ordinary app searches).
        assert_eq!(p.parse("g", &engines), Intent::None);
        assert_eq!(p.parse("?", &engines), Intent::None);
        assert_eq!(p.parse("firefox", &engines), Intent::None);
        assert_eq!(p.parse("ghx something", &engines), Intent::None);
    }

    #[test]
    fn parse_manage_commands() {
        let (p, _) = provider_with(None);
        let engines = p.engines();
        assert_eq!(p.parse("search", &engines), Intent::List);
        assert_eq!(p.parse("search list", &engines), Intent::List);
        assert_eq!(
            p.parse(
                "search add nixos https://search.nixos.org/packages?query={query}",
                &engines
            ),
            Intent::Add {
                keyword: "nixos".into(),
                template: "https://search.nixos.org/packages?query={query}".into()
            }
        );
        assert_eq!(
            p.parse("search remove nixos", &engines),
            Intent::Remove {
                keyword: "nixos".into()
            }
        );
        // Reserved keywords and broken templates are refused with reasons.
        assert!(matches!(
            p.parse("search add kill https://x.y/{query}", &engines),
            Intent::ManageError(_)
        ));
        assert!(matches!(
            p.parse("search add nixos ftp://x.y/{query}", &engines),
            Intent::ManageError(_)
        ));
        assert!(matches!(
            p.parse("search add nixos https://x.y/no-placeholder", &engines),
            Intent::ManageError(_)
        ));
        assert!(matches!(
            p.parse("search add", &engines),
            Intent::ManageError(_)
        ));
        assert!(matches!(
            p.parse("search add x;rm https://x.y/{query}", &engines),
            Intent::ManageError(_)
        ));
    }

    #[tokio::test]
    async fn query_produces_single_open_row() {
        let (p, _) = provider_with(None);
        let items = p
            .query(&ctx("gh hyprland dotfiles"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "hyprland dotfiles");
        assert_eq!(
            items[0].id,
            "search:open:https://github.com/search?q=hyprland%20dotfiles"
        );
        assert_eq!(items[0].actions[0].id, "open");
    }

    #[tokio::test]
    async fn open_executes_via_injected_opener_and_rejects_bad_urls() {
        let (p, opened) = provider_with(None);
        let outcome = p
            .execute(&ExecuteRequest {
                item_id: "search:open:https://duckduckgo.com/?q=x".into(),
                action_id: "open".into(),
                provider_id: "search".into(),
                query_id: 1,
            })
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::HideWindow);
        assert_eq!(
            opened.lock().unwrap().as_slice(),
            ["https://duckduckgo.com/?q=x"]
        );

        // A tampered id must not reach the opener.
        let bad = p
            .execute(&ExecuteRequest {
                item_id: "search:open:file:///etc/passwd".into(),
                action_id: "open".into(),
                provider_id: "search".into(),
                query_id: 1,
            })
            .await;
        assert!(bad.is_err());
        assert_eq!(opened.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn add_persists_and_custom_engine_routes() {
        let dir = tempfile::tempdir().unwrap();
        let (p, _) = provider_with(Some(store_in(&dir)));

        // `search add` → row → execute add action.
        let items = p
            .query(
                &ctx("search add nixos https://search.nixos.org/packages?query={query}"),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        let outcome = p
            .execute(&ExecuteRequest {
                item_id: items[0].id.clone(),
                action_id: "add".into(),
                provider_id: "search".into(),
                query_id: 1,
            })
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::HideWindow);

        // The new keyword now routes queries.
        let items = p
            .query(&ctx("nixos firefox"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].id,
            "search:open:https://search.nixos.org/packages?query=firefox"
        );

        // And can be removed again; builtin removal is refused.
        let outcome = p
            .execute(&ExecuteRequest {
                item_id: "search:remove:nixos".into(),
                action_id: "remove".into(),
                provider_id: "search".into(),
                query_id: 1,
            })
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::RefreshQuery);
        let items = p
            .query(&ctx("nixos firefox"), CancellationToken::new())
            .await
            .unwrap();
        assert!(items.is_empty());

        let builtin = p
            .execute(&ExecuteRequest {
                item_id: "search:engine:g".into(),
                action_id: "remove".into(),
                provider_id: "search".into(),
                query_id: 1,
            })
            .await;
        assert!(builtin.is_err(), "builtins cannot be removed");
    }

    #[tokio::test]
    async fn user_default_engine_overrides_question_mark() {
        let dir = tempfile::tempdir().unwrap();
        let (p, _) = provider_with(Some(store_in(&dir)));
        p.store
            .as_ref()
            .unwrap()
            .add_search_engine("default", "https://kagi.com/search?q={query}")
            .unwrap();
        let items = p
            .query(&ctx("? test"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items[0].id, "search:open:https://kagi.com/search?q=test");
    }

    #[tokio::test]
    async fn list_shows_engines_with_remove_action() {
        let (p, _) = provider_with(None);
        let items = p
            .query(&ctx("search"), CancellationToken::new())
            .await
            .unwrap();
        // 4 builtins + help row.
        assert_eq!(items.len(), 5);
        let g = items.iter().find(|i| i.id == "search:engine:g").unwrap();
        assert!(g.actions.iter().any(|a| a.id == "remove" && a.destructive));
    }
}
