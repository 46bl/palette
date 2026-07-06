//! Kill-by-port provider (`port <N|query>`).
//!
//! Lists sockets from `/proc/net/{tcp,tcp6,udp,udp6}` — TCP rows in state
//! `0A` (LISTEN) and UDP rows in state `07` (a typical bound, unconnected
//! datagram socket) — then resolves each socket inode to a pid by scanning
//! `/proc/<pid>/fd` symlinks for `socket:[<inode>]`. Only own-user processes
//! resolve (other fd directories are unreadable and skipped silently);
//! unresolved listeners still get a row with a copy-port action so the port
//! itself is never invisible.
//!
//! Safety posture mirrors the `kill` prefix in `procs.rs`: typing `port …`
//! is explicit intent, so SIGTERM is the unflagged default while SIGKILL
//! stays destructive-flagged. Item ids embed proto, port, pid *and* name;
//! execute re-verifies `/proc/<pid>/comm` against the recorded name so a
//! stale row (process died, pid possibly recycled) refreshes the query
//! instead of signalling an innocent process.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nix::errno::Errno;
use nix::sys::signal::Signal;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use palette_core::{
    Action, ExecOutcome, ExecuteRequest, IconHint, Prefix, Provider, ProviderError, QueryContext,
    ResultItem, fuzzy_score,
};

/// Item-id namespace: `port:<proto>:<port>:<pid-or-0>:<name>` (name may
/// itself contain `:`).
const ID_PREFIX: &str = "port:";

/// Reuse a snapshot younger than this instead of re-scanning `/proc`.
const SNAPSHOT_TTL: Duration = Duration::from_secs(2);

/// Cap on the command-line preview stored per process (chars).
const CMD_PREVIEW_MAX: usize = 80;

/// Display name for sockets whose owning pid could not be resolved.
const UNRESOLVED_NAME: &str = "unknown process";

/// The `/proc/net` tables we read, with the protocol each one carries.
const PROC_NET_SOURCES: &[(&str, Proto)] = &[
    ("/proc/net/tcp", Proto::Tcp),
    ("/proc/net/tcp6", Proto::Tcp),
    ("/proc/net/udp", Proto::Udp),
    ("/proc/net/udp6", Proto::Udp),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    fn as_str(self) -> &'static str {
        match self {
            Proto::Tcp => "tcp",
            Proto::Udp => "udp",
        }
    }

    /// Strict inverse of [`Proto::as_str`] — anything else is rejected.
    fn parse(token: &str) -> Option<Self> {
        match token {
            "tcp" => Some(Proto::Tcp),
            "udp" => Some(Proto::Udp),
            _ => None,
        }
    }

    /// The `st` hex code a row must carry to count as a listener.
    fn wanted_state(self) -> &'static str {
        match self {
            Proto::Tcp => "0A", // LISTEN
            Proto::Udp => "07", // CLOSE — a bound, unconnected datagram socket
        }
    }
}

/// One raw socket row from a `/proc/net` table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SocketEntry {
    port: u16,
    proto: Proto,
    inode: u64,
}

/// One listener after inode→pid resolution. `pid == 0` means unresolved
/// (typically another user's process).
#[derive(Clone, Debug)]
struct PortEntry {
    port: u16,
    proto: Proto,
    pid: u32,
    name: String,
    /// First ~[`CMD_PREVIEW_MAX`] chars of the joined command line.
    cmd_preview: String,
}

#[derive(Debug, Default)]
pub struct PortProvider {
    snapshot: Mutex<Snapshot>,
}

#[derive(Debug, Default)]
struct Snapshot {
    taken: Option<Instant>,
    entries: Vec<PortEntry>,
}

impl PortProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a fresh-enough copy of the listener list, re-scanning
    /// `/proc` on a blocking thread when the cached snapshot is older than
    /// [`SNAPSHOT_TTL`].
    async fn snapshot(&self) -> Result<Vec<PortEntry>, ProviderError> {
        let mut guard = self.snapshot.lock().await;
        if let Some(taken) = guard.taken
            && taken.elapsed() < SNAPSHOT_TTL
        {
            return Ok(guard.entries.clone());
        }
        let entries = tokio::task::spawn_blocking(collect_ports)
            .await
            .map_err(|err| ProviderError::Unavailable(format!("snapshot task failed: {err}")))?;
        guard.taken = Some(Instant::now());
        guard.entries = entries.clone();
        Ok(entries)
    }
}

#[async_trait]
impl Provider for PortProvider {
    fn id(&self) -> &'static str {
        "port"
    }

    /// Prefix-only: the trait defaults derive `runs_unprefixed() == false`
    /// from this, and `weight()` stays at the default 1.0.
    fn prefixes(&self) -> &'static [Prefix] {
        &[Prefix::Port]
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        let entries = self.snapshot().await?;
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }

        let term = ctx.term.trim();
        let mut items: Vec<ResultItem> = if term.is_empty() {
            // Bare `port`: every listener, port ascending (the snapshot is
            // already sorted that way).
            entries.iter().map(|entry| make_item(entry, 1.0)).collect()
        } else if let Ok(port) = term.parse::<u16>() {
            // Digits are precise intent: exact port match only, no
            // prefix-matching on the digit string.
            entries
                .iter()
                .filter(|entry| entry.port == port)
                .map(|entry| make_item(entry, 1.0))
                .collect()
        } else {
            let mut scored: Vec<(f32, &PortEntry)> = entries
                .iter()
                .filter_map(|entry| fuzzy_score(term, &entry.name).map(|score| (score, entry)))
                .collect();
            scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.port.cmp(&b.1.port)));
            scored
                .into_iter()
                .map(|(score, entry)| make_item(entry, score))
                .collect()
        };
        items.truncate(ctx.max_results);
        Ok(items)
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        let Some((_proto, port, pid, name)) = parse_item_id(&req.item_id) else {
            return Err(ProviderError::UnknownItem(req.item_id.clone()));
        };

        match req.action_id.as_str() {
            "copy-port" => Ok(ExecOutcome::CopyToClipboard(port.to_string())),
            // pid-0 (unresolved) rows only ever offered copy-port; anything
            // else on them is a hostile or stale request.
            "copy-pid" if pid != 0 => Ok(ExecOutcome::CopyToClipboard(pid.to_string())),
            "sigterm" if pid != 0 => signal_verified(pid, &name, Signal::SIGTERM),
            "sigkill" if pid != 0 => signal_verified(pid, &name, Signal::SIGKILL),
            other => Err(ProviderError::UnknownItem(format!(
                "{}/{other}",
                req.item_id
            ))),
        }
    }
}

/// Parses one `/proc/net/{tcp,tcp6,udp,udp6}` table. Keeps only rows in the
/// protocol's listener state (TCP `0A`/LISTEN, UDP `07`); the header line
/// (and any malformed row) fails field parsing and is skipped. The port is
/// the hex suffix of `local_address`; `rsplit` keeps IPv6's 32-hex-char
/// addresses working unchanged.
fn parse_proc_net(content: &str, proto: Proto) -> Vec<SocketEntry> {
    let wanted = proto.wanted_state();
    content
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let local_address = fields.get(1)?;
            let st = fields.get(3)?;
            let inode = fields.get(9)?;
            if *st != wanted {
                return None;
            }
            let (_, port_hex) = local_address.rsplit_once(':')?;
            let port = u16::from_str_radix(port_hex, 16).ok()?;
            let inode = inode.parse::<u64>().ok()?;
            Some(SocketEntry { port, proto, inode })
        })
        .collect()
}

/// One full sweep: parse the four `/proc/net` tables, resolve inodes to
/// pids, attach process names/previews. Runs on a blocking thread (see
/// [`PortProvider::snapshot`]). Result is deduplicated on
/// `(proto, port, pid)` — a dual-stack listener (v4 + v6 rows) collapses to
/// one entry — and sorted by port ascending.
fn collect_ports() -> Vec<PortEntry> {
    let mut sockets: Vec<SocketEntry> = Vec::new();
    for (path, proto) in PROC_NET_SOURCES {
        if let Ok(content) = std::fs::read_to_string(path) {
            sockets.extend(parse_proc_net(&content, *proto));
        }
    }

    let inodes: HashSet<u64> = sockets.iter().map(|sock| sock.inode).collect();
    let inode_to_pid = map_inodes_to_pids(&inodes);

    // comm/cmdline are read once per pid, not once per socket.
    let mut proc_info: HashMap<u32, Option<(String, String)>> = HashMap::new();
    let mut seen: HashSet<(Proto, u16, u32)> = HashSet::new();
    let mut entries: Vec<PortEntry> = Vec::new();
    for sock in sockets {
        let mut pid = inode_to_pid.get(&sock.inode).copied().unwrap_or(0);
        let mut name = UNRESOLVED_NAME.to_string();
        let mut cmd_preview = String::new();
        if pid != 0 {
            let info = proc_info
                .entry(pid)
                .or_insert_with(|| read_comm(pid).map(|comm| (comm, read_cmd_preview(pid))));
            match info {
                Some((comm, cmd)) => {
                    name = comm.clone();
                    cmd_preview = cmd.clone();
                }
                // Process died between the fd scan and the comm read.
                None => pid = 0,
            }
        }
        if !seen.insert((sock.proto, sock.port, pid)) {
            continue;
        }
        entries.push(PortEntry {
            port: sock.port,
            proto: sock.proto,
            pid,
            name,
            cmd_preview,
        });
    }
    entries.sort_by(|a, b| {
        a.port
            .cmp(&b.port)
            .then_with(|| a.proto.as_str().cmp(b.proto.as_str()))
            .then(a.pid.cmp(&b.pid))
    });
    entries
}

/// Scans `/proc/<pid>/fd/*` symlinks for `socket:[<inode>]` targets and maps
/// each wanted inode to its owning pid. Unreadable directories (other
/// users' processes) are skipped silently.
fn map_inodes_to_pids(inodes: &HashSet<u64>) -> HashMap<u64, u32> {
    let mut map = HashMap::new();
    let Ok(proc_dir) = std::fs::read_dir("/proc") else {
        return map;
    };
    for proc_entry in proc_dir.flatten() {
        let Some(pid) = proc_entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(fd_dir) = std::fs::read_dir(proc_entry.path().join("fd")) else {
            continue;
        };
        for fd_entry in fd_dir.flatten() {
            let Ok(target) = std::fs::read_link(fd_entry.path()) else {
                continue;
            };
            if let Some(inode) = target
                .to_str()
                .and_then(|t| t.strip_prefix("socket:["))
                .and_then(|t| t.strip_suffix(']'))
                .and_then(|t| t.parse::<u64>().ok())
                && inodes.contains(&inode)
            {
                map.entry(inode).or_insert(pid);
            }
        }
    }
    map
}

/// Reads `/proc/<pid>/comm`, trimmed. `None` when unreadable or empty.
fn read_comm(pid: u32) -> Option<String> {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let comm = comm.trim();
    (!comm.is_empty()).then(|| comm.to_string())
}

/// Reads `/proc/<pid>/cmdline` (NUL-separated), joined with spaces and
/// truncated to [`CMD_PREVIEW_MAX`] chars. Empty on read failure.
fn read_cmd_preview(pid: u32) -> String {
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return String::new();
    };
    let joined = raw
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ");
    if joined.chars().count() <= CMD_PREVIEW_MAX {
        return joined;
    }
    let mut preview: String = joined.chars().take(CMD_PREVIEW_MAX).collect();
    preview.push('…');
    preview
}

fn make_item(entry: &PortEntry, score: f32) -> ResultItem {
    ResultItem {
        id: make_item_id(entry.proto, entry.port, entry.pid, &entry.name),
        title: format!("{} — :{}", entry.name, entry.port),
        subtitle: Some(subtitle_for(entry)),
        score,
        provider_id: "port".to_string(),
        icon: Some(IconHint::Named("network-wired".into())),
        actions: actions_for(entry.pid),
    }
}

fn subtitle_for(entry: &PortEntry) -> String {
    let proto = entry.proto.as_str();
    if entry.pid == 0 {
        return format!("unresolved (other user?) · {proto} :{}", entry.port);
    }
    let mut subtitle = format!("PID {} · {proto} :{}", entry.pid, entry.port);
    if !entry.cmd_preview.is_empty() {
        subtitle.push_str(" · ");
        subtitle.push_str(&entry.cmd_preview);
    }
    subtitle
}

/// Action set per row. The explicit `port ` prefix is destructive intent
/// (mirroring the `kill ` prefix rule): SIGTERM is the unflagged default,
/// SIGKILL alone stays flagged. Unresolved rows can't be signalled — they
/// only offer copy-port.
fn actions_for(pid: u32) -> Vec<Action> {
    if pid == 0 {
        return vec![Action::new("copy-port", "Copy port")];
    }
    vec![
        Action::new("sigterm", "Terminate (SIGTERM)"),
        Action::destructive("sigkill", "Force kill (SIGKILL)"),
        Action::new("copy-pid", "Copy PID"),
        Action::new("copy-port", "Copy port"),
    ]
}

fn make_item_id(proto: Proto, port: u16, pid: u32, name: &str) -> String {
    format!("{ID_PREFIX}{}:{port}:{pid}:{name}", proto.as_str())
}

/// Strict parse of `port:<proto>:<port>:<pid>:<name>`. Proto must be one of
/// the fixed set, port a `u16`, pid a `u32`; the name is the remainder and
/// may contain `:`. Hostile or truncated ids yield `None`.
fn parse_item_id(id: &str) -> Option<(Proto, u16, u32, String)> {
    let rest = id.strip_prefix(ID_PREFIX)?;
    let (proto, rest) = rest.split_once(':')?;
    let proto = Proto::parse(proto)?;
    let (port, rest) = rest.split_once(':')?;
    let port = port.parse::<u16>().ok()?;
    let (pid, name) = rest.split_once(':')?;
    let pid = pid.parse::<u32>().ok()?;
    Some((proto, port, pid, name.to_string()))
}

/// Re-verifies that `/proc/<pid>/comm` still matches the recorded name
/// before signalling; a mismatch (or unreadable comm) means the row is
/// stale — the pid may have been recycled — so refresh instead of
/// signalling the wrong process.
fn signal_verified(pid: u32, name: &str, signal: Signal) -> Result<ExecOutcome, ProviderError> {
    match read_comm(pid) {
        Some(comm) if comm == name => send_signal(pid, signal),
        _ => {
            tracing::info!(pid, name, "stale port row; refreshing query");
            Ok(ExecOutcome::RefreshQuery)
        }
    }
}

fn send_signal(pid: u32, signal: Signal) -> Result<ExecOutcome, ProviderError> {
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), signal) {
        // Keep the palette open and re-run the query: the updated list
        // confirms the signal took effect (the port row disappears).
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

    /// Verbatim-format `/proc/net/tcp` lines: a LISTEN (`0A`) row on hex
    /// port 0BB8 (= 3000), an ESTABLISHED (`01`) row that must be skipped,
    /// and a LISTEN row on FFFF (= 65535).
    const TCP_FIXTURE: &str = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 34567 1 0000000000000000 100 0 0 10 0
   1: 0100007F:8124 0100007F:1F90 01 00000000:00000000 00:00000000 00000000  1000        0 34890 1 0000000000000000 20 4 30 10 -1
   2: 00000000:FFFF 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 20123 1 0000000000000000 100 0 0 10 0
";

    /// `/proc/net/udp` lines: an unconnected bound socket (`07`, kept, hex
    /// 14E9 = 5353) and a connected one (`01`, skipped).
    const UDP_FIXTURE: &str = "\
   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops
 1234: 00000000:14E9 00000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 23456 2 0000000000000000 0
 1235: 0100007F:0035 0100007F:B00B 01 00000000:00000000 00:00000000 00000000     0        0 23999 2 0000000000000000 0
";

    /// `/proc/net/tcp6` line — the 32-hex-char address must not confuse the
    /// port split (1F90 = 8080, address is ::1).
    const TCP6_FIXTURE: &str = "\
  sl  local_address                         rem_address                         st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 45678 1 0000000000000000 100 0 0 10 0
";

    fn ctx(term: &str, prefix: Option<Prefix>) -> QueryContext {
        QueryContext {
            query_id: 1,
            raw: term.to_string(),
            term: term.to_string(),
            prefix,
            max_results: 64,
        }
    }

    #[test]
    fn parse_proc_net_keeps_only_tcp_listen_rows() {
        let entries = parse_proc_net(TCP_FIXTURE, Proto::Tcp);
        assert_eq!(
            entries,
            vec![
                SocketEntry {
                    port: 3000, // hex 0BB8
                    proto: Proto::Tcp,
                    inode: 34567,
                },
                SocketEntry {
                    port: 65535,
                    proto: Proto::Tcp,
                    inode: 20123,
                },
            ],
            "header skipped, LISTEN kept, ESTABLISHED dropped"
        );
    }

    #[test]
    fn parse_proc_net_decodes_hex_port_ffff_edge() {
        let entries = parse_proc_net(TCP_FIXTURE, Proto::Tcp);
        assert!(
            entries
                .iter()
                .any(|e| e.port == u16::MAX && e.inode == 20123),
            "FFFF must decode to 65535: {entries:?}"
        );
    }

    #[test]
    fn parse_proc_net_udp_keeps_only_state_07() {
        let entries = parse_proc_net(UDP_FIXTURE, Proto::Udp);
        assert_eq!(
            entries,
            vec![SocketEntry {
                port: 5353, // hex 14E9
                proto: Proto::Udp,
                inode: 23456,
            }],
            "bound-unconnected (07) kept, connected (01) dropped"
        );
    }

    #[test]
    fn parse_proc_net_handles_ipv6_addresses() {
        let entries = parse_proc_net(TCP6_FIXTURE, Proto::Tcp);
        assert_eq!(
            entries,
            vec![SocketEntry {
                port: 8080, // hex 1F90
                proto: Proto::Tcp,
                inode: 45678,
            }]
        );
    }

    #[test]
    fn item_id_round_trips_including_colons_in_names() {
        for (proto, port, pid, name) in [
            (Proto::Tcp, 3000_u16, 1234_u32, "node"),
            (Proto::Udp, u16::MAX, 0, UNRESOLVED_NAME),
            (Proto::Tcp, 80, 1, "web:content:gpu"),
        ] {
            let id = make_item_id(proto, port, pid, name);
            assert_eq!(
                parse_item_id(&id),
                Some((proto, port, pid, name.to_string()))
            );
        }
    }

    #[test]
    fn parse_item_id_rejects_hostile_ids() {
        for id in [
            "",
            "procs:1:x",
            "port:",
            "port:tcp",
            "port:tcp:80",
            "port:tcp:80:1",             // missing name separator
            "port:icmp:80:1:x",          // proto outside the fixed set
            "port:tcp:70000:1:x",        // port overflows u16
            "port:tcp:-1:1:x",           // negative port
            "port:tcp:0BB8:1:x",         // hex port not accepted in ids
            "port:tcp:80:notanum:x",     // pid not numeric
            "port:tcp:80:99999999999:x", // pid overflows u32
        ] {
            assert_eq!(parse_item_id(id), None, "{id:?} should be rejected");
        }
    }

    #[test]
    fn action_sets_for_resolved_and_unresolved_rows() {
        let resolved = actions_for(4242);
        assert_eq!(
            resolved.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["sigterm", "sigkill", "copy-pid", "copy-port"]
        );
        // Explicit `port ` prefix = explicit intent: SIGTERM default and
        // unflagged, SIGKILL alone destructive.
        assert_eq!(
            resolved.iter().map(|a| a.destructive).collect::<Vec<_>>(),
            [false, true, false, false]
        );

        let unresolved = actions_for(0);
        assert_eq!(
            unresolved.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["copy-port"]
        );
        assert!(!unresolved[0].destructive);
    }

    #[tokio::test]
    async fn stale_pid_refreshes_instead_of_erroring() {
        // Pid 4294967294 cannot exist, so the comm re-verification fails
        // and the row is treated as stale.
        let outcome = PortProvider::new()
            .execute(&ExecuteRequest {
                item_id: "port:tcp:80:4294967294:nonexistent".into(),
                action_id: "sigterm".into(),
                provider_id: "port".into(),
                query_id: 1,
            })
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::RefreshQuery);
    }

    #[tokio::test]
    async fn signals_and_copy_pid_rejected_for_unresolved_rows() {
        let provider = PortProvider::new();
        for action in ["sigterm", "sigkill", "copy-pid"] {
            let result = provider
                .execute(&ExecuteRequest {
                    item_id: format!("port:tcp:80:0:{UNRESOLVED_NAME}"),
                    action_id: action.into(),
                    provider_id: "port".into(),
                    query_id: 1,
                })
                .await;
            assert!(
                matches!(result, Err(ProviderError::UnknownItem(_))),
                "{action} on a pid-less row must be rejected, got {result:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn finds_own_listener_by_exact_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local_addr").port();

        let provider = PortProvider::new();
        let items = provider
            .query(
                &ctx(&port.to_string(), Some(Prefix::Port)),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let my_pid = std::process::id();
        let mine: Vec<&ResultItem> = items
            .iter()
            .filter(|item| {
                parse_item_id(&item.id).is_some_and(|(_, p, pid, _)| p == port && pid == my_pid)
            })
            .collect();
        assert_eq!(mine.len(), 1, "expected exactly our listener: {items:?}");
        let item = mine[0];

        // The recorded name is /proc/<pid>/comm; compare against our own.
        let comm = std::fs::read_to_string("/proc/self/comm").expect("read own comm");
        let comm = comm.trim();
        assert!(
            item.title.contains(comm),
            "title {:?} should contain comm {comm:?}",
            item.title
        );
        assert!(item.title.contains(&format!(":{port}")));
        let subtitle = item.subtitle.as_deref().unwrap();
        assert!(
            subtitle.contains(&format!("PID {my_pid}")) && subtitle.contains("tcp"),
            "subtitle was {subtitle:?}"
        );
        assert_eq!(item.actions[0].id, "sigterm");
        assert!(!item.actions[0].destructive);

        // Execute path: never signal ourselves — copy-port is enough to
        // prove dispatch works on a live row.
        let outcome = provider
            .execute(&ExecuteRequest {
                item_id: item.id.clone(),
                action_id: "copy-port".into(),
                provider_id: "port".into(),
                query_id: 1,
            })
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::CopyToClipboard(port.to_string()));
        drop(listener);
    }
}
