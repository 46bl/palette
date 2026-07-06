//! SSH hosts provider (`ssh <query>`).
//!
//! Enumerates concrete `Host` aliases from `~/.ssh/config` (parsed with
//! `ssh2-config`, `Include` directives followed), resolves HostName / User /
//! Port per alias, and offers connect-in-terminal plus copy actions. The
//! file is re-read lazily: one cheap stat per query, reload only when the
//! mtime changed. A missing config file yields an empty host list, never an
//! error.
//!
//! Alias management lives inside the same prefix: `ssh new <dest> <alias>`
//! (synonym `add`) and `ssh remove <alias>` (synonym `rm`). Palette-created
//! aliases live in a fully palette-owned `~/.ssh/palette_config`, wired into
//! the main config via a single prepended `Include` line. The user's own
//! config is never edited beyond that one idempotent prepend; palette_config
//! rewrites are atomic (`.tmp` + rename, never truncate-in-place), and only
//! aliases defined there are removable.
//!
//! Security posture:
//! - Only alias / hostname / user / port ever leave this module — never
//!   identity files, proxy commands, or any other config material.
//! - "connect" passes *only the alias* to ssh; OpenSSH itself resolves
//!   ProxyJump, identities, etc. Spawning is argv-based with no shell
//!   anywhere (see [`palette_platform::terminal`]).
//! - Aliases with a leading `-` (would parse as ssh flags) are dropped at
//!   enumeration time, and the terminal layer independently rejects them.
//! - Management fields (alias / host / user / port) are charset-allowlisted
//!   before any file write and re-validated at execute time (item ids
//!   round-trip through the UI), so config-file injection via crafted
//!   fields — newlines, whitespace, wildcards, option syntax — cannot reach
//!   the ssh config.

use std::collections::HashSet;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use async_trait::async_trait;
use ssh2_config::{ParseRule, SshConfig};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use palette_core::fuzzy::fuzzy_score;
use palette_core::{
    Action, ExecOutcome, ExecuteRequest, IconHint, Prefix, Provider, ProviderError, QueryContext,
    ResultItem,
};
use palette_platform::terminal;

/// Item-id namespace: `"ssh:<alias>"`. Management rows use the reserved
/// sub-namespaces `ssh:new:…`, `ssh:rm:…`, and `ssh:help` — all of which
/// are impossible aliases (management words are rejected as alias names).
const ID_PREFIX: &str = "ssh:";

/// Palette-owned config fragment, sibling of the main config.
const MANAGED_FILE: &str = "palette_config";

const MANAGED_HEADER: &str = "# Managed by palette — edit via `ssh new` / `ssh remove`\n";

/// Words that introduce management commands (and are therefore not usable
/// as alias names).
const MANAGEMENT_WORDS: &[&str] = &["new", "add", "remove", "rm"];

/// One concrete host entry resolved from the ssh config.
pub struct SshHost {
    alias: String,
    hostname: Option<String>,
    user: Option<String>,
    port: Option<u16>,
}

impl SshHost {
    /// `user@hostname:port` with missing parts omitted (no user → just the
    /// hostname, no port → no `:port`). Without a HostName the subtitle is
    /// `"(no HostName)"` — OpenSSH would connect to the alias itself.
    fn subtitle(&self) -> String {
        let Some(hostname) = &self.hostname else {
            return "(no HostName)".to_string();
        };
        let user_at = self
            .user
            .as_deref()
            .map(|user| format!("{user}@"))
            .unwrap_or_default();
        match self.port {
            Some(port) => format!("{user_at}{hostname}:{port}"),
            None => format!("{user_at}{hostname}"),
        }
    }

    /// Effective destination host: explicit HostName, else the alias (which
    /// is what OpenSSH connects to when no HostName is configured).
    fn effective_host(&self) -> &str {
        self.hostname.as_deref().unwrap_or(&self.alias)
    }

    /// `user@host` for the copy-dest action; just `host` without a user.
    fn destination(&self) -> String {
        match &self.user {
            Some(user) => format!("{user}@{}", self.effective_host()),
            None => self.effective_host().to_string(),
        }
    }
}

/// Cached enumeration plus the config mtime it was loaded under. `loaded`
/// distinguishes "never read" from "read, file was missing" (both have
/// `mtime == None`).
#[derive(Default)]
struct HostCache {
    loaded: bool,
    /// (main config mtime, palette_config mtime) at load time.
    mtimes: (Option<SystemTime>, Option<SystemTime>),
    hosts: Vec<SshHost>,
}

pub struct SshProvider {
    config_path: PathBuf,
    /// Palette-owned fragment next to the main config; the only file the
    /// palette ever rewrites.
    managed_path: PathBuf,
    hosts: RwLock<HostCache>,
}

impl SshProvider {
    /// Provider over `~/.ssh/config`.
    pub fn new() -> Self {
        let home = std::env::home_dir().or_else(|| std::env::var_os("HOME").map(PathBuf::from));
        let config_path = home
            .map(|home| home.join(".ssh").join("config"))
            // No home dir at all: point at a path that will never exist and
            // let the missing-file tolerance yield an empty host list.
            .unwrap_or_else(|| PathBuf::from("/nonexistent/.ssh/config"));
        Self::with_path(config_path)
    }

    /// Provider over an explicit config path (tests). The managed fragment
    /// is always the config's sibling `palette_config`.
    pub fn with_path(path: PathBuf) -> Self {
        let managed_path = path
            .parent()
            .map(|dir| dir.join(MANAGED_FILE))
            .unwrap_or_else(|| PathBuf::from(MANAGED_FILE));
        Self {
            config_path: path,
            managed_path,
            hosts: RwLock::new(HostCache::default()),
        }
    }

    /// Drop the cache so the next query reloads regardless of mtimes
    /// (called after every alias mutation).
    async fn invalidate(&self) {
        self.hosts.write().await.loaded = false;
    }

    /// Reload the host list iff the config mtime changed since the last
    /// load. Mtime-preserving rewrites are not detected — acceptable for a
    /// file edited by humans; the next real save reloads.
    async fn ensure_fresh(&self) -> Result<(), ProviderError> {
        let stat = |path: &Path| {
            std::fs::metadata(path)
                .ok()
                .and_then(|meta| meta.modified().ok())
        };
        // Both files matter: the managed fragment is reached via Include,
        // so editing it does not touch the main config's mtime.
        let mtimes = (stat(&self.config_path), stat(&self.managed_path));
        {
            let cache = self.hosts.read().await;
            if cache.loaded && cache.mtimes == mtimes {
                return Ok(());
            }
        }
        let path = self.config_path.clone();
        let managed = self.managed_path.clone();
        let hosts = tokio::task::spawn_blocking(move || load_hosts(&path, &managed))
            .await
            .map_err(|err| ProviderError::Unavailable(format!("ssh config load failed: {err}")))?;
        let mut cache = self.hosts.write().await;
        cache.loaded = true;
        cache.mtimes = mtimes;
        cache.hosts = hosts;
        Ok(())
    }
}

impl Default for SshProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse the config and enumerate concrete host aliases with their resolved
/// parameters. Missing or unparsable files yield an empty list: the palette
/// must keep working without an ssh setup.
fn load_hosts(path: &Path, managed_path: &Path) -> Vec<SshHost> {
    let mut hosts = load_config_hosts(path);
    // Merge the palette-owned fragment directly. ssh2-config resolves the
    // relative `Include palette_config` against the CWD, not ~/.ssh (real
    // OpenSSH resolves it against ~/.ssh, so `ssh <alias>` works), so we
    // enumerate our own file ourselves to keep the palette's list truthful.
    let mut seen: HashSet<String> = hosts.iter().map(|h| h.alias.clone()).collect();
    for (alias, lines) in managed_blocks(managed_path) {
        if !seen.insert(alias.clone()) {
            continue;
        }
        hosts.push(managed_block_to_host(alias, &lines));
    }
    hosts
}

/// Turn a parsed `palette_config` block into an [`SshHost`]. Only the four
/// fields the palette writes are recognized.
fn managed_block_to_host(alias: String, lines: &[String]) -> SshHost {
    let mut hostname = None;
    let mut user = None;
    let mut port = None;
    for line in lines {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("HostName ") {
            hostname = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("User ") {
            user = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("Port ") {
            port = v.trim().parse().ok();
        }
    }
    SshHost {
        alias,
        hostname,
        user,
        port,
    }
}

fn load_config_hosts(path: &Path) -> Vec<SshHost> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut reader = std::io::BufReader::new(file);
    // ALLOW_UNKNOWN_FIELDS: real-world configs use options this crate does
    // not model; STRICT would reject the whole file over one of them.
    let config = match SshConfig::default().parse(&mut reader, ParseRule::ALLOW_UNKNOWN_FIELDS) {
        Ok(config) => config,
        Err(err) => {
            tracing::warn!("failed to parse ssh config {}: {err}", path.display());
            return Vec::new();
        }
    };

    let mut seen = HashSet::new();
    let mut hosts = Vec::new();
    for host in config.get_hosts() {
        for clause in &host.pattern {
            let alias = clause.pattern.as_str();
            if clause.negated                       // `!pattern` exclusions
                || alias.is_empty()
                || alias.contains('*')              // wildcard patterns are
                || alias.contains('?')              //   not connectable hosts
                || alias.starts_with('-')           // would parse as ssh flag
                || !seen.insert(alias.to_string())
            {
                continue;
            }
            // Resolve through the full pattern-merge logic so `Host *`
            // fallbacks (e.g. a global User) apply like OpenSSH would.
            let params = config.query(alias);
            hosts.push(SshHost {
                alias: alias.to_string(),
                hostname: params.host_name,
                user: params.user,
                port: params.port,
            });
        }
    }
    hosts
}

/// A parsed `ssh new <destination> <alias>` request.
#[derive(Clone, Debug, PartialEq)]
struct NewAlias {
    alias: String,
    user: Option<String>,
    host: String,
    port: Option<u16>,
}

impl NewAlias {
    fn summary(&self) -> String {
        let user_at = self
            .user
            .as_deref()
            .map(|user| format!("{user}@"))
            .unwrap_or_default();
        match self.port {
            Some(port) => format!("{user_at}{}:{port}", self.host),
            None => format!("{user_at}{}", self.host),
        }
    }

    /// Item id with the host LAST so IPv6 colons survive the split:
    /// `ssh:new:<alias>:<user-or->:<port-or-0>:<host>`.
    fn encode_id(&self) -> String {
        format!(
            "ssh:new:{}:{}:{}:{}",
            self.alias,
            self.user.as_deref().unwrap_or("-"),
            self.port.unwrap_or(0),
            self.host,
        )
    }

    /// Strict inverse of [`Self::encode_id`]; every field is re-validated
    /// because the id round-trips through the UI.
    fn decode_id(id: &str) -> Option<Self> {
        let rest = id.strip_prefix("ssh:new:")?;
        let mut fields = rest.splitn(3, ':');
        let alias = fields.next()?;
        let user = fields.next()?;
        let (port, host) = fields.next()?.split_once(':')?;
        let user = match user {
            "-" => None,
            other => Some(other.to_string()),
        };
        let port = match port {
            "0" => None,
            other => Some(other.parse::<u16>().ok().filter(|&p| p > 0)?),
        };
        let candidate = Self {
            alias: alias.to_string(),
            user,
            host: host.to_string(),
            port,
        };
        candidate.validate().ok()?;
        Some(candidate)
    }

    fn validate(&self) -> Result<(), String> {
        validate_alias(&self.alias)?;
        validate_host(&self.host)?;
        if let Some(user) = &self.user {
            validate_user(user)?;
        }
        Ok(())
    }
}

/// `^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$`, minus the management words. The
/// charset excludes whitespace, wildcards, and newlines by construction, so
/// a valid alias can never smuggle config syntax.
fn validate_alias(alias: &str) -> Result<(), String> {
    if MANAGEMENT_WORDS.contains(&alias) {
        return Err(format!(
            "'{alias}' is a management word, not a usable alias"
        ));
    }
    let mut chars = alias.chars();
    let valid = alias.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid alias '{alias}' (letters, digits, . _ -; must start alphanumeric)"
        ))
    }
}

/// Hostname (`[A-Za-z0-9][A-Za-z0-9.-]{0,253}`) or bare IPv6
/// (`[0-9A-Fa-f:]+` with at least one colon).
fn validate_host(host: &str) -> Result<(), String> {
    let mut chars = host.chars();
    let hostname_ok = host.len() <= 254
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
    let ipv6_ok = host.contains(':')
        && !host.is_empty()
        && host.chars().all(|c| c.is_ascii_hexdigit() || c == ':');
    if hostname_ok || ipv6_ok {
        Ok(())
    } else {
        Err(format!("invalid host '{host}'"))
    }
}

/// `^[A-Za-z0-9._][A-Za-z0-9._-]{0,31}$`.
fn validate_user(user: &str) -> Result<(), String> {
    let mut chars = user.chars();
    let valid = user.len() <= 32
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_'))
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid {
        Ok(())
    } else {
        Err(format!("invalid user '{user}'"))
    }
}

/// Parse `host`, `user@host`, `user@host:port`, `user@[v6::1]:port`, and
/// bare-IPv6 `user@fe80::1` (no port split without brackets).
fn parse_destination(dest: &str) -> Result<(Option<String>, String, Option<u16>), String> {
    let (user, rest) = match dest.split_once('@') {
        Some((user, rest)) => {
            validate_user(user)?;
            (Some(user.to_string()), rest)
        }
        None => (None, dest),
    };
    if rest.is_empty() {
        return Err("missing host".into());
    }

    let (host, port) = if let Some(bracketed) = rest.strip_prefix('[') {
        // "[v6]" or "[v6]:port"
        let (inner, after) = bracketed
            .split_once(']')
            .ok_or_else(|| "unclosed '[' in host".to_string())?;
        let port = match after {
            "" => None,
            other => {
                Some(parse_port(other.strip_prefix(':').ok_or_else(|| {
                    format!("unexpected text after ']': '{other}'")
                })?)?)
            }
        };
        (inner.to_string(), port)
    } else if let Some((head, tail)) = rest.rsplit_once(':') {
        if !head.contains(':') && tail.chars().all(|c| c.is_ascii_digit()) && !tail.is_empty() {
            (head.to_string(), Some(parse_port(tail)?))
        } else {
            // Bare IPv6 (multiple colons) — the whole thing is the host.
            (rest.to_string(), None)
        }
    } else {
        (rest.to_string(), None)
    };
    validate_host(&host)?;
    Ok((user, host, port))
}

fn parse_port(text: &str) -> Result<u16, String> {
    text.parse::<u16>()
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| format!("invalid port '{text}' (1–65535)"))
}

/// What an `ssh <term>` beginning with a management word means.
#[derive(Debug, PartialEq)]
enum Manage {
    Create(NewAlias),
    Remove(String),
    Error(String),
}

/// Recognize a management command; `None` means ordinary host search.
fn parse_manage(term: &str) -> Option<Manage> {
    let mut words = term.split_whitespace();
    let verb = words.next()?;
    match verb {
        "new" | "add" => Some(match (words.next(), words.next(), words.next()) {
            (Some(dest), Some(alias), None) => {
                match (parse_destination(dest), validate_alias(alias)) {
                    (Ok((user, host, port)), Ok(())) => Manage::Create(NewAlias {
                        alias: alias.to_string(),
                        user,
                        host,
                        port,
                    }),
                    (Err(reason), _) | (_, Err(reason)) => Manage::Error(reason),
                }
            }
            (None, ..) | (Some(_), None, _) => {
                Manage::Error("usage: ssh new <user@host[:port]> <alias>".into())
            }
            (.., Some(extra)) => Manage::Error(format!("unexpected extra argument '{extra}'")),
        }),
        "remove" | "rm" => Some(match (words.next(), words.next()) {
            (Some(alias), None) => Manage::Remove(alias.to_string()),
            (None, _) => Manage::Error("usage: ssh remove <alias>".into()),
            (_, Some(extra)) => Manage::Error(format!("unexpected extra argument '{extra}'")),
        }),
        _ => None,
    }
}

// ---- palette_config file operations (all writes are palette-owned) ----

/// Aliases currently defined in the managed fragment, in file order.
fn managed_blocks(path: &Path) -> Vec<(String, Vec<String>)> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut blocks: Vec<(String, Vec<String>)> = Vec::new();
    for line in text.lines() {
        if let Some(alias) = line.strip_prefix("Host ") {
            blocks.push((alias.trim().to_string(), vec![line.to_string()]));
        } else if let Some((_, lines)) = blocks.last_mut()
            && !line.trim().is_empty()
        {
            lines.push(line.to_string());
        }
        // Header/comment lines before the first block are regenerated on
        // every rewrite; nothing user-authored lives in this file.
    }
    blocks
}

/// Atomically rewrite the managed fragment (0600, tmp + rename).
fn write_managed(path: &Path, blocks: &[(String, Vec<String>)]) -> Result<(), String> {
    let mut content = String::from(MANAGED_HEADER);
    for (_, lines) in blocks {
        content.push('\n');
        for line in lines {
            content.push_str(line);
            content.push('\n');
        }
    }
    let tmp = path.with_extension("tmp");
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        file.write_all(content.as_bytes())
            .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        // Pre-existing tmp files keep their old mode; enforce.
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))
}

/// Does this config line include the palette fragment? Tolerates leading
/// whitespace, case, and `~/.ssh/`-style or absolute paths.
fn is_palette_include(line: &str) -> bool {
    let trimmed = line.trim();
    // "Include" must be its own keyword: followed by whitespace, not part
    // of a longer token like "IncludeX".
    let Some(rest) = trimmed
        .get(..7)
        .filter(|head| head.eq_ignore_ascii_case("include"))
    else {
        return false;
    };
    let _ = rest;
    let after = &trimmed[7..];
    if !after.starts_with(char::is_whitespace) {
        return false;
    }
    after
        .split_whitespace()
        .any(|arg| arg == MANAGED_FILE || arg.ends_with(&format!("/{MANAGED_FILE}")))
}

/// Create `~/.ssh` (0700) and the main config (0600) as needed, and make
/// sure the config includes the palette fragment — prepended, because
/// `Include` must sit above the first `Host` block to apply globally.
/// Idempotent; the user's own content is never otherwise modified.
fn ensure_include(ssh_dir: &Path, config_path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(ssh_dir).map_err(|e| format!("cannot create ~/.ssh: {e}"))?;
    let _ = std::fs::set_permissions(ssh_dir, std::fs::Permissions::from_mode(0o700));

    let existing = std::fs::read_to_string(config_path).unwrap_or_default();
    if existing.lines().any(is_palette_include) {
        return Ok(());
    }
    let content = format!("Include {MANAGED_FILE}\n\n{existing}");
    let tmp = config_path.with_extension("palette-tmp");
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        file.write_all(content.as_bytes())
            .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, config_path)
        .map_err(|e| format!("cannot replace {}: {e}", config_path.display()))
}

/// Insert or replace one alias block in the managed fragment.
fn upsert_managed_alias(path: &Path, new: &NewAlias) -> Result<(), String> {
    let mut lines = vec![format!("Host {}", new.alias)];
    lines.push(format!("    HostName {}", new.host));
    if let Some(user) = &new.user {
        lines.push(format!("    User {user}"));
    }
    if let Some(port) = new.port {
        lines.push(format!("    Port {port}"));
    }
    let mut blocks = managed_blocks(path);
    match blocks.iter_mut().find(|(alias, _)| *alias == new.alias) {
        Some((_, existing)) => *existing = lines,
        None => blocks.push((new.alias.clone(), lines)),
    }
    write_managed(path, &blocks)
}

/// Remove one alias block; false when it was not there.
fn remove_managed_alias(path: &Path, alias: &str) -> Result<bool, String> {
    let mut blocks = managed_blocks(path);
    let before = blocks.len();
    blocks.retain(|(name, _)| name != alias);
    if blocks.len() == before {
        return Ok(false);
    }
    write_managed(path, &blocks)?;
    Ok(true)
}

fn help_row(message: String) -> ResultItem {
    ResultItem {
        id: "ssh:help".into(),
        title: message,
        subtitle: Some("ssh new <user@host[:port]> <alias> · ssh remove <alias>".into()),
        score: 1.0,
        provider_id: "ssh".into(),
        icon: Some(IconHint::Named("dialog-information".into())),
        actions: vec![Action::new("noop", "Dismiss")],
    }
}

#[async_trait]
impl Provider for SshProvider {
    fn id(&self) -> &'static str {
        "ssh"
    }

    fn prefixes(&self) -> &'static [Prefix] {
        &[Prefix::Ssh]
    }

    fn weight(&self, _prefix: Option<Prefix>) -> f32 {
        0.85
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        _cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        self.ensure_fresh().await?;
        let cache = self.hosts.read().await;

        // Management commands: `ssh new|add <dest> <alias>`, `ssh remove|rm
        // <alias>`. Any other first token falls through to host search.
        if let Some(manage) = parse_manage(&ctx.term) {
            let managed: HashSet<String> = managed_blocks(&self.managed_path)
                .into_iter()
                .map(|(alias, _)| alias)
                .collect();
            let item = match manage {
                Manage::Error(reason) => help_row(reason),
                Manage::Create(new) => {
                    let exists_unmanaged = cache.hosts.iter().any(|h| h.alias == new.alias)
                        && !managed.contains(&new.alias);
                    if exists_unmanaged {
                        help_row(format!(
                            "'{}' is defined in your ssh config — edit it manually",
                            new.alias
                        ))
                    } else {
                        let verb = if managed.contains(&new.alias) {
                            "Update"
                        } else {
                            "Create"
                        };
                        ResultItem {
                            id: new.encode_id(),
                            title: format!("{verb} SSH alias '{}' → {}", new.alias, new.summary()),
                            subtitle: Some(format!(
                                "Writes to ~/.ssh/{MANAGED_FILE} (included from your config)"
                            )),
                            score: 1.0,
                            provider_id: "ssh".into(),
                            icon: Some(IconHint::Named("list-add".into())),
                            actions: vec![Action::new("create", "Save alias")],
                        }
                    }
                }
                Manage::Remove(alias) => {
                    if managed.contains(&alias) {
                        ResultItem {
                            id: format!("ssh:rm:{alias}"),
                            title: format!("Remove SSH alias '{alias}'"),
                            subtitle: cache
                                .hosts
                                .iter()
                                .find(|h| h.alias == alias)
                                .map(|h| h.subtitle()),
                            score: 1.0,
                            provider_id: "ssh".into(),
                            icon: Some(IconHint::Named("list-remove".into())),
                            actions: vec![Action::destructive("remove", "Remove alias")],
                        }
                    } else if cache.hosts.iter().any(|h| h.alias == alias) {
                        help_row(format!(
                            "'{alias}' is defined in your ssh config — edit it manually"
                        ))
                    } else {
                        help_row(format!("no alias named '{alias}'"))
                    }
                }
            };
            return Ok(vec![item]);
        }

        let mut items = Vec::new();
        for host in &cache.hosts {
            let score = if ctx.term.is_empty() {
                1.0 // empty term lists every host
            } else {
                let alias_score = fuzzy_score(&ctx.term, &host.alias);
                let hostname_score = host
                    .hostname
                    .as_deref()
                    .and_then(|hostname| fuzzy_score(&ctx.term, hostname));
                match (alias_score, hostname_score) {
                    (Some(a), Some(h)) => a.max(h),
                    (Some(a), None) => a,
                    (None, Some(h)) => h,
                    (None, None) => continue,
                }
            };
            items.push(ResultItem {
                id: format!("{ID_PREFIX}{}", host.alias),
                title: host.alias.clone(),
                subtitle: Some(host.subtitle()),
                score,
                provider_id: "ssh".to_string(),
                icon: Some(IconHint::Named("network-server".into())),
                actions: vec![
                    Action::new("connect", "Connect in terminal"),
                    Action::new("copy-dest", "Copy user@host"),
                    Action::new("copy-host", "Copy hostname"),
                ],
            });
        }
        items.sort_by(|a, b| b.score.total_cmp(&a.score));
        items.truncate(ctx.max_results);
        Ok(items)
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        if req.item_id == "ssh:help" {
            return Ok(ExecOutcome::KeepOpen);
        }
        if req.item_id.starts_with("ssh:new:") {
            // decode_id re-validates every field: the id round-tripped
            // through the UI and must not be able to smuggle config syntax.
            let new = NewAlias::decode_id(&req.item_id)
                .ok_or_else(|| ProviderError::UnknownItem(req.item_id.clone()))?;
            if req.action_id != "create" {
                return Err(ProviderError::UnknownItem(req.action_id.clone()));
            }
            let ssh_dir = self
                .config_path
                .parent()
                .ok_or_else(|| ProviderError::Exec("config path has no parent".into()))?;
            ensure_include(ssh_dir, &self.config_path).map_err(ProviderError::Exec)?;
            upsert_managed_alias(&self.managed_path, &new).map_err(ProviderError::Exec)?;
            self.invalidate().await;
            tracing::info!(alias = %new.alias, dest = %new.summary(), "ssh alias saved");
            return Ok(ExecOutcome::HideWindow);
        }
        if let Some(alias) = req.item_id.strip_prefix("ssh:rm:") {
            if req.action_id != "remove" {
                return Err(ProviderError::UnknownItem(req.action_id.clone()));
            }
            validate_alias(alias).map_err(|_| ProviderError::UnknownItem(req.item_id.clone()))?;
            let removed =
                remove_managed_alias(&self.managed_path, alias).map_err(ProviderError::Exec)?;
            self.invalidate().await;
            if !removed {
                return Err(ProviderError::Exec(format!(
                    "'{alias}' is not palette-managed"
                )));
            }
            tracing::info!(alias, "ssh alias removed");
            return Ok(ExecOutcome::RefreshQuery);
        }

        let Some(alias) = req.item_id.strip_prefix(ID_PREFIX) else {
            return Err(ProviderError::UnknownItem(req.item_id.clone()));
        };
        // Look up in the current snapshot: execute always follows a query
        // that produced the item, so no reload here.
        let cache = self.hosts.read().await;
        let Some(host) = cache.hosts.iter().find(|host| host.alias == alias) else {
            return Err(ProviderError::UnknownItem(req.item_id.clone()));
        };
        match req.action_id.as_str() {
            "connect" => {
                // Only the alias crosses this boundary; ssh resolves
                // everything else (ProxyJump, identities, …) itself.
                let cmd = terminal::ssh_command(&host.alias).map_err(|err| match &err {
                    terminal::TerminalError::NoTerminal => {
                        ProviderError::Unavailable(err.to_string())
                    }
                    _ => ProviderError::Exec(err.to_string()),
                })?;
                terminal::spawn(&cmd).map_err(|err| ProviderError::Exec(err.to_string()))?;
                Ok(ExecOutcome::HideWindow)
            }
            "copy-dest" => Ok(ExecOutcome::CopyToClipboard(host.destination())),
            "copy-host" => Ok(ExecOutcome::CopyToClipboard(
                host.effective_host().to_string(),
            )),
            _ => Err(ProviderError::UnknownItem(format!(
                "{}/{}",
                req.item_id, req.action_id
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn ctx(term: &str) -> QueryContext {
        QueryContext {
            query_id: 1,
            raw: format!("ssh {term}"),
            term: term.to_string(),
            prefix: Some(Prefix::Ssh),
            max_results: 32,
        }
    }

    /// Provider over a config written into a fresh tempdir. The tempdir is
    /// returned to keep it alive for the test's duration.
    fn provider_with(config: &str) -> (tempfile::TempDir, SshProvider) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        std::fs::write(&path, config).unwrap();
        (dir, SshProvider::with_path(path))
    }

    async fn titles(provider: &SshProvider, term: &str) -> Vec<String> {
        provider
            .query(&ctx(term), CancellationToken::new())
            .await
            .unwrap()
            .into_iter()
            .map(|item| item.title)
            .collect()
    }

    #[tokio::test]
    async fn wildcard_negated_and_dash_patterns_are_skipped() {
        let (_dir, provider) = provider_with(
            "Host *\n    User fallback\n\
             Host web-?\n    HostName web.example.com\n\
             Host !prod bastion\n    HostName bastion.example.com\n\
             Host -dashed\n    HostName evil.example.com\n\
             Host alpha\n    HostName alpha.example.com\n",
        );
        let mut listed = titles(&provider, "").await;
        listed.sort();
        // `bastion` survives from the `!prod bastion` line (concrete clause);
        // `!prod`, `*`, `web-?`, and `-dashed` are all skipped.
        assert_eq!(listed, ["alpha", "bastion"]);
    }

    #[test]
    fn subtitle_formatting_variants() {
        let host = |hostname: Option<&str>, user: Option<&str>, port: Option<u16>| SshHost {
            alias: "a".into(),
            hostname: hostname.map(Into::into),
            user: user.map(Into::into),
            port,
        };
        let full = host(Some("h.example.com"), Some("root"), Some(2222));
        assert_eq!(full.subtitle(), "root@h.example.com:2222");
        assert_eq!(
            host(Some("h.example.com"), None, Some(22)).subtitle(),
            "h.example.com:22"
        );
        assert_eq!(
            host(Some("h.example.com"), Some("root"), None).subtitle(),
            "root@h.example.com"
        );
        assert_eq!(
            host(Some("h.example.com"), None, None).subtitle(),
            "h.example.com"
        );
        assert_eq!(
            host(None, Some("root"), Some(22)).subtitle(),
            "(no HostName)"
        );
        // copy-dest / copy-host fall back to the alias without a HostName.
        assert_eq!(host(None, Some("root"), None).destination(), "root@a");
        assert_eq!(full.destination(), "root@h.example.com");
        assert_eq!(full.effective_host(), "h.example.com");
        assert_eq!(host(None, None, None).effective_host(), "a");
    }

    #[tokio::test]
    async fn query_fuzzy_filters_on_alias_and_hostname() {
        let (_dir, provider) = provider_with(
            "Host alpha\n    HostName alpha.example.com\n\
             Host beta\n    HostName beta.example.com\n\
             Host web1\n    HostName grafana.internal\n",
        );
        assert_eq!(titles(&provider, "alp").await, ["alpha"]);
        // Matches only via the hostname, not the alias.
        assert_eq!(titles(&provider, "graf").await, ["web1"]);
        assert!(titles(&provider, "zzz").await.is_empty());
        // Empty term lists everything with a neutral score.
        let all = provider
            .query(&ctx(""), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(all.len(), 3);
        assert!(all.iter().all(|item| item.score == 1.0));
    }

    #[tokio::test]
    async fn result_items_have_expected_shape() {
        let (_dir, provider) = provider_with("Host alpha\n    HostName alpha.example.com\n");
        let items = provider
            .query(&ctx(""), CancellationToken::new())
            .await
            .unwrap();
        let item = &items[0];
        assert_eq!(item.id, "ssh:alpha");
        assert_eq!(item.provider_id, "ssh");
        assert_eq!(item.icon, Some(IconHint::Named("network-server".into())));
        let action_ids: Vec<&str> = item.actions.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(action_ids, ["connect", "copy-dest", "copy-host"]);
    }

    #[tokio::test]
    async fn execute_copy_dest_and_copy_host() {
        let (_dir, provider) = provider_with(
            "Host alpha\n    HostName alpha.example.com\n    User alice\n    Port 2222\n",
        );
        // Populate the snapshot execute() reads from.
        provider
            .query(&ctx(""), CancellationToken::new())
            .await
            .unwrap();

        let exec = |action: &str| ExecuteRequest {
            item_id: "ssh:alpha".into(),
            action_id: action.into(),
            provider_id: "ssh".into(),
            query_id: 1,
        };
        assert_eq!(
            provider.execute(&exec("copy-dest")).await.unwrap(),
            ExecOutcome::CopyToClipboard("alice@alpha.example.com".into())
        );
        assert_eq!(
            provider.execute(&exec("copy-host")).await.unwrap(),
            ExecOutcome::CopyToClipboard("alpha.example.com".into())
        );
    }

    #[tokio::test]
    async fn execute_unknown_item_or_action_errors() {
        let (_dir, provider) = provider_with("Host alpha\n    HostName alpha.example.com\n");
        provider
            .query(&ctx(""), CancellationToken::new())
            .await
            .unwrap();

        for (item_id, action_id) in [
            ("ssh:nope", "connect"),        // unknown alias
            ("calc:4", "connect"),          // foreign id namespace
            ("ssh:alpha", "self-destruct"), // unknown action
        ] {
            let result = provider
                .execute(&ExecuteRequest {
                    item_id: item_id.into(),
                    action_id: action_id.into(),
                    provider_id: "ssh".into(),
                    query_id: 1,
                })
                .await;
            assert!(
                matches!(result, Err(ProviderError::UnknownItem(_))),
                "{item_id}/{action_id} should be UnknownItem"
            );
        }
    }

    #[tokio::test]
    async fn missing_config_file_yields_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        let provider = SshProvider::with_path(dir.path().join("does-not-exist"));
        assert!(titles(&provider, "").await.is_empty());
    }

    #[test]
    fn destination_parsing_table() {
        let ok = |dest: &str| parse_destination(dest).unwrap();
        assert_eq!(ok("192.168.1.50"), (None, "192.168.1.50".into(), None));
        assert_eq!(
            ok("alice@192.168.1.50"),
            (Some("alice".into()), "192.168.1.50".into(), None)
        );
        assert_eq!(
            ok("alice@host.example.com:2222"),
            (Some("alice".into()), "host.example.com".into(), Some(2222))
        );
        assert_eq!(
            ok("alice@[fe80::1]:2222"),
            (Some("alice".into()), "fe80::1".into(), Some(2222))
        );
        // Bare IPv6: colons everywhere, so no port split without brackets.
        assert_eq!(
            ok("alice@fe80::1"),
            (Some("alice".into()), "fe80::1".into(), None)
        );
        assert_eq!(ok("[::1]"), (None, "::1".into(), None));

        for bad in [
            "",
            "@host",
            "alice@",
            "alice@host:0",
            "alice@host:70000",
            "alice@host:22x",
            "alice@[::1",
            "alice@[::1]x",
            "bad user@host", // never reachable via split_whitespace, but the parser rejects too
            "alice@-host",
            "al ice@host",
        ] {
            assert!(
                parse_destination(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn field_validation_tables() {
        for good in ["homeserver", "web-1", "a", "my.host_2", "0box"] {
            assert!(validate_alias(good).is_ok(), "{good:?}");
        }
        for bad in [
            "",
            "-lead",
            "has space",
            "star*",
            "quest?",
            "new",
            "add",
            "remove",
            "rm",
            "semi;colon",
            "new\nProxyCommand evil",
        ] {
            assert!(validate_alias(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(validate_alias(&"x".repeat(64)).is_ok());
        assert!(validate_alias(&"x".repeat(65)).is_err());

        for bad in ["", "-host", "host name", "host\nPort 1", "host;x"] {
            assert!(validate_host(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(validate_host("fe80::1").is_ok());
        assert!(validate_user("alice").is_ok());
        assert!(validate_user("_svc-user.2").is_ok());
        assert!(validate_user("bad user").is_err());
    }

    #[test]
    fn manage_grammar() {
        assert_eq!(parse_manage("homeserver"), None, "plain search untouched");
        assert!(matches!(
            parse_manage("new alice@192.168.1.50 homeserver"),
            Some(Manage::Create(_))
        ));
        assert!(matches!(
            parse_manage("add alice@h.example.com:2222 web"),
            Some(Manage::Create(_))
        ));
        assert!(matches!(parse_manage("remove web"), Some(Manage::Remove(a)) if a == "web"));
        assert!(matches!(parse_manage("rm web"), Some(Manage::Remove(_))));
        for err in [
            "new",
            "new onlydest",
            "new dest alias extra",
            "new alice@host bad*alias",
            "new alice@host new",
            "remove",
            "remove a b",
        ] {
            assert!(
                matches!(parse_manage(err), Some(Manage::Error(_))),
                "{err:?} should be a usage error"
            );
        }
    }

    #[test]
    fn new_alias_id_round_trip_and_hostile_rejection() {
        for new in [
            NewAlias {
                alias: "homeserver".into(),
                user: Some("alice".into()),
                host: "192.168.1.50".into(),
                port: Some(2222),
            },
            NewAlias {
                alias: "v6".into(),
                user: None,
                host: "fe80::1".into(),
                port: None,
            },
        ] {
            let id = new.encode_id();
            assert_eq!(NewAlias::decode_id(&id), Some(new), "{id}");
        }
        for hostile in [
            "ssh:new:x:-:0:host\nProxyCommand evil",
            "ssh:new:bad alias:-:0:host",
            "ssh:new:x:-:99999:host",
            "ssh:new:x:bad user:0:host",
            "ssh:new:new:-:0:host",
            "ssh:new:x:-:0:",
            "ssh:new:x",
        ] {
            assert_eq!(NewAlias::decode_id(hostile), None, "{hostile:?}");
        }
    }

    async fn run(provider: &SshProvider, term: &str, action: &str) -> ExecOutcome {
        let items = provider
            .query(&ctx(term), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1, "expected one row for {term:?}");
        provider
            .execute(&ExecuteRequest {
                item_id: items[0].id.clone(),
                action_id: action.into(),
                provider_id: "ssh".into(),
                query_id: 1,
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn create_flow_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let ssh_dir = dir.path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let config = ssh_dir.join("config");
        std::fs::write(&config, "Host handmade\n    HostName by.hand\n").unwrap();
        let provider = SshProvider::with_path(config.clone());

        let outcome = run(
            &provider,
            "new alice@192.168.1.50:2222 homeserver",
            "create",
        )
        .await;
        assert_eq!(outcome, ExecOutcome::HideWindow);

        // Managed fragment: header + exact block, 0600.
        let managed = ssh_dir.join(MANAGED_FILE);
        let text = std::fs::read_to_string(&managed).unwrap();
        assert!(text.starts_with("# Managed by palette"));
        assert!(text.contains(
            "Host homeserver\n    HostName 192.168.1.50\n    User alice\n    Port 2222\n"
        ));
        let mode = std::fs::metadata(&managed).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Main config: Include prepended exactly once, user content intact.
        let main = std::fs::read_to_string(&config).unwrap();
        assert!(main.starts_with("Include palette_config\n"));
        assert!(main.contains("Host handmade"));

        // The alias is immediately findable (cache invalidated + ssh2-config
        // Include resolution) with the right subtitle.
        let items = provider
            .query(&ctx("homeserver"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items[0].title, "homeserver");
        assert_eq!(
            items[0].subtitle.as_deref(),
            Some("alice@192.168.1.50:2222")
        );

        // Idempotence: updating the same alias replaces, never duplicates,
        // and the Include line is not repeated.
        let outcome = run(&provider, "new bob@192.168.1.51 homeserver", "create").await;
        assert_eq!(outcome, ExecOutcome::HideWindow);
        let text = std::fs::read_to_string(&managed).unwrap();
        assert_eq!(text.matches("Host homeserver").count(), 1);
        assert!(text.contains("HostName 192.168.1.51"));
        assert!(!text.contains("Port 2222"), "old block fully replaced");
        let main = std::fs::read_to_string(&config).unwrap();
        assert_eq!(main.matches("Include palette_config").count(), 1);

        // Hand-written hosts are refused for create and remove.
        let items = provider
            .query(&ctx("new x@y.z handmade"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items[0].id, "ssh:help");
        let items = provider
            .query(&ctx("remove handmade"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items[0].id, "ssh:help");
    }

    #[tokio::test]
    async fn remove_flow() {
        let dir = tempfile::tempdir().unwrap();
        let ssh_dir = dir.path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let config = ssh_dir.join("config");
        std::fs::write(&config, "").unwrap();
        let provider = SshProvider::with_path(config.clone());

        run(&provider, "new a@one.example.com one", "create").await;
        run(&provider, "new b@two.example.com two", "create").await;

        let outcome = run(&provider, "remove one", "remove").await;
        assert_eq!(outcome, ExecOutcome::RefreshQuery);
        let text = std::fs::read_to_string(ssh_dir.join(MANAGED_FILE)).unwrap();
        assert!(!text.contains("Host one"));
        assert!(text.contains("Host two"), "other blocks intact");

        // Unknown alias → help row (single row, no destructive action).
        let items = provider
            .query(&ctx("remove ghost"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items[0].id, "ssh:help");
    }

    #[test]
    fn include_line_matching() {
        for line in [
            "Include palette_config",
            "  include palette_config",
            "Include ~/.ssh/palette_config",
            "Include /home/x/.ssh/palette_config other",
        ] {
            assert!(is_palette_include(line), "{line:?}");
        }
        for line in [
            "Include other_config",
            "# Include palette_config",
            "Host palette_config",
            "IncludeX palette_config",
        ] {
            assert!(!is_palette_include(line), "{line:?}");
        }
    }

    #[tokio::test]
    async fn reloads_when_mtime_changes() {
        let (dir, provider) = provider_with("Host one\n");
        assert_eq!(titles(&provider, "").await, ["one"]);

        let path = dir.path().join("config");
        std::fs::write(&path, "Host one\nHost two\n").unwrap();
        // Force a visibly different mtime — same-second rewrites can be
        // invisible to the stat check depending on filesystem granularity.
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(10))
            .unwrap();

        assert_eq!(titles(&provider, "").await, ["one", "two"]);
    }
}
