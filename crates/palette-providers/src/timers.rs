//! Desktop-notification timers (`timer <duration> [label]`).
//!
//! `timer 10m tea` offers a row that starts a ten-minute timer; when it
//! fires, the injected [`Notifier`] posts a "Timer done" desktop
//! notification. A bare `timer` lists running timers with live remaining
//! time and a cancel action.
//!
//! Timers are plain tokio tasks held in daemon memory — they do NOT survive
//! a daemon restart. Each task removes its own registry entry on completion
//! (before notifying), so the registry never leaks finished timers.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use palette_core::{
    Action, ExecOutcome, ExecuteRequest, IconHint, Prefix, Provider, ProviderError, QueryContext,
    ResultItem,
};

/// Shortest accepted duration. Anything under this is a typo, not a timer.
const MIN_SECS: u64 = 5;
/// Longest accepted duration (24 h). Longer wants a calendar, not a palette.
const MAX_SECS: u64 = 24 * 60 * 60;
/// Timer labels are truncated to this many chars before they enter the
/// `timers:start:` item id, so a pathological paste can't build an
/// unbounded id that round-trips through the UI.
const MAX_LABEL_CHARS: usize = 128;

/// Truncate a label on a char boundary (never mid-codepoint).
fn clamp_label(label: &str) -> String {
    if label.chars().count() <= MAX_LABEL_CHARS {
        label.to_string()
    } else {
        label.chars().take(MAX_LABEL_CHARS).collect()
    }
}

/// Minimum enforced when re-validating a `timers:start:` id on execute.
/// Under `cfg(test)` it relaxes to zero so a zero-second timer can complete
/// inside a test without waiting out [`MIN_SECS`]; release builds always
/// enforce the real bound.
fn exec_min_secs() -> u64 {
    if cfg!(test) { 0 } else { MIN_SECS }
}

/// Notification sink injected by the app (a thin wrapper over
/// `palette_platform::notify`). Tests substitute a channel so no DBus
/// traffic ever happens in the suite. Arguments are (summary, body).
pub type Notifier = Arc<dyn Fn(String, String) + Send + Sync>;

struct ActiveTimer {
    id: u64,
    label: String,
    deadline: Instant,
    handle: tokio::task::JoinHandle<()>,
}

pub struct TimersProvider {
    notifier: Notifier,
    timers: Arc<Mutex<Vec<ActiveTimer>>>,
    next_id: AtomicU64,
}

impl TimersProvider {
    pub fn new(notifier: Notifier) -> Self {
        Self {
            notifier,
            timers: Arc::new(Mutex::new(Vec::new())),
            next_id: AtomicU64::new(1),
        }
    }

    /// Register and spawn one timer. The spawned task owns its own removal:
    /// on completion it deletes its registry entry *before* notifying, so an
    /// observer woken by the notification already sees the entry gone. The
    /// registry lock is taken before `spawn` so even a zero-length timer
    /// cannot race its own removal ahead of the push.
    fn start(&self, duration: Duration, label: String) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let deadline = Instant::now() + duration;
        let registry = Arc::clone(&self.timers);
        let notifier = Arc::clone(&self.notifier);
        let task_label = label.clone();
        let mut timers = self.timers.lock().unwrap();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(duration).await;
            registry.lock().unwrap().retain(|t| t.id != id);
            let body = if task_label.is_empty() {
                "Timer".to_string()
            } else {
                task_label
            };
            notifier("Timer done".to_string(), body);
        });
        timers.push(ActiveTimer {
            id,
            label,
            deadline,
            handle,
        });
    }

    /// Abort and deregister one timer. False if the id is not running
    /// (already fired, already cancelled, or never existed).
    fn cancel(&self, id: u64) -> bool {
        let mut timers = self.timers.lock().unwrap();
        let Some(pos) = timers.iter().position(|t| t.id == id) else {
            return false;
        };
        timers.remove(pos).handle.abort();
        true
    }

    fn start_row(&self, duration: Duration, label: &str) -> ResultItem {
        let span = format_span(duration);
        let label = clamp_label(label);
        let title = if label.is_empty() {
            format!("Start timer — {span}")
        } else {
            format!("Start timer — {span}: {label}")
        };
        ResultItem {
            id: format!("timers:start:{}:{label}", duration.as_secs()),
            title,
            subtitle: Some("Desktop notification when it finishes".into()),
            score: 1.0,
            provider_id: "timers".into(),
            icon: Some(IconHint::Named("alarm-symbolic".into())),
            actions: vec![Action::new("start", "Start timer")],
        }
    }

    /// One row per running timer, soonest deadline first; a low-score usage
    /// hint when nothing is running.
    fn list_rows(&self) -> Vec<ResultItem> {
        let now = Instant::now();
        let mut running: Vec<(u64, String, Duration)> = {
            let timers = self.timers.lock().unwrap();
            timers
                .iter()
                .map(|t| {
                    (
                        t.id,
                        t.label.clone(),
                        t.deadline.saturating_duration_since(now),
                    )
                })
                .collect()
        };
        running.sort_by_key(|(_, _, remaining)| *remaining);

        if running.is_empty() {
            return vec![ResultItem {
                id: "timers:hint".into(),
                title: "No timers running".into(),
                subtitle: Some("Try “timer 10m tea” or “timer 1h30m”".into()),
                score: 0.1,
                provider_id: "timers".into(),
                icon: Some(IconHint::Named("alarm-symbolic".into())),
                actions: vec![Action::new("noop", "Keep typing")],
            }];
        }

        running
            .into_iter()
            .enumerate()
            .map(|(i, (id, label, remaining))| {
                let name = if label.is_empty() { "Timer" } else { &label };
                ResultItem {
                    id: format!("timers:cancel:{id}"),
                    title: format!("{name} — {} left", format_span(ceil_secs(remaining))),
                    subtitle: Some("Running — Enter cancels".into()),
                    // Descending with position: keeps soonest-first ordering
                    // through per-provider normalization.
                    score: 1.0 - 0.01 * i as f32,
                    provider_id: "timers".into(),
                    icon: Some(IconHint::Named("alarm-symbolic".into())),
                    actions: vec![Action::new("cancel", "Cancel timer")],
                }
            })
            .collect()
    }
}

#[async_trait]
impl Provider for TimersProvider {
    fn id(&self) -> &'static str {
        "timers"
    }

    fn prefixes(&self) -> &'static [Prefix] {
        &[Prefix::Timer]
    }

    fn weight(&self, _prefix: Option<Prefix>) -> f32 {
        1.2
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        _cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        if let Some((duration, label)) = parse_term(&ctx.term) {
            return Ok(vec![self.start_row(duration, label)]);
        }
        // Empty or unparsable term (partial input while typing): show what
        // is running instead of erroring.
        Ok(self.list_rows())
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        let unknown = || ProviderError::UnknownItem(format!("{}/{}", req.item_id, req.action_id));

        // splitn(4): the label is the entire 4th chunk, so it may itself
        // contain ':' (or anything else) without breaking the id format.
        let mut parts = req.item_id.splitn(4, ':');
        if parts.next() != Some("timers") {
            return Err(unknown());
        }
        match (parts.next(), req.action_id.as_str()) {
            (Some("start"), "start") => {
                let secs: u64 = parts
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(unknown)?;
                // Re-validate: item ids round-trip through the UI, so never
                // trust one beyond what a fresh parse would accept.
                if !(exec_min_secs()..=MAX_SECS).contains(&secs) {
                    return Err(unknown());
                }
                let label = parts.next().unwrap_or("").to_string();
                self.start(Duration::from_secs(secs), label);
                Ok(ExecOutcome::HideWindow)
            }
            (Some("cancel"), "cancel") => {
                let id: u64 = parts
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(unknown)?;
                if parts.next().is_some() || !self.cancel(id) {
                    return Err(unknown());
                }
                Ok(ExecOutcome::RefreshQuery)
            }
            (Some("hint"), "noop") => Ok(ExecOutcome::KeepOpen),
            _ => Err(unknown()),
        }
    }
}

/// Parse the timer duration grammar: compound `1h30m` / `90s` / `2h5m30s`
/// (case-insensitive units in h → m → s order, each at most once) or a bare
/// integer meaning minutes (`10` → 10 min). Bounds [`MIN_SECS`]`..=`[`MAX_SECS`];
/// zero, floats, and garbage are rejected.
pub fn parse_duration(input: &str) -> Option<Duration> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }

    let total_secs = if input.bytes().all(|b| b.is_ascii_digit()) {
        input.parse::<u64>().ok()?.checked_mul(60)?
    } else {
        let mut secs: u64 = 0;
        let mut prev_rank = 0u8; // h=1, m=2, s=3; must strictly increase
        let mut chars = input.chars().peekable();
        while chars.peek().is_some() {
            let mut digits = String::new();
            while let Some(&c) = chars.peek() {
                if !c.is_ascii_digit() {
                    break;
                }
                digits.push(c);
                chars.next();
            }
            // Empty (unit with no number, leading '-') or over-u64 → None.
            let value: u64 = digits.parse().ok()?;
            let (rank, mult) = match chars.next() {
                Some('h' | 'H') => (1, 3600),
                Some('m' | 'M') => (2, 60),
                Some('s' | 'S') => (3, 1),
                // Trailing number without unit, '.', or any other junk.
                _ => return None,
            };
            if rank <= prev_rank {
                return None; // repeated or out-of-order unit ("30m1h")
            }
            prev_rank = rank;
            secs = secs.checked_add(value.checked_mul(mult)?)?;
        }
        secs
    };

    (MIN_SECS..=MAX_SECS)
        .contains(&total_secs)
        .then_some(Duration::from_secs(total_secs))
}

/// Split a `timer` term into `(duration, label)`. The duration is the first
/// whitespace-delimited token; the label is everything after it, verbatim.
fn parse_term(term: &str) -> Option<(Duration, &str)> {
    let term = term.trim();
    let (head, rest) = match term.find(char::is_whitespace) {
        Some(i) => term.split_at(i),
        None => (term, ""),
    };
    Some((parse_duration(head)?, rest.trim_start()))
}

/// Render whole seconds compactly: `1h 30m`, `7m 32s`, `45s`.
fn format_span(d: Duration) -> String {
    let total = d.as_secs();
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    let mut parts = Vec::new();
    if h > 0 {
        parts.push(format!("{h}h"));
    }
    if m > 0 {
        parts.push(format!("{m}m"));
    }
    if s > 0 || parts.is_empty() {
        parts.push(format!("{s}s"));
    }
    parts.join(" ")
}

/// Round up to whole seconds so a fresh 10 m timer lists as "10m left", not
/// "9m 59s left".
fn ceil_secs(d: Duration) -> Duration {
    Duration::from_secs(d.as_secs() + u64::from(d.subsec_nanos() > 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink() -> (
        Notifier,
        tokio::sync::mpsc::UnboundedReceiver<(String, String)>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let notifier: Notifier = Arc::new(move |summary, body| {
            let _ = tx.send((summary, body));
        });
        (notifier, rx)
    }

    fn ctx(term: &str) -> QueryContext {
        QueryContext {
            query_id: 1,
            raw: format!("timer {term}"),
            term: term.to_string(),
            prefix: Some(Prefix::Timer),
            max_results: 16,
        }
    }

    fn exec(item_id: &str, action_id: &str) -> ExecuteRequest {
        ExecuteRequest {
            item_id: item_id.into(),
            action_id: action_id.into(),
            provider_id: "timers".into(),
            query_id: 1,
        }
    }

    #[test]
    fn long_labels_are_capped_in_the_start_id() {
        let (notifier, _rx) = sink();
        let provider = TimersProvider::new(notifier);
        let long = "x".repeat(5000);
        let row = provider.start_row(Duration::from_secs(60), &long);
        // Prefix is "timers:start:60:" (16 chars) + at most MAX_LABEL_CHARS.
        let label_len = row
            .id
            .strip_prefix("timers:start:60:")
            .unwrap()
            .chars()
            .count();
        assert_eq!(label_len, MAX_LABEL_CHARS);
        // Multibyte labels are truncated on a char boundary, never a panic.
        let emoji = "🔥".repeat(300);
        let row = provider.start_row(Duration::from_secs(60), &emoji);
        assert!(row.id.starts_with("timers:start:60:🔥"));
    }

    #[test]
    fn duration_grammar_accepts() {
        let cases = [
            ("10", 600), // bare integer = minutes
            ("1", 60),
            ("90s", 90),
            ("10m", 600),
            ("1h", 3600),
            ("1h30m", 5400),
            ("2h5m30s", 7530),
            ("1H30M", 5400), // units are case-insensitive
            ("5s", 5),       // inclusive lower bound
            ("24h", 86_400), // inclusive upper bound
        ];
        for (input, secs) in cases {
            assert_eq!(
                parse_duration(input),
                Some(Duration::from_secs(secs)),
                "{input:?}"
            );
        }
    }

    #[test]
    fn duration_grammar_rejects() {
        let cases = [
            "",
            " ",
            "0",
            "0m",
            "0h0m0s", // zero
            "4s",
            "24h1s",
            "25h",
            "1441", // out of bounds (1441 min > 24 h)
            "10.5m",
            "1.5h", // floats
            "abc",
            "10x",
            "m",     // garbage
            "10mm",  // repeated unit
            "30m1h", // out-of-order units
            "1h30",  // trailing number without unit
            "-10m",
            "1h 30m",                // inner spaces are not part of the grammar
            "99999999999999999999h", // u64 overflow
        ];
        for input in cases {
            assert_eq!(parse_duration(input), None, "{input:?}");
        }
    }

    #[test]
    fn provider_metadata() {
        let (notifier, _rx) = sink();
        let provider = TimersProvider::new(notifier);
        assert_eq!(provider.id(), "timers");
        assert_eq!(provider.prefixes(), &[Prefix::Timer]);
        assert!(!provider.runs_unprefixed());
        assert!((provider.weight(Some(Prefix::Timer)) - 1.2).abs() < f32::EPSILON);
    }

    #[tokio::test]
    async fn start_list_cancel_flow() {
        let (notifier, mut rx) = sink();
        let provider = TimersProvider::new(notifier);

        // Typing a duration offers a start row.
        let rows = provider
            .query(&ctx("5s tea"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "timers:start:5:tea");
        assert_eq!(rows[0].title, "Start timer — 5s: tea");
        assert_eq!(rows[0].actions[0].id, "start");

        // Start it.
        let outcome = provider
            .execute(&exec("timers:start:5:tea", "start"))
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::HideWindow);

        // Bare `timer` lists it with live remaining time.
        let rows = provider
            .query(&ctx(""), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "timers:cancel:1");
        assert!(rows[0].title.starts_with("tea — "), "{}", rows[0].title);
        assert!(rows[0].title.ends_with(" left"), "{}", rows[0].title);
        assert_eq!(rows[0].actions[0].id, "cancel");
        assert!(!rows[0].actions[0].destructive);
        {
            let timers = provider.timers.lock().unwrap();
            let remaining = timers[0].deadline.saturating_duration_since(Instant::now());
            assert!(remaining <= Duration::from_secs(5));
            assert!(remaining > Duration::ZERO);
        }

        // An unparsable term also falls back to the list.
        let rows = provider
            .query(&ctx("garbage"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(rows[0].id, "timers:cancel:1");

        // Cancel removes it; the aborted task never notifies.
        let outcome = provider
            .execute(&exec("timers:cancel:1", "cancel"))
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::RefreshQuery);
        assert!(provider.timers.lock().unwrap().is_empty());
        assert!(rx.try_recv().is_err());

        // With nothing running, the usage hint (a KeepOpen noop) shows.
        let rows = provider
            .query(&ctx(""), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "timers:hint");
        let outcome = provider
            .execute(&exec("timers:hint", "noop"))
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::KeepOpen);
    }

    #[tokio::test]
    async fn completed_timer_notifies_and_removes_itself() {
        let (notifier, mut rx) = sink();
        let provider = TimersProvider::new(notifier);

        // exec_min_secs() is 0 under cfg(test), so a zero-second timer goes
        // through the full execute path and completes immediately.
        provider
            .execute(&exec("timers:start:0:blip", "start"))
            .await
            .unwrap();
        let (summary, body) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timer should fire well within 5 s")
            .expect("notifier channel open");
        assert_eq!(summary, "Timer done");
        assert_eq!(body, "blip");
        // Removal happens before notification, so the registry is already
        // clean by the time the notifier is observed.
        assert!(provider.timers.lock().unwrap().is_empty());

        // An unlabeled timer notifies with the "Timer" fallback body.
        provider
            .execute(&exec("timers:start:0:", "start"))
            .await
            .unwrap();
        let (_, body) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timer should fire well within 5 s")
            .expect("notifier channel open");
        assert_eq!(body, "Timer");
        assert!(provider.timers.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn labels_may_contain_colons() {
        let (notifier, _rx) = sink();
        let provider = TimersProvider::new(notifier);
        let rows = provider
            .query(&ctx("10m re: dough (2:1)"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(rows[0].id, "timers:start:600:re: dough (2:1)");
        provider.execute(&exec(&rows[0].id, "start")).await.unwrap();
        assert_eq!(provider.timers.lock().unwrap()[0].label, "re: dough (2:1)");
        assert!(provider.cancel(1));
    }

    #[tokio::test]
    async fn hostile_ids_are_rejected() {
        let (notifier, mut rx) = sink();
        let provider = TimersProvider::new(notifier);
        for (item, action) in [
            ("timers:start:999999999:x", "start"), // 999 999 999 s > 24 h
            ("timers:start:abc:x", "start"),
            ("timers:start::x", "start"),
            ("timers:start:60", "cancel"), // action/kind mismatch
            ("timers:cancel:abc", "cancel"),
            ("timers:cancel:1", "cancel"), // nothing running
            ("timers:cancel:1:junk", "cancel"),
            ("timers:hint", "start"),
            ("calc:4", "start"),
        ] {
            let result = provider.execute(&exec(item, action)).await;
            assert!(
                matches!(result, Err(ProviderError::UnknownItem(_))),
                "{item}/{action} should be rejected"
            );
        }
        assert!(provider.timers.lock().unwrap().is_empty());
        assert!(rx.try_recv().is_err());
    }
}
