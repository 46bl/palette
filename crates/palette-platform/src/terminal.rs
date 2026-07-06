//! Terminal emulator resolution and detached spawning for `ssh <alias>`.
//!
//! Everything here is exec-based: a resolved binary path plus an argv
//! vector ([`TerminalCmd`]). No string ever passes through a shell, so an
//! ssh alias arrives at the terminal (and at ssh) as exactly one argv
//! element, byte for byte — shell metacharacters in an alias are inert. The
//! one injection vector that argv passing does *not* close is an alias with
//! a leading `-`, which ssh would parse as a flag (e.g.
//! `-oProxyCommand=...`); [`ssh_command`] rejects those outright, and
//! callers are expected to filter such aliases upstream as well.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Config-file terminal override, installed once at startup before any
/// provider can ask for a terminal. Takes precedence over `$TERMINAL`.
static TERMINAL_OVERRIDE: OnceLock<Option<String>> = OnceLock::new();

pub fn set_terminal_override(program: Option<String>) {
    let _ = TERMINAL_OVERRIDE.set(program);
}

fn terminal_override() -> Option<String> {
    TERMINAL_OVERRIDE.get().cloned().flatten()
}
use std::process::{Command, Stdio};

/// Terminals probed (in this precedence order) when `$TERMINAL` is unset or
/// does not resolve to an executable. All are invoked as
/// `<term> -e ssh <alias>` except gnome-terminal, whose `-e` was removed in
/// GNOME Terminal 3.x in favor of `-- <cmd> <args…>`.
const KNOWN_TERMINALS: &[&str] = &[
    "kitty",
    "alacritty",
    "konsole",
    "ghostty",
    "foot",
    "wezterm",
    "gnome-terminal",
];

#[derive(Debug, thiserror::Error)]
pub enum TerminalError {
    #[error(
        "no terminal emulator found; set $TERMINAL or install one of: \
         kitty, alacritty, konsole, ghostty, foot, wezterm, gnome-terminal"
    )]
    NoTerminal,
    /// The alias was empty or started with `-` (would be parsed as an ssh
    /// flag rather than a destination).
    #[error("invalid ssh alias {0:?}: must be non-empty and must not start with '-'")]
    InvalidAlias(String),
    #[error("failed to spawn terminal: {0}")]
    Spawn(String),
}

/// A fully resolved, ready-to-spawn command: program path plus argv. There
/// are intentionally no shell strings anywhere in this type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalCmd {
    pub program: PathBuf,
    pub args: Vec<String>,
}

/// Build the command that opens the user's terminal running `ssh <alias>`.
///
/// Terminal resolution precedence: `$TERMINAL` (a bare name is looked up in
/// `$PATH`; a value containing `/` is checked directly), then the first of
/// [`KNOWN_TERMINALS`] found in `$PATH`.
///
/// Errors with [`TerminalError::InvalidAlias`] before any lookup when the
/// alias is empty or starts with `-`, and [`TerminalError::NoTerminal`]
/// when no terminal resolves.
pub fn ssh_command(host_alias: &str) -> Result<TerminalCmd, TerminalError> {
    if host_alias.is_empty() || host_alias.starts_with('-') {
        return Err(TerminalError::InvalidAlias(host_alias.to_string()));
    }
    let terminal = resolve_terminal().ok_or(TerminalError::NoTerminal)?;
    Ok(command_for(&terminal, host_alias))
}

/// Spawn `cmd` detached: the child is never waited on, and all three stdio
/// streams are nulled so the terminal does not inherit our pipes.
pub fn spawn(cmd: &TerminalCmd) -> Result<(), TerminalError> {
    Command::new(&cmd.program)
        .args(&cmd.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop) // drop the Child handle — do not wait
        .map_err(|err| TerminalError::Spawn(err.to_string()))
}

/// Argv construction for a given (already resolved) terminal binary. The
/// alias is placed as its own argv element, never interpolated.
fn command_for(terminal_program: &Path, alias: &str) -> TerminalCmd {
    let separator = if terminal_program
        .file_name()
        .is_some_and(|name| name == "gnome-terminal")
    {
        "--"
    } else {
        "-e"
    };
    TerminalCmd {
        program: terminal_program.to_path_buf(),
        args: vec![separator.to_string(), "ssh".to_string(), alias.to_string()],
    }
}

/// `$TERMINAL` first (if it resolves), then the known-terminal list.
fn resolve_terminal() -> Option<PathBuf> {
    // Config-file override wins over everything.
    if let Some(term) = terminal_override() {
        let candidate = if term.contains('/') {
            let path = PathBuf::from(&term);
            is_executable(&path).then_some(path)
        } else {
            find_in_path(&term)
        };
        if candidate.is_some() {
            return candidate;
        }
        tracing::warn!(term, "configured terminal not found; falling back");
    }
    if let Ok(term) = std::env::var("TERMINAL")
        && !term.is_empty()
    {
        let candidate = if term.contains('/') {
            let path = PathBuf::from(&term);
            is_executable(&path).then_some(path)
        } else {
            find_in_path(&term)
        };
        if candidate.is_some() {
            return candidate;
        }
        // $TERMINAL set but unresolvable: fall through to the known list.
    }
    KNOWN_TERMINALS.iter().find_map(|name| find_in_path(name))
}

/// Minimal `which`: first `$PATH` entry containing an executable `program`.
fn find_in_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kitty_uses_dash_e() {
        let cmd = command_for(Path::new("/usr/bin/kitty"), "homeserver");
        assert_eq!(cmd.program, PathBuf::from("/usr/bin/kitty"));
        assert_eq!(cmd.args, vec!["-e", "ssh", "homeserver"]);
    }

    #[test]
    fn gnome_terminal_uses_double_dash() {
        let cmd = command_for(Path::new("/usr/bin/gnome-terminal"), "homeserver");
        assert_eq!(cmd.program, PathBuf::from("/usr/bin/gnome-terminal"));
        assert_eq!(cmd.args, vec!["--", "ssh", "homeserver"]);
    }

    #[test]
    fn alias_is_one_untouched_argv_element() {
        // Shell metacharacters must survive verbatim as a single element —
        // nothing here is ever interpolated into a shell string.
        let hostile = "host;$(touch /tmp/pwn)|&`id`>x";
        for terminal in ["/usr/bin/kitty", "/usr/bin/gnome-terminal"] {
            let cmd = command_for(Path::new(terminal), hostile);
            assert_eq!(cmd.args.len(), 3);
            assert_eq!(cmd.args[1], "ssh");
            assert_eq!(cmd.args[2], hostile);
        }
    }

    #[test]
    fn leading_dash_alias_is_rejected() {
        // Validation happens before terminal resolution, so this holds on
        // machines with no terminal installed too.
        assert!(matches!(
            ssh_command("-oProxyCommand=payload"),
            Err(TerminalError::InvalidAlias(_))
        ));
        assert!(matches!(
            ssh_command("--"),
            Err(TerminalError::InvalidAlias(_))
        ));
        assert!(matches!(
            ssh_command(""),
            Err(TerminalError::InvalidAlias(_))
        ));
    }
}
