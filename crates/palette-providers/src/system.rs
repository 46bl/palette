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
            subtitle: "Lock the session",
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
            subtitle: "End the desktop session",
            aliases: &["logout", "log off"],
            icon: "system-log-out",
            destructive: true,
        },
        SystemCommand {
            id: "screenshot-region",
            title: "Screenshot — Region",
            subtitle: "Capture a selected screen region",
            aliases: &["screenshot region", "snip area"],
            icon: "accessories-screenshot",
            destructive: false,
        },
        SystemCommand {
            id: "screenshot-window",
            title: "Screenshot — Active Window",
            subtitle: "Capture the active window",
            aliases: &[],
            icon: "accessories-screenshot",
            destructive: false,
        },
        SystemCommand {
            id: "screenshot-full",
            title: "Screenshot — Full Screen",
            subtitle: "Capture all screens",
            aliases: &[],
            icon: "accessories-screenshot",
            destructive: false,
        },
        SystemCommand {
            id: "nightlight",
            title: "Toggle Night Light",
            subtitle: "Inhibit or resume the blue-light filter",
            aliases: &["night light", "redshift"],
            icon: "redshift-status-on",
            destructive: false,
        },
        // Parameterized rows. Their table entries carry a *number-less* id
        // ("system:volume" / "system:brightness") so a fuzzy match (`vol`,
        // `bright`) surfaces a discovery hint; only an explicit
        // `volume N` / `brightness N` first-token route produces a settable
        // "system:volume:N" row. Mute and DND are plain toggles.
        SystemCommand {
            id: "volume",
            title: "Set Volume",
            subtitle: "Type: volume <0-100> — set output volume",
            aliases: &["volume"],
            icon: "audio-volume-high",
            destructive: false,
        },
        SystemCommand {
            id: "brightness",
            title: "Set Brightness",
            subtitle: "Type: brightness <0-100> — set display brightness",
            aliases: &["brightness"],
            icon: "display-brightness",
            destructive: false,
        },
        SystemCommand {
            id: "mute",
            title: "Toggle Mute",
            subtitle: "Mute or unmute the default audio sink",
            aliases: &["mute", "unmute"],
            icon: "audio-volume-muted",
            destructive: false,
        },
        SystemCommand {
            id: "dnd",
            title: "Toggle Do Not Disturb",
            subtitle: "Inhibit or resume desktop notifications",
            aliases: &["dnd", "do not disturb", "donotdisturb", "silence"],
            icon: "notifications-disabled",
            destructive: false,
        },
    ]
}

/// A first-token route parsed from the query before the fuzzy table path,
/// mirroring `search.rs::parse`. The bare number-less variants and
/// out-of-range values produce a hint row instead of a settable one.
#[derive(Debug, PartialEq)]
enum SysIntent {
    /// `volume N` / `brightness N` with `N` in `0..=100`: a settable row.
    SetLevel { kind: LevelKind, pct: u8 },
    /// `volume` / `brightness` bare, or out of range: a usage hint row.
    LevelHint { kind: LevelKind },
    /// `mute` / `unmute`.
    Mute,
    /// `dnd` and its aliases.
    Dnd,
    /// Not a recognized first-token command — fall through to the fuzzy table.
    None,
}

/// Which of the two `<0-100>` controls a level intent targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LevelKind {
    Volume,
    Brightness,
}

impl LevelKind {
    fn id(self) -> &'static str {
        match self {
            Self::Volume => "volume",
            Self::Brightness => "brightness",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Self::Volume => "Volume",
            Self::Brightness => "Brightness",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Volume => "audio-volume-high",
            Self::Brightness => "display-brightness",
        }
    }
}

/// Parse the query's *first token* into a system intent, before the fuzzy
/// table path (mirrors `search.rs::parse`). Case-insensitive on the keyword;
/// the argument, if any, must be a bare integer.
fn parse_intent(term: &str) -> SysIntent {
    let term = term.trim();
    if term.is_empty() {
        return SysIntent::None;
    }
    let (token, rest) = match term.find(char::is_whitespace) {
        Some(at) => (&term[..at], term[at..].trim()),
        None => (term, ""),
    };
    let token = token.to_lowercase();

    let level_kind = match token.as_str() {
        "volume" => Some(LevelKind::Volume),
        "brightness" => Some(LevelKind::Brightness),
        _ => None,
    };
    if let Some(kind) = level_kind {
        // Bare keyword, or a non-integer / out-of-range argument → hint.
        return match rest.parse::<u8>() {
            Ok(pct) if pct <= 100 => SysIntent::SetLevel { kind, pct },
            _ => SysIntent::LevelHint { kind },
        };
    }
    match token.as_str() {
        "mute" | "unmute" => SysIntent::Mute,
        "dnd" | "donotdisturb" | "silence" => SysIntent::Dnd,
        // Multi-word alias "do not disturb": match the whole trimmed term.
        _ if term.eq_ignore_ascii_case("do not disturb") => SysIntent::Dnd,
        _ => SysIntent::None,
    }
}

/// Re-validate a level id suffix on execute: a bare integer in `0..=100`.
/// Rejects out-of-range (`"200"`) and non-numeric (`"abc"`) suffixes so a
/// tampered id that round-tripped through the UI never reaches the platform.
fn parse_level_pct(spec: &str) -> Option<u8> {
    match spec.parse::<u8>() {
        Ok(pct) if pct <= 100 => Some(pct),
        _ => None,
    }
}

/// Build the settable "Set <noun> to N%" row (id `system:<kind>:N`).
fn level_set_row(kind: LevelKind, pct: u8) -> ResultItem {
    ResultItem {
        id: format!("system:{}:{pct}", kind.id()),
        title: format!("Set {} to {pct}%", kind.noun()),
        subtitle: Some(format!("Apply {} = {pct}%", kind.noun().to_lowercase())),
        score: 1.0,
        provider_id: "system".into(),
        icon: Some(IconHint::Named(kind.icon().to_string())),
        actions: vec![Action::new("run", format!("Set {} to {pct}%", kind.noun()))],
    }
}

/// Build the usage-hint row for a bare/out-of-range level keyword (id
/// `system:<kind>`, no number). Executing it keeps the palette open.
fn level_hint_row(kind: LevelKind) -> ResultItem {
    ResultItem {
        id: format!("system:{}", kind.id()),
        title: format!("{} <0-100>", kind.id()),
        subtitle: Some(format!(
            "Type a number 0–100 to set {}",
            kind.noun().to_lowercase()
        )),
        score: 1.0,
        provider_id: "system".into(),
        icon: Some(IconHint::Named(kind.icon().to_string())),
        actions: vec![Action::new("run", "Type a number 0–100")],
    }
}

/// Look up a static command by its provider-local id. Panics if the id is
/// absent — only ever called with literals present in [`command_table`], so a
/// miss is a programming error the tests will catch.
fn table_command(id: &str) -> &'static SystemCommand {
    command_table()
        .iter()
        .find(|cmd| cmd.id == id)
        .expect("command id must exist in the static table")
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

/// Per-command availability, each lazily probed once and cached for the
/// process lifetime. A probe runs only when its command actually matches a
/// query, so most queries (and all tests, which inject the flags) touch no
/// bus or filesystem. Generalizes the original hibernate-only gate.
#[derive(Default)]
struct Availability {
    hibernate: OnceCell<bool>,
    logout: OnceCell<bool>,
    brightness: OnceCell<bool>,
    nightlight: OnceCell<bool>,
    dnd: OnceCell<bool>,
    screenshot: OnceCell<bool>,
}

pub struct SystemProvider {
    avail: Availability,
}

impl SystemProvider {
    pub fn new() -> Self {
        Self {
            avail: Availability::default(),
        }
    }

    /// Test hook: pin the hibernate probe (others default to available) so
    /// tests never touch the system bus. Retained for the existing tests.
    #[doc(hidden)]
    pub fn with_hibernate_for_tests(available: bool) -> Self {
        Self::with_availability_for_tests(available, true, true, true, true, true)
    }

    /// Test hook: pin every availability probe.
    #[doc(hidden)]
    pub fn with_availability_for_tests(
        hibernate: bool,
        logout: bool,
        brightness: bool,
        nightlight: bool,
        dnd: bool,
        screenshot: bool,
    ) -> Self {
        Self {
            avail: Availability {
                hibernate: OnceCell::from(hibernate),
                logout: OnceCell::from(logout),
                brightness: OnceCell::from(brightness),
                nightlight: OnceCell::from(nightlight),
                dnd: OnceCell::from(dnd),
                screenshot: OnceCell::from(screenshot),
            },
        }
    }

    async fn hibernate_available(&self) -> bool {
        *self
            .avail
            .hibernate
            .get_or_init(system::can_hibernate)
            .await
    }

    async fn logout_available(&self) -> bool {
        *self
            .avail
            .logout
            .get_or_init(|| async { system::logout_available() })
            .await
    }

    async fn brightness_available(&self) -> bool {
        *self
            .avail
            .brightness
            .get_or_init(|| async { system::brightness_available() })
            .await
    }

    async fn nightlight_available(&self) -> bool {
        *self
            .avail
            .nightlight
            .get_or_init(|| async { system::night_light_available() })
            .await
    }

    async fn dnd_available(&self) -> bool {
        *self.avail.dnd.get_or_init(system::dnd_available).await
    }

    async fn screenshot_available(&self) -> bool {
        *self
            .avail
            .screenshot
            .get_or_init(|| async { system::screenshot_available() })
            .await
    }

    /// Whether a static command should be offered right now. Unlisted ids
    /// are always available (lock/suspend/reboot/poweroff/volume/mute).
    /// `screenshot-window` additionally needs KDE (grim cannot pick a
    /// window), independent of the screenshot probe.
    async fn is_available(&self, id: &str) -> bool {
        match id {
            "hibernate" => self.hibernate_available().await,
            "logout" => self.logout_available().await,
            "brightness" => self.brightness_available().await,
            "nightlight" => self.nightlight_available().await,
            "dnd" => self.dnd_available().await,
            "screenshot-window" => {
                self.screenshot_available().await
                    && palette_platform::env::current() == palette_platform::env::EnvKind::Kde
            }
            "screenshot-region" | "screenshot-full" => self.screenshot_available().await,
            _ => true,
        }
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
        // Self-route on the first token before the fuzzy-table path, exactly
        // like `search.rs::parse`. A recognized command yields one dedicated
        // row and short-circuits (so `mute` shows the toggle, not a fuzzy
        // pile). `None` falls through to fuzzy matching over the table, which
        // is how `vol`/`bright`/`mute`/`dnd` partials still discover the rows.
        match parse_intent(&ctx.term) {
            SysIntent::SetLevel { kind, pct } => {
                // Brightness with no controllable device degrades to the
                // fuzzy path (so `brightness` still explains itself) rather
                // than offering a setter that would fail.
                if kind == LevelKind::Brightness && !self.brightness_available().await {
                    return Ok(vec![level_hint_row(kind)]);
                }
                return Ok(vec![level_set_row(kind, pct)]);
            }
            SysIntent::LevelHint { kind } => {
                return Ok(vec![level_hint_row(kind)]);
            }
            SysIntent::Mute => {
                let cmd = table_command("mute");
                return Ok(vec![to_result(cmd, 1.0)]);
            }
            SysIntent::Dnd => {
                if !self.dnd_available().await {
                    return Ok(Vec::new());
                }
                let cmd = table_command("dnd");
                return Ok(vec![to_result(cmd, 1.0)]);
            }
            SysIntent::None => {}
        }
        let mut scored: Vec<(f32, &SystemCommand)> = Vec::new();
        for cmd in command_table() {
            let Some(score) = score_command(cmd, &ctx.term) else {
                continue;
            };
            if !self.is_available(cmd.id).await {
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
        // Parameterized level commands: "volume:N" / "brightness:N". The id
        // round-trips through the UI, so re-validate N is a bare integer in
        // 0..=100 before touching the platform (rejects "…:200", "…:abc").
        if let Some(spec) = command_id.strip_prefix("volume:") {
            let pct = parse_level_pct(spec)
                .ok_or_else(|| ProviderError::UnknownItem(req.item_id.clone()))?;
            return finish(system::set_volume(pct));
        }
        if let Some(spec) = command_id.strip_prefix("brightness:") {
            let pct = parse_level_pct(spec)
                .ok_or_else(|| ProviderError::UnknownItem(req.item_id.clone()))?;
            return finish(system::set_brightness(pct).await);
        }
        let screenshot_mode = match command_id {
            "lock" => return finish(system::lock().await),
            "suspend" => return finish(system::suspend().await),
            "hibernate" => return finish(system::hibernate().await),
            "reboot" => return finish(system::reboot().await),
            "poweroff" => return finish(system::power_off().await),
            "logout" => return finish(system::logout().await),
            "nightlight" => return finish(system::night_light_toggle().await),
            "mute" => return finish(system::toggle_mute()),
            "dnd" => return finish(system::toggle_dnd().await),
            // Number-less level rows are usage hints, not settable actions
            // (discovered via fuzzy `vol`/`bright`). Executing keeps the
            // palette open so the user can type a number.
            "volume" | "brightness" => return Ok(ExecOutcome::KeepOpen),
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
            if let Err(err) = system::screenshot(screenshot_mode).await {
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

    #[tokio::test]
    async fn unavailable_commands_are_hidden() {
        // hibernate, logout, brightness, nightlight, dnd, screenshot all off.
        let none =
            SystemProvider::with_availability_for_tests(false, false, false, false, false, false);
        assert!(titles_for(&none, "logout").await.is_empty());
        assert!(titles_for(&none, "night light").await.is_empty());
        assert!(titles_for(&none, "screenshot").await.is_empty());
        // dnd first-token route returns nothing when unavailable.
        assert!(ids_for(&none, "dnd").await.is_empty());
        // brightness setter degrades to a hint (not a settable row).
        assert_eq!(ids_for(&none, "brightness 50").await, ["system:brightness"]);

        // Everything available: the rows come back.
        let all = SystemProvider::with_availability_for_tests(true, true, true, true, true, true);
        assert!(
            titles_for(&all, "logout")
                .await
                .contains(&"Log Out".to_string())
        );
        assert!(
            titles_for(&all, "screenshot")
                .await
                .iter()
                .any(|t| t.starts_with("Screenshot"))
        );
        assert_eq!(ids_for(&all, "dnd").await, ["system:dnd"]);
        assert_eq!(
            ids_for(&all, "brightness 50").await,
            ["system:brightness:50"]
        );
    }

    #[tokio::test]
    async fn always_available_commands_ignore_probes() {
        // lock/suspend/reboot/poweroff/volume/mute never gate off, even
        // with every probe false.
        let none =
            SystemProvider::with_availability_for_tests(false, false, false, false, false, false);
        assert!(
            titles_for(&none, "lock")
                .await
                .contains(&"Lock Screen".to_string())
        );
        assert!(
            titles_for(&none, "suspend")
                .await
                .contains(&"Suspend".to_string())
        );
        assert_eq!(ids_for(&none, "mute").await, ["system:mute"]);
        assert_eq!(ids_for(&none, "volume 40").await, ["system:volume:40"]);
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

    // ---- Parameterized volume/brightness/mute/dnd grammar ----

    async fn ids_for(provider: &SystemProvider, term: &str) -> Vec<String> {
        provider
            .query(&ctx(term), CancellationToken::new())
            .await
            .unwrap()
            .into_iter()
            .map(|item| item.id)
            .collect()
    }

    #[test]
    fn parse_intent_routes_first_token() {
        assert_eq!(
            parse_intent("volume 30"),
            SysIntent::SetLevel {
                kind: LevelKind::Volume,
                pct: 30
            }
        );
        assert_eq!(
            parse_intent("brightness 60"),
            SysIntent::SetLevel {
                kind: LevelKind::Brightness,
                pct: 60
            }
        );
        // Boundaries are inclusive.
        assert!(matches!(
            parse_intent("volume 0"),
            SysIntent::SetLevel { pct: 0, .. }
        ));
        assert!(matches!(
            parse_intent("volume 100"),
            SysIntent::SetLevel { pct: 100, .. }
        ));
        // Out of range and bare keyword both fall to a hint.
        assert_eq!(
            parse_intent("volume 200"),
            SysIntent::LevelHint {
                kind: LevelKind::Volume
            }
        );
        assert_eq!(
            parse_intent("volume"),
            SysIntent::LevelHint {
                kind: LevelKind::Volume
            }
        );
        assert_eq!(
            parse_intent("brightness abc"),
            SysIntent::LevelHint {
                kind: LevelKind::Brightness
            }
        );
        // Toggles, case-insensitive, with aliases.
        assert_eq!(parse_intent("mute"), SysIntent::Mute);
        assert_eq!(parse_intent("unmute"), SysIntent::Mute);
        assert_eq!(parse_intent("MUTE"), SysIntent::Mute);
        assert_eq!(parse_intent("dnd"), SysIntent::Dnd);
        assert_eq!(parse_intent("do not disturb"), SysIntent::Dnd);
        assert_eq!(parse_intent("donotdisturb"), SysIntent::Dnd);
        assert_eq!(parse_intent("silence"), SysIntent::Dnd);
        // Unrelated first tokens fall through to the fuzzy table.
        assert_eq!(parse_intent("firefox"), SysIntent::None);
        assert_eq!(parse_intent("lock"), SysIntent::None);
    }

    #[tokio::test]
    async fn volume_and_brightness_produce_numbered_ids() {
        let p = SystemProvider::with_hibernate_for_tests(false);
        assert_eq!(ids_for(&p, "volume 30").await, ["system:volume:30"]);
        assert_eq!(ids_for(&p, "brightness 60").await, ["system:brightness:60"]);
    }

    #[tokio::test]
    async fn bare_and_out_of_range_level_yields_hint_row() {
        let p = SystemProvider::with_hibernate_for_tests(false);
        // Bare keyword: single hint row with the number-less id.
        let items = p
            .query(&ctx("volume"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "system:volume");
        assert_eq!(items[0].title, "volume <0-100>");
        // Out of range: same hint.
        assert_eq!(ids_for(&p, "volume 200").await, ["system:volume"]);
        assert_eq!(ids_for(&p, "brightness 999").await, ["system:brightness"]);
    }

    #[tokio::test]
    async fn mute_and_dnd_route_to_their_toggle_rows() {
        let p = SystemProvider::with_hibernate_for_tests(false);
        assert_eq!(ids_for(&p, "mute").await, ["system:mute"]);
        assert_eq!(ids_for(&p, "unmute").await, ["system:mute"]);
        assert_eq!(ids_for(&p, "dnd").await, ["system:dnd"]);
        assert_eq!(ids_for(&p, "do not disturb").await, ["system:dnd"]);
    }

    #[tokio::test]
    async fn fuzzy_partials_discover_the_new_rows() {
        let p = SystemProvider::with_hibernate_for_tests(false);
        // `vol` / `bright` don't first-token-route; they fuzzy-match the
        // number-less table rows.
        assert!(
            ids_for(&p, "vol")
                .await
                .contains(&"system:volume".to_string())
        );
        assert!(
            ids_for(&p, "bright")
                .await
                .contains(&"system:brightness".to_string())
        );
        // `mute`/`dnd` route directly (covered above); their fuzzy aliases
        // also resolve — `silence` is a dnd alias.
        assert!(
            ids_for(&p, "silence")
                .await
                .contains(&"system:dnd".to_string())
        );
    }

    #[test]
    fn new_commands_are_not_destructive() {
        for id in ["volume", "brightness", "mute", "dnd"] {
            let cmd = command_table().iter().find(|c| c.id == id).unwrap();
            assert!(!cmd.destructive, "{id} must not be destructive");
        }
    }

    #[tokio::test]
    async fn execute_revalidates_level_ids() {
        let p = SystemProvider::with_hibernate_for_tests(false);
        // Tampered ids must be rejected before reaching the platform.
        for bad in [
            "system:volume:200",
            "system:volume:abc",
            "system:brightness:150",
        ] {
            let outcome = p
                .execute(&ExecuteRequest {
                    item_id: bad.into(),
                    action_id: "run".into(),
                    provider_id: "system".into(),
                    query_id: 1,
                })
                .await;
            assert!(
                matches!(outcome, Err(ProviderError::UnknownItem(_))),
                "{bad} must be rejected as UnknownItem"
            );
        }
    }

    #[tokio::test]
    async fn number_less_level_row_keeps_palette_open() {
        let p = SystemProvider::with_hibernate_for_tests(false);
        for id in ["system:volume", "system:brightness"] {
            let outcome = p
                .execute(&ExecuteRequest {
                    item_id: id.into(),
                    action_id: "run".into(),
                    provider_id: "system".into(),
                    query_id: 1,
                })
                .await
                .unwrap();
            assert_eq!(outcome, ExecOutcome::KeepOpen, "{id} is a hint, keep open");
        }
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
