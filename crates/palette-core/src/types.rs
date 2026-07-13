use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// A single entry in the palette's result list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResultItem {
    /// Stable, provider-scoped identifier, e.g. `"apps:firefox.desktop"` or
    /// `"win:6f0c1a…"`. Used for frecency attribution and execute dispatch,
    /// so it must be reproducible across queries for the same underlying thing.
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    /// Provider-local raw score. The aggregator normalizes per provider and
    /// applies provider weights; providers only need to be self-consistent.
    pub score: f32,
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<IconHint>,
    /// Available actions. Index 0 is the default action bound to Enter.
    pub actions: Vec<Action>,
}

/// How the UI should find an icon. Resolution (icon theme lookup, file
/// loading, caching) happens UI-side; providers only hint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum IconHint {
    /// Freedesktop icon-theme name, e.g. `"firefox"`.
    Named(String),
    /// Absolute path to an image file.
    Path(PathBuf),
}

/// Modifier held while pressing Enter. Providers may bind one action per
/// modifier (e.g. files: Ctrl+Enter reveals, Alt+Enter copies the path);
/// unbound modifiers fall back to the default action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnterModifier {
    Ctrl,
    Alt,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Action {
    /// Provider-scoped action identifier, e.g. `"launch"`, `"sigterm"`.
    pub id: String,
    /// Human label, e.g. `"Open"`, `"Terminate (SIGTERM)"`.
    pub label: String,
    /// Destructive actions require an explicit confirmation step in the UI
    /// unless the query used an explicitly destructive prefix (e.g. `kill `).
    #[serde(default)]
    pub destructive: bool,
    /// Bind this action to a modified Enter press.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enter_modifier: Option<EnterModifier>,
}

impl Action {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            destructive: false,
            enter_modifier: None,
        }
    }

    pub fn destructive(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            destructive: true,
            enter_modifier: None,
        }
    }

    /// Builder: bind to Ctrl+Enter / Alt+Enter.
    pub fn on_modifier(mut self, modifier: EnterModifier) -> Self {
        self.enter_modifier = Some(modifier);
        self
    }
}

/// Recognized command prefixes. Parsing is deterministic (see [`crate::prefix`]);
/// there is intentionally no natural-language handling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Prefix {
    /// `= <expression>`
    Calc,
    /// `proc <query>` — inspect processes, non-destructive defaults.
    Proc,
    /// `kill <query>` — explicitly destructive process actions.
    Kill,
    /// `win <query>` — window list/actions.
    Win,
    /// `focus <query>`
    Focus,
    /// `move <query> <monitor|x y>`
    Move,
    /// `center <query>`
    Center,
    /// `resize <query> <w> <h>`
    Resize,
    /// `ssh <query>`
    Ssh,
    /// `file <query>` — file search under the indexed roots.
    File,
    /// `folder <query>` — like `file`, directories only.
    Folder,
    /// `recent <query>` — recently used files (category- or name-filtered).
    Recent,
    /// `tile <query> <left|right|top|bottom|tl|tr|bl|br>`
    Tile,
    /// `fullscreen <query>` — toggle fullscreen.
    Fullscreen,
    /// `float <query>` — un-tile/un-maximize back to a floating frame.
    Float,
    /// `pin <query>` — toggle show-on-all-workspaces.
    Pin,
    /// `opacity <query> <0-100>`
    Opacity,
    /// `workspace <N>` — switch workspace; no window argument.
    Workspace,
    /// `swap <query a> <query b>` — swap two windows' frames.
    Swap,
    /// `close <query>` — close a window (explicitly destructive prefix).
    Close,
    /// `minimize <query>`
    Minimize,
    /// `layout [save|remove|list] <name>` — saved window arrangements.
    Layout,
    /// `port <N|query>` — processes listening on TCP/UDP ports.
    Port,
    /// `timer <duration> [label]` — desktop-notification timers.
    Timer,
    /// `snip [add|remove] <name> [text]` — saved text snippets.
    Snip,
    /// `clip <query>` — search and restore clipboard history.
    Clip,
}

/// One parsed query, as handed to every participating provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueryContext {
    /// Monotonic generation. The UI drops any results whose `query_id` is not
    /// the latest one it issued (stale-result rejection).
    pub query_id: u64,
    /// Full input text as typed.
    pub raw: String,
    /// Input with the recognized prefix stripped and trimmed.
    pub term: String,
    pub prefix: Option<Prefix>,
    /// Soft cap on results a provider should return for one query.
    pub max_results: usize,
}

/// A request to run one action of one previously returned result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExecuteRequest {
    pub item_id: String,
    pub action_id: String,
    /// Which provider owns the item; the broker routes dispatch with this.
    pub provider_id: String,
    /// Generation the item was produced under; used for frecency attribution.
    pub query_id: u64,
}

/// What the UI should do after a successful execution.
#[derive(Clone, Debug, PartialEq)]
pub enum ExecOutcome {
    /// Hide the overlay (the common case: something was launched/focused).
    HideWindow,
    /// Keep the overlay open (e.g. a copy action mid-flow).
    KeepOpen,
    /// Put this text on the clipboard, then hide.
    CopyToClipboard(String),
    /// The underlying data changed (e.g. process died); re-run the query.
    RefreshQuery,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("provider timed out")]
    Timeout,
    #[error("query cancelled")]
    Cancelled,
    #[error("backend unavailable: {0}")]
    Unavailable(String),
    #[error("unknown item or action: {0}")]
    UnknownItem(String),
    #[error("execution failed: {0}")]
    Exec(String),
    #[error(transparent)]
    Other(#[from] Box<dyn std::error::Error + Send + Sync>),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guards the out-of-process readiness requirement: everything a provider
    /// exchanges with the broker must survive a JSON round-trip.
    #[test]
    fn result_item_serde_round_trip() {
        let item = ResultItem {
            id: "apps:firefox.desktop".into(),
            title: "Firefox".into(),
            subtitle: Some("Web Browser".into()),
            score: 42.5,
            provider_id: "apps".into(),
            icon: Some(IconHint::Named("firefox".into())),
            actions: vec![
                Action::new("launch", "Open"),
                Action::destructive("uninstall", "Uninstall"),
            ],
        };
        let json = serde_json::to_string(&item).unwrap();
        let back: ResultItem = serde_json::from_str(&json).unwrap();
        assert_eq!(item, back);
    }

    #[test]
    fn query_context_serde_round_trip() {
        let ctx = QueryContext {
            query_id: 184,
            raw: "kill spotify".into(),
            term: "spotify".into(),
            prefix: Some(Prefix::Kill),
            max_results: 32,
        };
        let json = serde_json::to_string(&ctx).unwrap();
        let back: QueryContext = serde_json::from_str(&json).unwrap();
        assert_eq!(ctx, back);

        let req = ExecuteRequest {
            item_id: "procs:9182:spotify".into(),
            action_id: "sigterm".into(),
            provider_id: "procs".into(),
            query_id: 184,
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: ExecuteRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(req, back);
    }

    #[test]
    fn destructive_defaults_to_false_when_absent() {
        let action: Action = serde_json::from_str(r#"{"id":"launch","label":"Open"}"#).unwrap();
        assert!(!action.destructive);
    }
}
