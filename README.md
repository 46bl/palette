# Palette

A universal command palette for Linux desktops — Spotlight/Raycast-style, but
focused on OS control rather than web search. Alt+Space opens a centered
overlay; type to search applications, windows, and processes. Prefixes drive
the calculator (`=`), process control (`proc`/`kill`/`port`), deep window
management (`win`/`move`/`tile`/`workspace`/`layout`/…), SSH (`ssh`), web
search bangs (`?`/`g`/`gh`/…), files and recents, timers, snippets, clipboard
history (`clip`), and system commands (lock/logout/brightness/screenshot/…).

Runs on **KDE Plasma (KWin), Hyprland, niri, and sway** — each subsystem
(window control, clipboard history, lock, logout, brightness, night light,
screenshot, do-not-disturb) is detected at runtime and backed by the right
mechanism per environment, degrading honestly where a feature genuinely can't
work. A clean `WindowBackend` trait keeps providers compositor-agnostic.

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
  (see [Hotkey per compositor](#hotkey-per-compositor))
- Optional, outside KDE: [`cliphist`](https://github.com/sentriz/cliphist) +
  `wl-clipboard` for clipboard history, and `grim`/`slurp` for screenshots
  (Arch: `pacman -S cliphist wl-clipboard grim slurp`). Each feature hides
  its rows when its tool is absent — nothing is required

## Build, run, test

```sh
cargo build --workspace                  # debug build
cargo test  --workspace                  # 330+ unit + integration tests
cargo run -p palette-app -- daemon       # start the resident daemon

# from another terminal:
cargo run -p palette-app -- toggle       # show/hide the overlay
cargo run -p palette-app -- doctor       # backend diagnostics
```

For a real install, use the bundled script:

```sh
./install.sh            # release build + binary + desktop file + systemd unit
./install.sh --uninstall
```

It builds `target/release/palette`, installs it to `~/.local/bin` (honoring
`$XDG_BIN_HOME`), and writes the desktop file and systemd user unit at matching
paths with the `Exec`/`ExecStart` rewritten to the absolute binary — so the
portal app-id, autostart, and `palette toggle` all agree. It then prints the
`systemctl --user enable --now dev.palette.Palette.service` step for autostart
(see `data/dev.palette.Palette.service`).

First daemon run on KDE: a one-time consent dialog asks to bind **Alt+Space**
(pre-filled). Accept it; the binding then persists across restarts and is
manageable under System Settings → Shortcuts.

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
| `volume 40`, `mute`, `brightness 60`, `dnd` | set volume/brightness, toggle mute, toggle do-not-disturb |
| `clip <query>` | search clipboard history; Enter copies the entry back |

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
                            │   files · port · timers · snippets · system · clip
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
- **palette-platform** — OS backends behind small traits, selected at
  runtime by an `EnvKind` probe: portal global shortcuts; window control
  (KWin scripting over DBus, Hyprland/niri/sway over their IPC sockets);
  clipboard write (wlr/ext data-control) and history (klipper or cliphist);
  multi-environment system commands (lock, logout, brightness, night light,
  screenshot, DND); terminal discovery/spawning.
- **palette-providers** — twelve providers (apps, calculator with fend
  fallback, processes, windows, SSH, web search, files/recents, ports,
  timers, snippets, system commands, clipboard history) plus the SQLite
  usage store and the background `.desktop` re-indexer.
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
  `nix::kill`, SSH and every compositor helper (`hyprctl`, `swaymsg`,
  `niri msg`, `grim`, `slurp`, `dunstctl`, lockers) through `Command`
  argument vectors, and KWin scripts are templates whose only dynamic
  values are charset-validated bus names, UUID-re-serialized window ids, and
  integers. Web searches percent-encode the query, require http(s) templates
  containing `{query}`, and open via gio's default-browser launch — custom
  engine keywords cannot shadow the core grammar.
- Every value interpolated into a compositor IPC command passes a single
  charset/format choke point and is re-validated on execute, since ids
  round-trip through the UI: window ids (KWin uuid, Hyprland `0x…` address,
  niri/sway numeric), output names, workspace indices, backlight device
  names, and `slurp` geometry are all format-checked before use. IPC replies
  are byte-bounded (16 MiB), not just time-bounded.
- Searching never destroys: outside the explicit `kill` prefix all
  process-signal actions are destructive-flagged and require a confirm step
  that names the target. SIGKILL requires the extra step even under `kill`.
- The usage store records item id, provider id, timestamp — never clipboard
  contents, calculator expressions, or SSH details beyond the alias.
  Clipboard history is read live under the explicit `clip` prefix only,
  never indexed or persisted; cliphist entries round-trip through an opaque
  token so a truncated preview is never written back as clipboard content.

## Compositor support

Backends are detected at startup (compositor sockets first, then
`XDG_CURRENT_DESKTOP`) and can be forced per subsystem in the config
file's `[backends]` section. A verb a backend can't perform shows one
inert "isn't available here" row instead of failing on Enter.

| Feature | KDE/KWin | Hyprland | niri | sway |
| --- | --- | --- | --- | --- |
| List/focus/close windows | ✓ | ✓ | ✓ | ✓ |
| Fullscreen / float | ✓ | ✓ | ✓ | ✓ |
| Move / resize / move-to-output | ✓ | ✓ | ✓ | ✓ |
| Workspaces (switch / move-to) | ✓ | ✓ | ✓ | ✓ |
| Tile to edge | ✓ | — | — | — |
| Minimize | ✓ | — | — | — |
| Maximize | ✓ | ✓ | — | — |
| Keep above | ✓ | — | — | — |
| Pin (all workspaces) | ✓ | ✓ | — | ✓ (sticky) |
| Opacity | ✓ | ✓ | — | ✓ |
| Swap two windows | ✓ | — | — | ✓ |
| Saved layouts | ✓ | ✓ | best-effort (floating) | ✓ |
| Clipboard history (`clip`) | klipper | cliphist | cliphist | cliphist |
| Lock / logout | ✓ | ✓ | ✓ | ✓ |
| Brightness | ✓ | logind | logind | logind |
| Night light | ✓ | hyprsunset | — | — |
| Screenshot | spectacle (region/window/full) | grim + slurp | grim + slurp | grim + slurp |
| Do not disturb | ✓ | per notif daemon | per notif daemon | per notif daemon |

- Window ids: KWin uuid, Hyprland `0x…` address, niri/sway numeric — all
  re-validated on execute.
- On Hyprland/niri/sway, clipboard history needs
  [cliphist](https://github.com/sentriz/cliphist): add
  `wl-paste --watch cliphist store` to your compositor autostart.
- DND dispatches by notification daemon (plasmashell/swaync via inhibit,
  dunst via `dunstctl`; mako has no pause control — row hidden).
- Screenshots outside KDE use `grim` (full screen) and `grim` + `slurp`
  (interactive region); active-window capture is KDE-only (no wlroots
  equivalent). Files land in `$XDG_PICTURES_DIR/Screenshots`.

### Hotkey per compositor

KDE, Hyprland and GNOME ship the GlobalShortcuts portal — the daemon
binds Alt+Space on first run. niri and sway don't; bind it yourself:

```
# hyprland.conf (alternative to the portal)
bind = ALT, space, exec, palette toggle
```

```kdl
// niri config.kdl, inside binds { }
Mod+Space { spawn "palette" "toggle"; }
```

```
# sway config
bindsym Mod1+space exec palette toggle
```

### Non-goals

- **river / labwc**: no queryable window IPC by design — window control
  stays disabled there (everything else works).
- **GNOME/Mutter**: no public window-control API, no layer-shell (overlay
  degrades to a normal window), no data-control (clipboard history
  unavailable).
- X11 (EWMH) has a trait slot only; Plasma drops X11 in 6.8.

## Platform notes (honest limitations)

- **KDE/KWin Wayland is the tier-1 target.** The windows provider uses
  KWin's scripting DBus interface (no public Wayland protocol exposes
  window control to unprivileged clients on KWin as of 6.7). The KWin
  scripting API carries no stability promise; scripts feature-detect and
  the provider degrades to disabled rather than breaking the palette.
- Hyprland (IPC socket), niri (JSON-lines socket) and sway (i3-IPC) are
  implemented with honest capability sets (table above) and verified
  against live nested sessions.
- Wayland clipboard semantics: copied text is served by the resident
  daemon; on KDE, klipper takes over the offer so it also survives daemon
  restarts. With cliphist, the `wl-paste --watch` loop re-records
  whatever the palette re-copies. On compositors without a clipboard
  manager the offer dies with the daemon — a protocol constraint, not a
  bug.
