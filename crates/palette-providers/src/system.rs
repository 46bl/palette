//! System commands provider: lock, power actions, logout, screenshots and
//! Night Light, backed by the typed DBus/Spectacle wrappers in
//! `palette_platform::system`.
//!
//! Only fires on non-empty unprefixed queries — the default (empty) view is
//! never spammed with power actions. Execute paths that hit DBus are not
//! unit-tested (they are one-line delegations to `palette-platform`, and
//! actually suspending/rebooting the live session from a test is absurd);
//! the pure [`command_table`] and the query/dispatch plumbing are.

use async_trait::async_trait;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use palette_core::fuzzy::fuzzy_score;
use palette_core::{
    Action, ExecOutcome, ExecuteRequest, IconHint, Prefix, Provider, ProviderError, QueryContext,
    ResultItem,
};
use palette_platform::system::{self, ScreenshotMode};

/// Alias matches count slightly below an equally good title match.
const ALIAS_FACTOR: f32 = 0.9;

/// Delay between hiding the palette overlay and invoking Spectacle, so the
/// overlay's fade-out never ends up in the shot.
const SCREENSHOT_DELAY: std::time::Duration = std::time::Duration::from_millis(400);

/// One static system command.
#[derive(Clone, Copy, Debug)]
pub struct SystemCommand {
    /// Provider-local id; item ids are `"system:<id>"`.
    pub id: &'static str,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub aliases: &'static [&'static str],
    /// Freedesktop icon-theme name.
    pub icon: &'static str,
    /// Destructive commands get a destructive default action, which makes
    /// the existing UI confirmation row fire before execution.
    pub destructive: bool,
}

/// The full static command table, including Hibernate — availability
/// filtering (logind `CanHibernate`) happens at query time, not here, so
/// this stays pure and unit-testable.
pub fn command_table() -> &'static [SystemCommand] {
    &[
        SystemCommand {
            id: "lock",
            title: "Lock Screen",
            subtitle: "Lock the session via freedesktop ScreenSaver",
            aliases: &["lock screen"],
            icon: "system-lock-screen",
            destructive: false,
        },
        SystemCommand {
            id: "suspend",
            title: "Suspend",
            subtitle: "Suspend to RAM via logind",
            aliases: &["sleep", "zzz"],
            icon: "system-suspend",
            destructive: false,
        },
        SystemCommand {
            id: "hibernate",
            title: "Hibernate",
            subtitle: "Hibernate to disk via logind",
            aliases: &[],
            icon: "system-suspend-hibernate",
            destructive: false,
        },
        SystemCommand {
            id: "reboot",
            title: "Restart",
            subtitle: "Restart the computer via logind",
            aliases: &["reboot", "restart"],
            icon: "system-reboot",
            destructive: true,
        },
        SystemCommand {
            id: "poweroff",
            title: "Shut Down",
            subtitle: "Power off the computer via logind",
            aliases: &["shutdown", "power off", "poweroff"],
            icon: "system-shutdown",
            destructive: true,
        },
        SystemCommand {
            id: "logout",
            title: "Log Out",
            subtitle: "End the Plasma session",
            aliases: &["logout", "log off"],
            icon: "system-log-out",
            destructive: true,
        },
        SystemCommand {
            id: "screenshot-region",
            title: "Screenshot — Region",
            subtitle: "Capture a screen region with Spectacle",
            aliases: &["screenshot region", "snip area"],
            icon: "accessories-screenshot",
            destructive: false,
        },
        SystemCommand {
            id: "screenshot-window",
            title: "Screenshot — Active Window",
            subtitle: "Capture the active window with Spectacle",
            aliases: &[],
            icon: "accessories-screenshot",
            destructive: false,
        },
        SystemCommand {
            id: "screenshot-full",
            title: "Screenshot — Full Screen",
            subtitle: "Capture all screens with Spectacle",
            aliases: &[],
            icon: "accessories-screenshot",
            destructive: false,
        },
        SystemCommand {
            id: "nightlight",
            title: "Toggle Night Light",
            subtitle: "Inhibit or resume KWin Night Light",
            aliases: &["night light", "redshift"],
            icon: "redshift-status-on",
            destructive: false,
        },
    ]
}

/// Best fuzzy score of `term` against a command's title and aliases.
fn score_command(cmd: &SystemCommand, term: &str) -> Option<f32> {
    let mut best = fuzzy_score(term, cmd.title);
    for alias in cmd.aliases {
        if let Some(s) = fuzzy_score(term, alias) {
            let weighted = s * ALIAS_FACTOR;
            if best.is_none_or(|b| weighted > b) {
                best = Some(weighted);
            }
        }
    }
    best
}

fn to_result(cmd: &SystemCommand, score: f32) -> ResultItem {
    let action = if cmd.destructive {
        // The destructive flag is what makes the existing UI confirm row
        // fire on Enter — reboot/poweroff/logout never run on a stray
        // keystroke.
        Action::destructive("run", cmd.title)
    } else {
        Action::new("run", cmd.title)
    };
    ResultItem {
        id: format!("system:{}", cmd.id),
        title: cmd.title.to_string(),
        subtitle: Some(cmd.subtitle.to_string()),
        score,
        provider_id: "system".into(),
        icon: Some(IconHint::Named(cmd.icon.to_string())),
        actions: vec![action],
    }
}

pub struct SystemProvider {
    /// Lazily probed logind `CanHibernate`, cached for the process lifetime.
    hibernate_available: OnceCell<bool>,
}

impl SystemProvider {
    pub fn new() -> Self {
        Self {
            hibernate_available: OnceCell::new(),
        }
    }

    /// Test hook: pin the hibernate probe so tests never touch the system bus.
    #[doc(hidden)]
    pub fn with_hibernate_for_tests(available: bool) -> Self {
        Self {
            hibernate_available: OnceCell::from(available),
        }
    }

    /// Probe logind's `CanHibernate` exactly once and cache the answer.
    /// Called only when the Hibernate entry actually matched a query, so
    /// tests (and most real queries) never touch the bus.
    async fn hibernate_available(&self) -> bool {
        *self
            .hibernate_available
            .get_or_init(system::can_hibernate)
            .await
    }
}

impl Default for SystemProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Provider for SystemProvider {
    fn id(&self) -> &'static str {
        "system"
    }

    fn prefixes(&self) -> &'static [Prefix] {
        &[]
    }

    /// No prefixes, participates in every unprefixed query (also the trait
    /// default for a prefix-less provider — spelled out here because it is
    /// part of this provider's contract).
    fn runs_unprefixed(&self) -> bool {
        true
    }

    fn weight(&self, _prefix: Option<Prefix>) -> f32 {
        1.0
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        _cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        // Empty term → nothing: power actions must never clutter the
        // default view.
        if ctx.term.is_empty() {
            return Ok(Vec::new());
        }
        let mut scored: Vec<(f32, &SystemCommand)> = Vec::new();
        for cmd in command_table() {
            let Some(score) = score_command(cmd, &ctx.term) else {
                continue;
            };
            if cmd.id == "hibernate" && !self.hibernate_available().await {
                continue;
            }
            scored.push((score, cmd));
        }
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        Ok(scored
            .into_iter()
            .take(ctx.max_results)
            .map(|(score, cmd)| to_result(cmd, score))
            .collect())
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        if req.action_id != "run" {
            return Err(ProviderError::UnknownItem(req.action_id.clone()));
        }
        let command_id = req
            .item_id
            .strip_prefix("system:")
            .ok_or_else(|| ProviderError::UnknownItem(req.item_id.clone()))?;
        let screenshot_mode = match command_id {
            "lock" => return finish(system::lock().await),
            "suspend" => return finish(system::suspend().await),
            "hibernate" => return finish(system::hibernate().await),
            "reboot" => return finish(system::reboot().await),
            "poweroff" => return finish(system::power_off().await),
            "logout" => return finish(system::logout().await),
            "nightlight" => return finish(system::night_light_toggle().await),
            "screenshot-region" => ScreenshotMode::Region,
            "screenshot-window" => ScreenshotMode::ActiveWindow,
            "screenshot-full" => ScreenshotMode::Full,
            _ => return Err(ProviderError::UnknownItem(req.item_id.clone())),
        };
        // Ordering matters: `ExecOutcome` is only delivered after `execute`
        // returns, so sleeping inline would keep the overlay visible right
        // up to the capture. Instead return `HideWindow` immediately and
        // fire Spectacle from a detached task after a delay — the overlay
        // is gone well before the shot. Spawn failures (e.g. spectacle not
        // installed) happen after the palette hid and are only logged.
        tokio::spawn(async move {
            tokio::time::sleep(SCREENSHOT_DELAY).await;
            if let Err(err) = system::screenshot(screenshot_mode) {
                tracing::warn!(%err, "screenshot failed");
            }
        });
        Ok(ExecOutcome::HideWindow)
    }
}

/// Map a platform-call result onto the provider contract.
fn finish(result: Result<(), String>) -> Result<ExecOutcome, ProviderError> {
    result
        .map(|()| ExecOutcome::HideWindow)
        .map_err(ProviderError::Exec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(term: &str) -> QueryContext {
        QueryContext {
            query_id: 1,
            raw: term.into(),
            term: term.into(),
            prefix: None,
            max_results: 16,
        }
    }

    async fn titles_for(provider: &SystemProvider, term: &str) -> Vec<String> {
        provider
            .query(&ctx(term), CancellationToken::new())
            .await
            .unwrap()
            .into_iter()
            .map(|item| item.title)
            .collect()
    }

    #[tokio::test]
    async fn aliases_find_their_commands() {
        let provider = SystemProvider::with_hibernate_for_tests(false);
        assert!(
            titles_for(&provider, "sleep")
                .await
                .contains(&"Suspend".to_string())
        );
        assert!(
            titles_for(&provider, "shutdown")
                .await
                .contains(&"Shut Down".to_string())
        );
        assert!(
            titles_for(&provider, "lock")
                .await
                .contains(&"Lock Screen".to_string())
        );
        assert!(
            titles_for(&provider, "redshift")
                .await
                .contains(&"Toggle Night Light".to_string())
        );
    }

    #[tokio::test]
    async fn empty_term_returns_nothing() {
        let provider = SystemProvider::with_hibernate_for_tests(true);
        let items = provider
            .query(&ctx(""), CancellationToken::new())
            .await
            .unwrap();
        assert!(items.is_empty(), "empty term must never surface commands");
    }

    #[tokio::test]
    async fn hibernate_listed_only_when_available() {
        let without = SystemProvider::with_hibernate_for_tests(false);
        assert!(titles_for(&without, "hibernate").await.is_empty());

        let with = SystemProvider::with_hibernate_for_tests(true);
        assert!(
            titles_for(&with, "hibernate")
                .await
                .contains(&"Hibernate".to_string())
        );
    }

    #[test]
    fn destructive_flags_exactly_on_session_enders() {
        let destructive: Vec<&str> = command_table()
            .iter()
            .filter(|cmd| cmd.destructive)
            .map(|cmd| cmd.id)
            .collect();
        assert_eq!(destructive, ["reboot", "poweroff", "logout"]);
    }

    #[tokio::test]
    async fn destructive_flag_lands_on_the_default_action() {
        let provider = SystemProvider::with_hibernate_for_tests(false);
        let items = provider
            .query(&ctx("restart"), CancellationToken::new())
            .await
            .unwrap();
        let restart = items.iter().find(|item| item.title == "Restart").unwrap();
        assert!(restart.actions[0].destructive);
        assert_eq!(restart.provider_id, "system");
        assert_eq!(restart.id, "system:reboot");
    }

    #[test]
    fn command_ids_are_unique() {
        let mut ids: Vec<&str> = command_table().iter().map(|cmd| cmd.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), command_table().len());
    }

    #[tokio::test]
    async fn unknown_item_and_action_are_rejected() {
        let provider = SystemProvider::with_hibernate_for_tests(false);
        let unknown_action = provider
            .execute(&ExecuteRequest {
                item_id: "system:lock".into(),
                action_id: "frobnicate".into(),
                provider_id: "system".into(),
                query_id: 1,
            })
            .await;
        assert!(matches!(unknown_action, Err(ProviderError::UnknownItem(_))));

        let unknown_item = provider
            .execute(&ExecuteRequest {
                item_id: "system:warp-core-eject".into(),
                action_id: "run".into(),
                provider_id: "system".into(),
                query_id: 1,
            })
            .await;
        assert!(matches!(unknown_item, Err(ProviderError::UnknownItem(_))));

        let foreign_item = provider
            .execute(&ExecuteRequest {
                item_id: "apps:firefox".into(),
                action_id: "run".into(),
                provider_id: "system".into(),
                query_id: 1,
            })
            .await;
        assert!(matches!(foreign_item, Err(ProviderError::UnknownItem(_))));
    }
}
