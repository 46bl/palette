//! Deterministic command-prefix parser.
//!
//! The grammar is intentionally tiny and testable: `=` introduces a
//! calculator expression; a known leading keyword followed by whitespace (or
//! end of input) selects a prefix; everything else is an unprefixed query.
//! There is no natural-language parsing and no fallback guessing.

use crate::types::Prefix;

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedQuery {
    pub prefix: Option<Prefix>,
    /// Input with the prefix stripped, trimmed on both ends. Argument
    /// parsing inside the term (e.g. `resize <w> <h>`) is provider business.
    pub term: String,
}

/// Keyword table. Matching is case-insensitive on the first whitespace-
/// delimited token; a keyword must be the *whole* token (`"killx"` is not
/// `kill`).
const KEYWORDS: &[(&str, Prefix)] = &[
    ("proc", Prefix::Proc),
    ("kill", Prefix::Kill),
    ("win", Prefix::Win),
    ("focus", Prefix::Focus),
    ("move", Prefix::Move),
    ("center", Prefix::Center),
    ("resize", Prefix::Resize),
    ("ssh", Prefix::Ssh),
    ("file", Prefix::File),
    ("folder", Prefix::Folder),
    ("recent", Prefix::Recent),
    ("tile", Prefix::Tile),
    ("fullscreen", Prefix::Fullscreen),
    ("float", Prefix::Float),
    ("pin", Prefix::Pin),
    ("opacity", Prefix::Opacity),
    ("workspace", Prefix::Workspace),
    ("swap", Prefix::Swap),
    ("close", Prefix::Close),
    ("minimize", Prefix::Minimize),
    ("layout", Prefix::Layout),
    ("port", Prefix::Port),
    ("timer", Prefix::Timer),
    ("snip", Prefix::Snip),
    ("clip", Prefix::Clip),
];

/// True when `token` is claimed by the core grammar (case-insensitive).
/// Dynamic keyword systems (e.g. user-defined search engines) must refuse
/// these so the deterministic prefix routing can never be shadowed.
pub fn is_reserved_keyword(token: &str) -> bool {
    KEYWORDS
        .iter()
        .any(|(kw, _)| token.eq_ignore_ascii_case(kw))
}

pub fn parse_query(raw: &str) -> ParsedQuery {
    let input = raw.trim_start();

    if let Some(rest) = input.strip_prefix('=') {
        return ParsedQuery {
            prefix: Some(Prefix::Calc),
            term: rest.trim().to_string(),
        };
    }

    let token_end = input.find(char::is_whitespace).unwrap_or(input.len());
    let (token, rest) = input.split_at(token_end);

    for (keyword, prefix) in KEYWORDS {
        if token.eq_ignore_ascii_case(keyword) {
            return ParsedQuery {
                prefix: Some(*prefix),
                term: rest.trim().to_string(),
            };
        }
    }

    ParsedQuery {
        prefix: None,
        term: input.trim_end().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(raw: &str, prefix: Option<Prefix>, term: &str) {
        let parsed = parse_query(raw);
        assert_eq!(parsed.prefix, prefix, "prefix mismatch for {raw:?}");
        assert_eq!(parsed.term, term, "term mismatch for {raw:?}");
    }

    #[test]
    fn calculator_prefix() {
        check("=1+2", Some(Prefix::Calc), "1+2");
        check("= 1920 * 1080 * 4", Some(Prefix::Calc), "1920 * 1080 * 4");
        check("=", Some(Prefix::Calc), "");
        check("  = 2+2", Some(Prefix::Calc), "2+2");
    }

    #[test]
    fn keyword_prefixes() {
        check("proc spotify", Some(Prefix::Proc), "spotify");
        check("kill spotify", Some(Prefix::Kill), "spotify");
        check("win chrome", Some(Prefix::Win), "chrome");
        check("focus terminal", Some(Prefix::Focus), "terminal");
        check(
            "move chrome monitor 2",
            Some(Prefix::Move),
            "chrome monitor 2",
        );
        check("center spotify", Some(Prefix::Center), "spotify");
        check(
            "resize terminal 1200 800",
            Some(Prefix::Resize),
            "terminal 1200 800",
        );
        check("ssh homeserver", Some(Prefix::Ssh), "homeserver");
        check("file report", Some(Prefix::File), "report");
        check("folder downloads", Some(Prefix::Folder), "downloads");
        check("recent pdf", Some(Prefix::Recent), "pdf");
        check("tile chrome left", Some(Prefix::Tile), "chrome left");
        check("fullscreen firefox", Some(Prefix::Fullscreen), "firefox");
        check("float spotify", Some(Prefix::Float), "spotify");
        check("pin kitty", Some(Prefix::Pin), "kitty");
        check("opacity kitty 80", Some(Prefix::Opacity), "kitty 80");
        check("workspace 3", Some(Prefix::Workspace), "3");
        check("swap kitty firefox", Some(Prefix::Swap), "kitty firefox");
        check("close discord", Some(Prefix::Close), "discord");
        check("minimize steam", Some(Prefix::Minimize), "steam");
        check("layout coding", Some(Prefix::Layout), "coding");
        check("port 3000", Some(Prefix::Port), "3000");
        check("timer 10m tea", Some(Prefix::Timer), "10m tea");
        check("clip token", Some(Prefix::Clip), "token");
        check(
            "snip add addr 42 Main St",
            Some(Prefix::Snip),
            "add addr 42 Main St",
        );
    }

    #[test]
    fn keyword_must_be_whole_token() {
        check("killx", None, "killx");
        check("tiled", None, "tiled");
        check("floating", None, "floating");
        check("workspaces", None, "workspaces");
        check("files", None, "files");
        check("recently", None, "recently");
        check("processes", None, "processes");
        check("window", None, "window");
        check("sshd config", None, "sshd config");
        check("movement", None, "movement");
    }

    #[test]
    fn bare_keyword_is_a_prefix_with_empty_term() {
        // "kill" alone lists all processes with destructive defaults enabled;
        // the user has explicitly entered destructive mode.
        check("kill", Some(Prefix::Kill), "");
        check("proc", Some(Prefix::Proc), "");
        check("win  ", Some(Prefix::Win), "");
    }

    #[test]
    fn keywords_are_case_insensitive() {
        check("Kill Spotify", Some(Prefix::Kill), "Spotify");
        check("SSH homeserver", Some(Prefix::Ssh), "homeserver");
    }

    #[test]
    fn reserved_keywords() {
        assert!(is_reserved_keyword("kill"));
        assert!(is_reserved_keyword("KILL"));
        assert!(is_reserved_keyword("ssh"));
        assert!(!is_reserved_keyword("nixos"));
        assert!(!is_reserved_keyword("g"));
    }

    #[test]
    fn unprefixed_passthrough() {
        check("firefox", None, "firefox");
        check("spot", None, "spot");
        check("  spot", None, "spot");
        check("", None, "");
    }

    #[test]
    fn term_preserves_inner_spacing() {
        check(
            "move  chrome   monitor 2",
            Some(Prefix::Move),
            "chrome   monitor 2",
        );
    }
}
