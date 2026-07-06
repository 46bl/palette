# Palette

A universal command palette for Linux desktops — Spotlight/Raycast-style, but
focused on OS control rather than web search. Alt+Space opens a centered
overlay; type to search applications, windows, and processes; prefixes drive
the calculator (`=`), process control (`proc`/`kill`), window management
(`win`/`focus`/`move`/`center`/`resize`), and SSH (`ssh`).

Built Linux-first for **KDE Plasma on Wayland** (KWin), with clean OS
abstraction traits so other compositors and platforms can add backends
without touching providers.

```
┌─────────────────────────────────────┐
│ spot                                │
├─────────────────────────────────────┤
│ ▶ Spotify        Launch application │
│ ◫ Spotify    Focus existing window  │
│ ⚙ spotify    PID 9182 · 412 MB      │
└─────────────────────────────────────┘
```

## Requirements

- Rust 1.96+ (pinned via `rust-toolchain.toml`)
- GTK 4 ≥ 4.12 and `gtk4-layer-shell` (Arch: `pacman -S gtk4 gtk4-layer-shell`)
- A Wayland compositor with `zwlr_layer_shell_v1` (KWin, wlroots family) for
  true overlay behavior; anything else falls back to a plain window
- XDG Desktop Portal with the `GlobalShortcuts` interface (KDE, GNOME,
  Hyprland) for the global hotkey; otherwise bind a key to `palette toggle`

## Build, run, test

```sh
cargo build --workspace                  # debug build
cargo test  --workspace                  # 120+ unit + integration tests
cargo run -p palette-app -- daemon       # start the resident daemon

# from another terminal:
cargo run -p palette-app -- toggle       # show/hide the overlay
cargo run -p palette-app -- doctor       # backend diagnostics
```

First daemon run on KDE: a one-time consent dialog asks to bind **Alt+Space**
(pre-filled). Accept it; the binding then persists across restarts and is
manageable under System Settings → Shortcuts. For portal identity to stick,
install the desktop file once:

```sh
sed "s|^Exec=palette|Exec=$PWD/target/debug/palette|" \
    data/dev.palette.Palette.desktop > ~/.local/share/applications/dev.palette.Palette.desktop
```

Autostart: see `data/dev.palette.Palette.service` (systemd user unit).

## Configuration

`~/.config/palette/palette.toml` — a fully commented sample is written on
first run. Everything is optional and hot-safe to delete: hotkey trigger,
overlay size, per-provider ranking weights, disabled providers, terminal
program for SSH, extra roots/depth for the file index, result caps and
provider timeouts. Invalid config never blocks startup (defaults +
`palette doctor` shows what happened).

Ranking learns from you twice over: launches feed a global frecency boost,
and each launch also records the query that produced it — typing the same
prefix again boosts what you picked last time (query-specific history
counts 4× the global signal, both capped so a clearly better match still
wins).

`RUST_LOG=palette=debug,palette_core=debug` enables per-query tracing spans
(provider latency, result counts, cancellations, stale-result rejections).

## Queries

| Input | Result |
|---|---|
| `firefox`, `spot`, `ff` | fuzzy-matched apps, windows, processes |
| `= 1920 * 1080 * 4` | calculator; Enter copies the result |
| `proc spotify` | inspect processes (non-destructive defaults) |
| `kill spotify` | SIGTERM on Enter; SIGKILL as explicit secondary action |
| `win chrome` / `focus term` | focus an open window |
| `center spotify`, `move chrome monitor 2`, `resize kitty 1200 800` | window placement |
| `tile chrome left`, `tile kitty br` | tile to halves/quarters (left/right/top/bottom/tl/tr/bl/br) |
| `fullscreen firefox`, `float spotify`, `minimize steam`, `close discord` | window state (close/minimize as explicit prefixes) |
| `pin kitty`, `opacity kitty 80` | pin to all workspaces; set opacity (10–100) |
| `workspace 3`, `move discord workspace 5`, `swap kitty firefox` | virtual desktops and frame swapping |
| `layout save coding` → `layout coding` | capture the current window arrangement; restore it any time (`layout` lists, `layout remove <name>` deletes) |
| `ssh homeserver` | open your terminal running `ssh homeserver` |
| `ssh new alice@192.168.1.50 homeserver` | create an alias; `ssh new user@host:port name`, `ssh remove name` |
| `? best nixos flakes` | web search with the default engine (DuckDuckGo) |
| `g rust borrow checker`, `gh dotfiles`, `yt nixos tutorial`, `maps coffee` | Google / GitHub / YouTube / Maps |
| `search add nixos https://search.nixos.org/packages?query={query}` | define a custom engine — then `nixos firefox` just works |
| `search` | list engines; `search remove nixos` deletes one; `search add default <url>` retargets `?` |
| `report.pdf`, `file report`, `folder downloads` | file search under home + XDG dirs (bounded, indexer-free) |
| `~/projects/affinity` | shell-style path completion (works with any prefix) |
| `recent pdf`, `recent screenshots`, `recent images` | recently-used files, category-filtered |
| `port 3000`, `port spring` | processes listening on TCP/UDP ports; Enter sends SIGTERM |
| `timer 10m tea`, `timer 1h30m` | desktop-notification timers; bare `timer` lists/cancels |
| `snip addr`, `snip add addr 42 Main St`, `snip remove addr` | saved text snippets; Enter copies |
| `= 5 feet in cm`, `= 0x2f`, `= 1GiB in MB` | fend-powered units/bases (predictable arithmetic stays hand-rolled: `14 % 5` is modulo) |
| `lock`, `suspend`, `shutdown`, `logout`, `screenshot region`, `night light` | system commands (destructive ones confirm first) |

**Keys:** ↑/↓ select · Enter runs the default action · Tab/→ opens the
action list · Esc/← backs out or closes. On files: Ctrl+Enter reveals in
the file manager, Alt+Enter copies the path (providers can bind any action
to a modified Enter). Destructive actions (force kill, close window) always
show a confirm row naming the target first.

## Architecture

```
global hotkey (xdg portal) ─┐
`palette toggle` (DBus) ────┼─▶ GTK4 overlay (layer-shell, resident daemon)
                            │        │ keystrokes
                            │        ▼
                            │   QueryBroker ── monotonic query ids,
                            │        │         cancellation, 150ms timeouts,
                            │        │         per-provider panic isolation
                            │        ▼
                            │   providers (parallel, on tokio)
                            │   apps · calc · procs · windows · ssh · search
                            │   files · port · timers · snippets · system
                            │        │ per-provider results
                            │        ▼
                            └──  UI pump ── stale-generation rejection,
                                     │      aggregation (normalize → weight
                                     │      → frecency boost → dedup → sort)
                                     ▼
                                 result list ── Enter ──▶ action dispatch
```

Crates:

- **palette-core** — provider trait, query broker, fuzzy matcher, prefix
  grammar, aggregator, frecency math. No OS, GTK, or DBus dependencies;
  every provider-facing type is serde-serializable so providers can later
  move out of process (JSON Lines over stdio) without changing the trait.
- **palette-platform** — OS backends: portal global shortcuts, KWin
  window control (scripting over DBus), clipboard (wlr/ext data-control),
  terminal discovery/spawning.
- **palette-providers** — eleven providers (apps, calculator with fend
  fallback, processes, windows, SSH, web search, files/recents, ports,
  timers, snippets, system commands) plus the SQLite usage store and the
  background `.desktop` re-indexer.
- **palette-app** — the `palette` binary: GTK4 UI, tokio↔GLib bridge, CLI.

Saved layouts record, per window: app class, workspace, output, and
output-relative geometry. Applying matches live windows by class (two kitty
entries claim two kitty windows in most-recently-used order), moves them to
their workspace, restores frames, and re-applies fullscreen/minimize —
windows not present are skipped. Layouts live in the same SQLite store.

Ranking: per provider, raw scores are normalized to [0,1] by that
provider's per-query maximum, multiplied by a provider weight (apps 1.0,
windows 0.95, calc 1.5, ssh 0.85, procs 0.7/0.9), then boosted by a
saturating frecency term (max +0.35) computed from launch history in
SQLite (`$XDG_DATA_HOME/palette/palette.db`). Ties break deterministically.

## Security posture

- No query text ever reaches a shell. Launches go through
  `gio::AppInfo` (Exec field codes handled by GLib), signals through
  `nix::kill`, SSH through `Command` argument vectors, and KWin scripts are
  templates whose only dynamic values are charset-validated bus names,
  UUID-re-serialized window ids, and integers. Web searches percent-encode
  the query, require http(s) templates containing `{query}`, and open via
  gio's default-browser launch — custom engine keywords cannot shadow the
  core grammar.
- Searching never destroys: outside the explicit `kill` prefix all
  process-signal actions are destructive-flagged and require a confirm step
  that names the target. SIGKILL requires the extra step even under `kill`.
- The store records item id, provider id, timestamp — never clipboard
  contents, calculator expressions, or SSH details beyond the alias.

## Platform notes (honest limitations)

- **KDE/KWin Wayland is the tier-1 target.** The windows provider uses
  KWin's scripting DBus interface (no public Wayland protocol exposes
  window control to unprivileged clients on KWin as of 6.7). A Hyprland
  IPC backend is implemented (source-verified against v0.55, honest caps:
  no minimize/keep-above/tile/swap) but has not yet run against a live
  Hyprland session; X11 (EWMH) has a trait slot only. Other compositors
  cleanly self-disable.
- GNOME/Mutter has no layer-shell; the overlay degrades to a normal window.
- Wayland clipboard semantics: copied text is served by the resident
  daemon; on KDE, klipper takes over the offer so it also survives daemon
  restarts. On compositors without a clipboard manager it dies with the
  daemon — a protocol constraint, not a bug.
- The KWin scripting API carries no stability promise; scripts
  feature-detect and the provider degrades to disabled rather than
  breaking the palette.
