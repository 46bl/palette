#!/usr/bin/env bash
# Build and install palette at consistent paths so the portal app-id,
# systemd autostart, and `palette toggle` all agree on the same binary.
# Idempotent: re-running overwrites in place. `--uninstall` removes it all.
set -euo pipefail

# Resolve the repo root from this script's location, so it works from anywhere.
REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# XDG-honoring install destinations.
BIN_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
APP_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"

BIN_PATH="$BIN_DIR/palette"
DESKTOP_PATH="$APP_DIR/dev.palette.Palette.desktop"
UNIT_PATH="$UNIT_DIR/dev.palette.Palette.service"

if [ "${1:-}" = "--uninstall" ]; then
    # Best-effort: stop/disable the unit before removing its file.
    systemctl --user disable --now dev.palette.Palette.service 2>/dev/null || true
    rm -f "$BIN_PATH" "$DESKTOP_PATH" "$UNIT_PATH"
    systemctl --user daemon-reload 2>/dev/null || true
    update-desktop-database "$APP_DIR" 2>/dev/null || true
    echo "Uninstalled palette (binary, desktop file, and systemd unit removed)."
    exit 0
fi

if [ -n "${1:-}" ]; then
    echo "usage: $0 [--uninstall]" >&2
    exit 2
fi

# 1. Release build (the binary lands at target/release/palette).
echo "Building release binary…"
cargo build --release -p palette-app --manifest-path "$REPO_DIR/Cargo.toml"

# 2. Install the binary.
install -Dm755 "$REPO_DIR/target/release/palette" "$BIN_PATH"
echo "Installed binary  -> $BIN_PATH"

# Warn (don't fail) if the bin dir isn't on PATH — `palette` won't be found otherwise.
case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) echo "WARNING: $BIN_DIR is not in \$PATH; add it so \`palette\` resolves." >&2 ;;
esac

# 3. Desktop file: rewrite Exec to the absolute installed binary so the portal
#    can attribute the GlobalShortcuts binding to a resolvable identity.
mkdir -p "$APP_DIR"
sed "s|^Exec=palette daemon|Exec=$BIN_PATH daemon|" \
    "$REPO_DIR/data/dev.palette.Palette.desktop" > "$DESKTOP_PATH"
echo "Installed desktop -> $DESKTOP_PATH"

# 4. systemd user unit: rewrite ExecStart to the absolute installed binary so
#    it works even when XDG_BIN_HOME is customized.
mkdir -p "$UNIT_DIR"
sed "s|^ExecStart=%h/.local/bin/palette daemon|ExecStart=$BIN_PATH daemon|" \
    "$REPO_DIR/data/dev.palette.Palette.service" > "$UNIT_PATH"
echo "Installed unit    -> $UNIT_PATH"

# 5. Refresh the desktop database so the new entry is picked up.
update-desktop-database "$APP_DIR" 2>/dev/null || true

# 6. Next steps.
cat <<EOF

Done. Next steps:
  - If warned above, add $BIN_DIR to your PATH.
  - Enable autostart:
      systemctl --user daemon-reload
      systemctl --user enable --now dev.palette.Palette.service
  - The first daemon run shows KDE's one-time Alt+Space consent dialog; accept
    it and the binding persists across restarts.
EOF
