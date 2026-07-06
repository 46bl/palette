//! Process provider (`proc <query>`, `kill <query>`, plus unprefixed).
//!
//! Lists running processes from a short-lived snapshot (2 s TTL — one
//! palette-open granularity) collected via `sysinfo` on a blocking thread,
//! since a full pass reads several hundred `/proc` entries. Kernel threads
//! (no cmdline *and* no executable) are excluded; other users' processes are
//! kept visible — signalling them fails with a clean permission error.
//!
//! Safety posture:
//! - Signals go through `nix::sys::signal::kill`; nothing shells out.
//! - Under `proc `/unprefixed the default action is non-destructive
//!   (inspect) and every signal action carries the destructive flag, so
//!   plain searching can never kill anything by default. The explicit
//!   `kill ` prefix *is* the user's destructive intent, so there SIGTERM is
//!   the default and unflagged, while SIGKILL stays flagged.
//! - Item ids embed pid *and* name; execute re-verifies both against a
//!   fresh snapshot so a recycled pid is treated as a stale row (the query
//!   is refreshed) instead of signalling the wrong process.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nix::errno::Errno;
use nix::sys::signal::Signal;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, UpdateKind};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use palette_core::{
    Action, ExecOutcome, ExecuteRequest, IconHint, Prefix, Provider, ProviderError, QueryContext,
    ResultItem, fuzzy_score,
};

/// Item-id namespace: `procs:<pid>:<name>` (name may itself contain `:`).
const ID_PREFIX: &str = "procs:";

/// Reuse a snapshot younger than this instead of re-reading `/proc`.
const SNAPSHOT_TTL: Duration = Duration::from_secs(2);

/// Cap on the command-line preview stored per process (chars).
const CMD_PREVIEW_MAX: usize = 80;

/// Discount applied when only the command line matches, not the name.
const CMD_ONLY_FACTOR: f32 = 0.7;

#[derive(Debug, Default)]
pub struct ProcsProvider {
    snapshot: Mutex<Snapshot>,
}

#[derive(Debug, Default)]
struct Snapshot {
    taken: Option<Instant>,
    procs: Vec<ProcEntry>,
}

#[derive(Clone, Debug)]
struct ProcEntry {
    pid: u32,
    name: String,
    exe: Option<PathBuf>,
    /// First ~[`CMD_PREVIEW_MAX`] chars of the joined command line.
    cmd_preview: String,
    rss_bytes: u64,
}

impl ProcsProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a fresh-enough copy of the process list, re-reading `/proc`
    /// on a blocking thread when the cached snapshot is older than
    /// [`SNAPSHOT_TTL`].
    async fn snapshot(&self) -> Result<Vec<ProcEntry>, ProviderError> {
        let mut guard = self.snapshot.lock().await;
        if let Some(taken) = guard.taken
            && taken.elapsed() < SNAPSHOT_TTL
        {
            return Ok(guard.procs.clone());
        }
        let procs = tokio::task::spawn_blocking(collect_processes)
            .await
            .map_err(|err| ProviderError::Unavailable(format!("snapshot task failed: {err}")))?;
        guard.taken = Some(Instant::now());
        guard.procs = procs.clone();
        Ok(procs)
    }
}

#[async_trait]
impl Provider for ProcsProvider {
    fn id(&self) -> &'static str {
        "procs"
    }

    fn prefixes(&self) -> &'static [Prefix] {
        &[Prefix::Proc, Prefix::Kill]
    }

    /// Unprefixed "spot" should surface processes too.
    fn runs_unprefixed(&self) -> bool {
        true
    }

    fn weight(&self, prefix: Option<Prefix>) -> f32 {
        match prefix {
            Some(Prefix::Proc | Prefix::Kill) => 0.9,
            _ => 0.7,
        }
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        // An empty unprefixed query is the default view — don't spam it
        // with hundreds of processes.
        if ctx.prefix.is_none() && ctx.term.is_empty() {
            return Ok(vec![]);
        }

        let procs = self.snapshot().await?;
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let actions = actions_for(ctx.prefix);

        if ctx.term.is_empty() {
            // Bare `proc` / `kill`: list everything, biggest RSS first
            // (the snapshot is already sorted that way).
            return Ok(procs
                .iter()
                .take(ctx.max_results)
                .map(|entry| make_item(entry, entry.rss_bytes as f32, &actions))
                .collect());
        }

        let mut items: Vec<ResultItem> = procs
            .iter()
            .filter_map(|entry| {
                let score = match fuzzy_score(&ctx.term, &entry.name) {
                    Some(score) => Some(score),
                    // Unprefixed queries must match the name — command-line
                    // matches are too noisy for the default view.
                    None if ctx.prefix.is_none() => None,
                    None => fuzzy_score(&ctx.term, &entry.cmd_preview).map(|s| s * CMD_ONLY_FACTOR),
                };
                score.map(|score| make_item(entry, score, &actions))
            })
            .collect();
        items.sort_by(|a, b| b.score.total_cmp(&a.score));
        items.truncate(ctx.max_results);
        Ok(items)
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        let Some((pid, name)) = parse_item_id(&req.item_id) else {
            return Err(ProviderError::UnknownItem(req.item_id.clone()));
        };

        // Re-verify against a current snapshot: the pid must still exist
        // *and* carry the same name, otherwise the row is stale (process
        // died, pid possibly recycled) — refresh instead of erroring or,
        // worse, signalling an innocent process.
        let procs = self.snapshot().await?;
        let Some(entry) = procs.iter().find(|e| e.pid == pid && e.name == name) else {
            tracing::info!(pid, name, "stale process row; refreshing query");
            return Ok(ExecOutcome::RefreshQuery);
        };

        match req.action_id.as_str() {
            "sigterm" => send_signal(pid, Signal::SIGTERM),
            "sigkill" => send_signal(pid, Signal::SIGKILL),
            "sigstop" => send_signal(pid, Signal::SIGSTOP),
            "sigcont" => send_signal(pid, Signal::SIGCONT),
            "copy-pid" => Ok(ExecOutcome::CopyToClipboard(pid.to_string())),
            "reveal" => entry
                .exe
                .as_ref()
                .map(|path| ExecOutcome::CopyToClipboard(path.display().to_string()))
                .ok_or_else(|| ProviderError::Exec("no executable path".into())),
            "inspect" => {
                let exe = entry
                    .exe
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default();
                Ok(ExecOutcome::CopyToClipboard(format!(
                    "{name} (PID {pid})\n{exe}\n{cmd}",
                    cmd = entry.cmd_preview
                )))
            }
            other => Err(ProviderError::UnknownItem(format!(
                "{}/{other}",
                req.item_id
            ))),
        }
    }
}

/// One full process sweep. Runs on a blocking thread (see
/// [`ProcsProvider::snapshot`]); result is sorted by RSS descending.
fn collect_processes() -> Vec<ProcEntry> {
    let mut system = sysinfo::System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_memory()
            .with_exe(UpdateKind::OnlyIfNotSet)
            .with_cmd(UpdateKind::OnlyIfNotSet),
    );
    let mut procs: Vec<ProcEntry> = system
        .processes()
        .values()
        .filter_map(|process| {
            // sysinfo can surface an *empty* exe path on read failure.
            let exe = process
                .exe()
                .filter(|path| !path.as_os_str().is_empty())
                .map(PathBuf::from);
            let cmd_preview = cmd_preview(process.cmd());
            if cmd_preview.is_empty() && exe.is_none() {
                return None; // kernel thread
            }
            Some(ProcEntry {
                pid: process.pid().as_u32(),
                name: process.name().to_string_lossy().into_owned(),
                exe,
                cmd_preview,
                rss_bytes: process.memory(),
            })
        })
        .collect();
    procs.sort_by(|a, b| b.rss_bytes.cmp(&a.rss_bytes).then(a.pid.cmp(&b.pid)));
    procs
}

/// Joins the command line and truncates it to [`CMD_PREVIEW_MAX`] chars
/// (char-boundary safe), appending an ellipsis when cut.
fn cmd_preview(cmd: &[std::ffi::OsString]) -> String {
    let joined = cmd
        .iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    if joined.chars().count() <= CMD_PREVIEW_MAX {
        return joined;
    }
    let mut preview: String = joined.chars().take(CMD_PREVIEW_MAX).collect();
    preview.push('…');
    preview
}

fn make_item(entry: &ProcEntry, score: f32, actions: &[Action]) -> ResultItem {
    let exe_or_cmd = entry
        .exe
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| entry.cmd_preview.clone());
    ResultItem {
        id: format!("{ID_PREFIX}{}:{}", entry.pid, entry.name),
        title: entry.name.clone(),
        subtitle: Some(format!(
            "PID {} · {} · {exe_or_cmd}",
            entry.pid,
            format_rss(entry.rss_bytes)
        )),
        score,
        provider_id: "procs".to_string(),
        icon: Some(IconHint::Named("application-x-executable".into())),
        actions: actions.to_vec(),
    }
}

/// Action set per active prefix. Index 0 is the Enter default.
fn actions_for(prefix: Option<Prefix>) -> Vec<Action> {
    match prefix {
        // `kill ` is explicit destructive intent: SIGTERM is the unflagged
        // default; SIGKILL stays flagged (the UI still confirms it).
        Some(Prefix::Kill) => vec![
            Action::new("sigterm", "Terminate (SIGTERM)"),
            Action::destructive("sigkill", "Force kill (SIGKILL)"),
            Action::new("sigstop", "Suspend (SIGSTOP)"),
            Action::new("sigcont", "Resume (SIGCONT)"),
            Action::new("copy-pid", "Copy PID"),
        ],
        // `proc ` and unprefixed: inspect is the default; every signal is
        // destructive-flagged — searching must never kill by default.
        _ => vec![
            Action::new("inspect", "Inspect (copy details)"),
            Action::new("copy-pid", "Copy PID"),
            Action::destructive("sigterm", "Terminate (SIGTERM)"),
            Action::destructive("sigkill", "Force kill (SIGKILL)"),
            Action::new("reveal", "Copy executable path"),
        ],
    }
}

/// Human-formats a resident-set size: MB below 1 GiB, GB above, one decimal
/// (binary units, e.g. `512 * 1024` bytes → `"0.5 MB"`).
fn format_rss(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * MB;
    let bytes = bytes as f64;
    if bytes >= GB {
        format!("{:.1} GB", bytes / GB)
    } else {
        format!("{:.1} MB", bytes / MB)
    }
}

/// Parses `procs:<pid>:<name>` back into `(pid, name)`. The name may
/// contain `:` — only the first two separators are structural.
fn parse_item_id(id: &str) -> Option<(u32, String)> {
    let rest = id.strip_prefix(ID_PREFIX)?;
    let (pid, name) = rest.split_once(':')?;
    Some((pid.parse().ok()?, name.to_string()))
}

fn send_signal(pid: u32, signal: Signal) -> Result<ExecOutcome, ProviderError> {
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), signal) {
        // Keep the palette open and re-run the query: hiding would lose
        // context, and the updated list confirms the signal took effect.
        Ok(()) => Ok(ExecOutcome::RefreshQuery),
        Err(Errno::ESRCH) => {
            tracing::info!(pid, %signal, "process already gone");
            Ok(ExecOutcome::RefreshQuery)
        }
        Err(Errno::EPERM) => Err(ProviderError::Exec(
            "permission denied — process belongs to another user".into(),
        )),
        Err(err) => Err(ProviderError::Exec(format!("kill failed: {err}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(term: &str, prefix: Option<Prefix>) -> QueryContext {
        QueryContext {
            query_id: 1,
            raw: term.to_string(),
            term: term.to_string(),
            prefix,
            max_results: 64,
        }
    }

    fn ids(actions: &[Action]) -> Vec<&str> {
        actions.iter().map(|a| a.id.as_str()).collect()
    }

    fn flags(actions: &[Action]) -> Vec<bool> {
        actions.iter().map(|a| a.destructive).collect()
    }

    #[test]
    fn kill_prefix_actions_default_sigterm_not_destructive() {
        let actions = actions_for(Some(Prefix::Kill));
        assert_eq!(
            ids(&actions),
            ["sigterm", "sigkill", "sigstop", "sigcont", "copy-pid"]
        );
        // The explicit `kill ` prefix is the destructive intent: SIGTERM is
        // the unflagged default, SIGKILL alone stays flagged.
        assert_eq!(flags(&actions), [false, true, false, false, false]);
    }

    #[test]
    fn proc_and_unprefixed_actions_default_inspect_all_signals_destructive() {
        for prefix in [Some(Prefix::Proc), None] {
            let actions = actions_for(prefix);
            assert_eq!(
                ids(&actions),
                ["inspect", "copy-pid", "sigterm", "sigkill", "reveal"],
                "ordering under {prefix:?}"
            );
            assert_eq!(
                flags(&actions),
                [false, false, true, true, false],
                "flags under {prefix:?}"
            );
        }
    }

    #[test]
    fn format_rss_pins_mb_and_gb_rendering() {
        assert_eq!(format_rss(512 * 1024), "0.5 MB");
        assert_eq!(format_rss(300 * 1024 * 1024), "300.0 MB");
        assert_eq!(format_rss(3_435_973_837), "3.2 GB"); // 3.2 GiB
        assert_eq!(format_rss(0), "0.0 MB");
    }

    #[test]
    fn parse_item_id_round_trips_including_colons_in_names() {
        for (pid, name) in [
            (1234_u32, "firefox"),
            (1, "web:content:gpu"),
            (4_294_967_294, "x"),
        ] {
            let id = format!("{ID_PREFIX}{pid}:{name}");
            assert_eq!(parse_item_id(&id), Some((pid, name.to_string())));
        }
    }

    #[test]
    fn parse_item_id_rejects_malformed_ids() {
        for id in ["apps:1:x", "procs:", "procs:12", "procs:notanum:x", ""] {
            assert_eq!(parse_item_id(id), None, "{id:?} should be rejected");
        }
    }

    #[tokio::test]
    async fn unprefixed_empty_term_returns_nothing() {
        let items = ProcsProvider::new()
            .query(&ctx("", None), CancellationToken::new())
            .await
            .unwrap();
        assert!(items.is_empty());
    }

    #[tokio::test]
    async fn stale_id_refreshes_instead_of_erroring() {
        // Pid 4294967294 cannot exist; sigterm on a stale row must not
        // error — the row is simply outdated and the query re-runs.
        let outcome = ProcsProvider::new()
            .execute(&ExecuteRequest {
                item_id: "procs:4294967294:nonexistent".into(),
                action_id: "sigterm".into(),
                provider_id: "procs".into(),
                query_id: 1,
            })
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::RefreshQuery);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn proc_prefix_empty_term_lists_processes() {
        let provider = ProcsProvider::new();
        let mut query = ctx("", Some(Prefix::Proc));
        query.max_results = 16;
        let items = provider
            .query(&query, CancellationToken::new())
            .await
            .unwrap();
        assert!(!items.is_empty(), "a live Linux box has processes");
        assert!(items.len() <= 16);
        for item in &items {
            assert_eq!(item.provider_id, "procs");
            let subtitle = item.subtitle.as_deref().unwrap();
            assert!(subtitle.contains("PID "), "subtitle was {subtitle:?}");
            assert_eq!(item.actions[0].id, "inspect");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn kill_prefix_finds_and_terminates_spawned_child() {
        use std::os::unix::process::ExitStatusExt;

        let mut child = std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .expect("spawn sleep 300");
        let pid = child.id();
        // Let the child exec so /proc shows `sleep`'s own cmdline.
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Collect everything first; assert only after cleanup so a failed
        // assertion can't leak the child.
        let provider = ProcsProvider::new();
        let expected_id = format!("{ID_PREFIX}{pid}:sleep");
        let found = provider
            .query(&ctx("sleep", Some(Prefix::Kill)), CancellationToken::new())
            .await
            .unwrap()
            .into_iter()
            .find(|item| item.id == expected_id);

        let outcome = match &found {
            Some(item) => Some(
                provider
                    .execute(&ExecuteRequest {
                        item_id: item.id.clone(),
                        action_id: "sigterm".into(),
                        provider_id: "procs".into(),
                        query_id: 1,
                    })
                    .await,
            ),
            None => None,
        };

        tokio::time::sleep(Duration::from_millis(300)).await;
        let wait_status = child.try_wait().expect("try_wait");

        // Cleanup regardless of what happened above.
        let _ = child.kill();
        let _ = child.wait();

        let item = found.expect("child `sleep 300` should be found under `kill sleep`");
        assert_eq!(item.actions[0].id, "sigterm");
        assert!(!item.actions[0].destructive);
        assert!(
            matches!(outcome, Some(Ok(ExecOutcome::RefreshQuery))),
            "sigterm outcome was {outcome:?}"
        );
        let status = wait_status.expect("child should have exited after SIGTERM");
        assert_eq!(
            status.signal(),
            Some(Signal::SIGTERM as i32),
            "killed by SIGTERM"
        );
    }
}
