//! User configuration: `~/.config/palette/palette.toml`.
//!
//! Everything has a default; a missing file, a missing key, or an invalid
//! file NEVER prevents startup — worst case the palette runs on defaults
//! and the problem is visible in the log and `palette doctor`. Unknown keys
//! are tolerated (forward compatibility).

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct PaletteConfig {
    pub general: GeneralConfig,
    pub hotkey: HotkeyConfig,
    pub ui: UiConfig,
    pub terminal: TerminalConfig,
    pub providers: ProvidersConfig,
    pub files: FilesConfig,
    pub backends: BackendsConfig,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct BackendsConfig {
    /// Window-control backend: "auto" (default), "kwin", "hyprland",
    /// "niri", "sway", or "none". Unknown values fall back to auto.
    pub windows: Option<String>,
    /// Clipboard-history backend: "auto" (default), "klipper",
    /// "cliphist", or "none".
    pub clipboard_history: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct GeneralConfig {
    /// Soft cap on results per provider per query.
    pub max_results: usize,
    /// Per-provider query deadline in milliseconds.
    pub provider_timeout_ms: u64,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            max_results: 64,
            provider_timeout_ms: 150,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct HotkeyConfig {
    /// Preferred portal trigger, e.g. `"ALT+space"` or `"SUPER+p"`. The
    /// compositor may still let the user rebind it in its own settings.
    pub trigger: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            trigger: "ALT+space".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct UiConfig {
    pub width: i32,
    pub height: i32,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            width: 640,
            height: 420,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct TerminalConfig {
    /// Terminal program for SSH connections; overrides `$TERMINAL` and the
    /// built-in discovery order.
    pub program: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProvidersConfig {
    /// Provider ids to disable entirely, e.g. `["ssh", "procs"]`.
    pub disabled: Vec<String>,
    /// Per-provider weight overrides (applied to every query, replacing
    /// the provider's own prefix-dependent weight).
    pub weights: HashMap<String, f32>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct FilesConfig {
    /// Extra directories to index besides `$HOME` (`~` expands).
    pub extra_roots: Vec<String>,
    /// Walk depth below each root (default 4).
    pub max_depth: Option<usize>,
}

/// How loading went — surfaced by the log and `palette doctor`.
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigStatus {
    Loaded(PathBuf),
    MissingUsingDefaults(PathBuf),
    InvalidUsingDefaults { path: PathBuf, error: String },
    NoConfigDir,
}

impl PaletteConfig {
    pub fn parse(text: &str) -> Result<Self, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    pub fn default_path() -> Option<PathBuf> {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|h| h.join(".config")))
            .map(|base| base.join("palette/palette.toml"))
    }

    /// Load from the default path; never fails, always returns a usable
    /// config plus what happened.
    pub fn load() -> (Self, ConfigStatus) {
        let Some(path) = Self::default_path() else {
            return (Self::default(), ConfigStatus::NoConfigDir);
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => match Self::parse(&text) {
                Ok(config) => (config, ConfigStatus::Loaded(path)),
                Err(error) => (
                    Self::default(),
                    ConfigStatus::InvalidUsingDefaults { path, error },
                ),
            },
            Err(_) => (Self::default(), ConfigStatus::MissingUsingDefaults(path)),
        }
    }
}

/// Fully commented sample, written to the default path on first run so the
/// config is discoverable without documentation spelunking.
pub const SAMPLE: &str = r#"# Palette configuration. Every key is optional; delete anything to get
# the default back. Invalid files are ignored (see `palette doctor`).

[general]
# Soft cap on results per provider per query.
#max_results = 64
# Per-provider query deadline in milliseconds.
#provider_timeout_ms = 150

[hotkey]
# Preferred global shortcut (XDG portal syntax). Rebindable in your DE's
# shortcut settings afterwards.
#trigger = "ALT+space"

[ui]
# Overlay size in pixels. Unset (or zero) width/height fall back to the
# built-in defaults (640x420).
#width = 640
#height = 420

[terminal]
# Terminal used for `ssh` connections. Default: $TERMINAL, then kitty,
# alacritty, konsole, ...
#program = "kitty"

[providers]
# Provider ids to turn off: apps, calc, procs, windows, ssh, search,
# files, port, timers, snippets, system.
#disabled = []

# Per-provider ranking weight overrides (normalized scores are multiplied
# by these; higher = ranked above others on equal matches).
[providers.weights]
#apps = 1.0
#procs = 0.7

[files]
# Extra directories to index for `file`/`folder` besides your home.
#extra_roots = ["~/work", "/srv/media"]
# Directory depth to walk below each root.
#max_depth = 4

[backends]
# Backend selection overrides; the default "auto" detects the running
# compositor/DE. Set only for exotic setups.
#windows = "auto"            # auto | kwin | hyprland | niri | sway | none
#clipboard_history = "auto"  # auto | klipper | cliphist | none
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_is_all_defaults() {
        let config = PaletteConfig::parse("").unwrap();
        assert_eq!(config, PaletteConfig::default());
        assert_eq!(config.general.max_results, 64);
        assert_eq!(config.hotkey.trigger, "ALT+space");
        assert_eq!(config.ui.width, 640);
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let config = PaletteConfig::parse("[ui]\nwidth = 800\n").unwrap();
        assert_eq!(config.ui.width, 800);
        assert_eq!(config.ui.height, 420, "unset keys keep defaults");
        assert_eq!(config.general.max_results, 64);
    }

    #[test]
    fn full_sample_parses_to_defaults() {
        // The shipped sample has every key commented out.
        let config = PaletteConfig::parse(SAMPLE).unwrap();
        assert_eq!(config, PaletteConfig::default());
    }

    #[test]
    fn weights_disabled_and_files_parse() {
        let config = PaletteConfig::parse(
            r#"
            [providers]
            disabled = ["ssh"]
            [providers.weights]
            apps = 1.5
            procs = 0.5
            [files]
            extra_roots = ["~/work"]
            max_depth = 6
            [terminal]
            program = "alacritty"
            [hotkey]
            trigger = "SUPER+p"
            "#,
        )
        .unwrap();
        assert_eq!(config.providers.disabled, vec!["ssh"]);
        assert_eq!(config.providers.weights["apps"], 1.5);
        assert_eq!(config.files.extra_roots, vec!["~/work"]);
        assert_eq!(config.files.max_depth, Some(6));
        assert_eq!(config.terminal.program.as_deref(), Some("alacritty"));
        assert_eq!(config.hotkey.trigger, "SUPER+p");
    }

    #[test]
    fn backends_section_parses() {
        let config = PaletteConfig::parse(
            "[backends]\nwindows = \"sway\"\nclipboard_history = \"cliphist\"\n",
        )
        .unwrap();
        assert_eq!(config.backends.windows.as_deref(), Some("sway"));
        assert_eq!(
            config.backends.clipboard_history.as_deref(),
            Some("cliphist")
        );
        // Absent section = all-auto defaults.
        let config = PaletteConfig::parse("").unwrap();
        assert_eq!(config.backends.windows, None);
    }

    #[test]
    fn unknown_keys_are_tolerated_but_type_errors_are_not() {
        assert!(PaletteConfig::parse("[future_section]\nx = 1\n").is_ok());
        assert!(PaletteConfig::parse("[ui]\nwidth = \"wide\"\n").is_err());
    }
}
