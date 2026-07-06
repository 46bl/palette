mod app;
mod bridge;
mod ui;

use clap::{Parser, Subcommand};
use gtk4::gio;
use gtk4::gio::prelude::*;

#[derive(Parser)]
#[command(name = "palette", version, about = "Universal command palette")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the resident palette daemon (default).
    Daemon,
    /// Toggle the overlay of a running daemon.
    Toggle,
    /// Show the overlay of a running daemon.
    Show,
    /// Hide the overlay of a running daemon.
    Hide,
    /// Print a diagnostic report of every backend the palette depends on.
    Doctor,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Daemon) {
        Command::Daemon => app::run_daemon()?,
        Command::Toggle => send_action("toggle")?,
        Command::Show => send_action("show")?,
        Command::Hide => send_action("hide")?,
        Command::Doctor => doctor()?,
    }
    Ok(())
}

/// Backend matrix: what works on this machine and why the rest doesn't.
fn doctor() -> anyhow::Result<()> {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| "(unset)".into());
    println!("palette {} — doctor", env!("CARGO_PKG_VERSION"));
    match palette_core::PaletteConfig::load() {
        (_, palette_core::ConfigStatus::Loaded(path)) => {
            println!("config:   {} (loaded)", path.display());
        }
        (_, palette_core::ConfigStatus::MissingUsingDefaults(path)) => {
            println!(
                "config:   {} (missing — defaults; created on next daemon run)",
                path.display()
            );
        }
        (_, palette_core::ConfigStatus::InvalidUsingDefaults { path, error }) => {
            println!(
                "config:   {} (INVALID — defaults in effect: {error})",
                path.display()
            );
        }
        (_, palette_core::ConfigStatus::NoConfigDir) => println!("config:   no config dir"),
    }
    println!("session:");
    println!("  XDG_SESSION_TYPE    = {}", env("XDG_SESSION_TYPE"));
    println!("  XDG_CURRENT_DESKTOP = {}", env("XDG_CURRENT_DESKTOP"));
    println!("  WAYLAND_DISPLAY     = {}", env("WAYLAND_DISPLAY"));

    let layer_shell = gtk4::init().is_ok() && gtk4_layer_shell::is_supported();
    println!(
        "overlay:  layer-shell {}",
        if layer_shell {
            "supported (true overlay: always-on-top, no taskbar)"
        } else {
            "NOT supported (plain-window fallback; overlay semantics degraded)"
        }
    );

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        match zbus::Connection::session().await {
            Ok(connection) => {
                let dbus = zbus::fdo::DBusProxy::new(&connection).await;
                if let Ok(dbus) = dbus {
                    let has = |name: &str| {
                        let dbus = dbus.clone();
                        let name = name.to_string();
                        async move {
                            dbus.name_has_owner(name.as_str().try_into().unwrap())
                                .await
                                .unwrap_or(false)
                        }
                    };
                    println!(
                        "daemon:   {}",
                        if has(app::APP_ID).await { "running" } else { "not running" }
                    );
                    println!(
                        "windows:  org.kde.KWin {}",
                        if has("org.kde.KWin").await {
                            "present (KWin scripting backend available)"
                        } else {
                            "absent (windows provider disabled on this compositor)"
                        }
                    );
                }
                match ashpd::desktop::global_shortcuts::GlobalShortcuts::new().await {
                    Ok(gs) => println!(
                        "hotkey:   GlobalShortcuts portal v{} (bind via first daemon run)",
                        gs.version()
                    ),
                    Err(err) => println!(
                        "hotkey:   portal unavailable ({err}); bind a key to `palette toggle` in your DE"
                    ),
                }
            }
            Err(err) => println!("dbus:     session bus unavailable: {err}"),
        }
    });

    match palette_platform::terminal::ssh_command("doctor-probe") {
        Ok(cmd) => println!("terminal: {}", cmd.program.display()),
        Err(err) => println!("terminal: none found ({err})"),
    }

    let db = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::home_dir().map(|h| h.join(".local/share")))
        .map(|b| b.join("palette/palette.db"));
    match db {
        Some(path) => println!(
            "history:  {} ({})",
            path.display(),
            if path.exists() {
                "exists"
            } else {
                "will be created"
            }
        ),
        None => println!("history:  no data directory resolvable"),
    }
    println!(
        "clipboard: wlr/ext data-control via arboard (daemon-resident; klipper persists on KDE)"
    );
    Ok(())
}

/// Forward a verb to the running daemon over GApplication's DBus interface.
/// No GTK/display initialization needed — plain gio suffices.
fn send_action(name: &str) -> anyhow::Result<()> {
    let app = gio::Application::new(Some(app::APP_ID), gio::ApplicationFlags::empty());
    app.register(gio::Cancellable::NONE)
        .map_err(|e| anyhow::anyhow!("session bus unavailable: {e}"))?;
    if !app.is_remote() {
        // We just became the primary instance: nobody owns the name.
        anyhow::bail!("palette daemon is not running (start it with `palette daemon`)");
    }
    app.activate_action(name, None);
    // Make sure the forwarded action leaves the socket before we exit.
    if let Some(connection) = app.dbus_connection() {
        let _ = connection.flush_sync(gio::Cancellable::NONE);
    }
    Ok(())
}
