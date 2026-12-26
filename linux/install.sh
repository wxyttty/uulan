#!/usr/bin/env bash
# Builds uulan-linux, installs it to ~/.local/bin and adds the desktop entry + icon.
# With --password and --autostart it also installs a systemd user service that keeps the
# windowless host running in the graphical session.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PREFIX="${PREFIX:-$HOME/.local}"
BIN="$PREFIX/bin/uulan-linux"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/uulan"
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/uulan"
UNIT_DIR="$HOME/.config/systemd/user"
UNIT="$UNIT_DIR/uulan-host.service"
ENV_FILE="$CONFIG_DIR/host.env"
APPS_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
ICON_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps"
DESKTOP="$APPS_DIR/uulan.desktop"

PASSWORD="${UULAN_HOST_PASSWORD:-}"
PORT=47800
WEB=0
AUTOSTART=0
UNINSTALL=0
NO_BUILD=0
NIRI_PRIVACY_RULE=0

usage() {
    cat <<USAGE
usage: ./install.sh [options]

  --password PW        password viewers use (also read from UULAN_HOST_PASSWORD)
  --port N             control port (default 47800)
  --web                include the browser viewer (https://ADDRESS:PORT+3/)
  --niri-privacy-rule  add the niri layer-rule that keeps the privacy cover out of capture
  --autostart          install and enable the systemd user service (needs --password)
  --no-build           use the release binary already built
  --uninstall          stop and remove the service, the binary and the saved password
  --prefix DIR         install prefix (default ~/.local)

The desktop app is installed either way: open "uulan" from the application menu or run
  uulan-linux
Without --autostart the host is started from the app window (共享本机) or manually:
  uulan-linux --host --password PW [--port N] [--web]
USAGE
}

while [ $# -gt 0 ]; do
    case "$1" in
        --password) PASSWORD="${2:?--password needs a value}"; shift 2 ;;
        --port) PORT="${2:?--port needs a value}"; shift 2 ;;
        --web) WEB=1; shift ;;
        --autostart) AUTOSTART=1; shift ;;
        --no-build) NO_BUILD=1; shift ;;
        --niri-privacy-rule) NIRI_PRIVACY_RULE=1; shift ;;
        --uninstall) UNINSTALL=1; shift ;;
        --prefix) PREFIX="${2:?--prefix needs a value}"; BIN="$PREFIX/bin/uulan-linux"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
done

if [ "$UNINSTALL" = 1 ]; then
    if command -v systemctl >/dev/null 2>&1; then
        systemctl --user disable --now uulan-host.service 2>/dev/null || true
    fi
    rm -f "$UNIT" "$ENV_FILE" "$BIN" "$DESKTOP" "$ICON_DIR/uulan.svg"
    if command -v systemctl >/dev/null 2>&1; then
        systemctl --user daemon-reload 2>/dev/null || true
    fi
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$APPS_DIR" 2>/dev/null || true
    fi
    echo "removed uulan-linux, the desktop entry, the service and the saved password"
    exit 0
fi

if [ "$AUTOSTART" = 1 ] && [ -z "$PASSWORD" ]; then
    echo "error: --autostart needs --password PW (or UULAN_HOST_PASSWORD)" >&2
    exit 2
fi
case "$PORT" in
    ''|*[!0-9]*) echo "error: --port must be a number" >&2; exit 2 ;;
esac

if [ "$NO_BUILD" = 0 ]; then
    echo "building release binary (needs Rust, the FFmpeg/VAAPI/PulseAudio dev packages and wasm32-unknown-unknown for the web viewer)..."
    cargo build --release --manifest-path "$HERE/Cargo.toml"
fi

install -d "$(dirname "$BIN")"
install -m 755 "$HERE/target/release/uulan-linux" "$BIN"
echo "installed $BIN"

# Desktop entry (application menu / dock) and icon.
install -d "$APPS_DIR" "$ICON_DIR"
install -m 644 "$HERE/icons/uulan.svg" "$ICON_DIR/uulan.svg"
cat > "$DESKTOP" <<DESKTOP
[Desktop Entry]
Type=Application
Version=1.0
Name=uulan
Comment=远程桌面：连接或共享这台电脑
Exec=$BIN
Icon=uulan
Terminal=false
Categories=Network;RemoteAccess;
StartupNotify=true
StartupWMClass=uulan
DESKTOP
chmod 644 "$DESKTOP"
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APPS_DIR" 2>/dev/null || true
fi
echo "installed desktop app entry: $DESKTOP"

if [ "$NIRI_PRIVACY_RULE" = 1 ]; then
    NIRI_CFG="${XDG_CONFIG_HOME:-$HOME/.config}/niri/config.kdl"
    if [ ! -f "$NIRI_CFG" ]; then
        echo "warning: no niri config at $NIRI_CFG; skipping privacy layer-rule" >&2
    elif grep -q "uulan-privacy-cover" "$NIRI_CFG"; then
        echo "niri privacy layer-rule already present in $NIRI_CFG"
    else
        cp "$NIRI_CFG" "$NIRI_CFG.bak.uulan"
        cat >> "$NIRI_CFG" <<'KDL'

// uulan privacy cover: keep the local cover window out of screen capture
layer-rule {
    match namespace="^uulan-privacy-cover$"
    block-out-from "screen-capture" kind="hide"
}
KDL
        if command -v niri >/dev/null 2>&1; then
            niri validate -c "$NIRI_CFG" >/dev/null 2>&1 || echo "warning: niri config validation failed; backup is $NIRI_CFG.bak.uulan" >&2
            niri msg action load-config-file >/dev/null 2>&1 || true
        fi
        echo "added niri privacy layer-rule to $NIRI_CFG (backup: $NIRI_CFG.bak.uulan)"
    fi
fi

if [ "$AUTOSTART" = 1 ]; then
    # Validate and prepare the environment file (readable by the user only).
    install -d -m 700 "$CONFIG_DIR"
    esc="${PASSWORD//\\/\\\\}"
    esc="${esc//\"/\\\"}"
    umask 077
    printf 'UULAN_HOST_PASSWORD="%s"\n' "$esc" > "$ENV_FILE"

    # The user service needs WAYLAND_DISPLAY explicitly; take the one of the current session.
    WD="${WAYLAND_DISPLAY:-}"
    if [ -z "$WD" ]; then
        WD="$(basename "$(ls -1 "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"/wayland-* 2>/dev/null | head -1 || true)")"
        WD="${WD:-wayland-1}"
    fi
    UNIT_ARGS="--host --port $PORT"
    if [ "$WEB" = 1 ]; then UNIT_ARGS="$UNIT_ARGS --web"; fi

    install -d "$UNIT_DIR"
    cat > "$UNIT" <<UNIT
[Unit]
Description=uulan host (share this Linux desktop)
Documentation=https://github.com/jizizr/uulan
After=graphical-session.target
PartOf=graphical-session.target

[Service]
Type=simple
Environment=WAYLAND_DISPLAY=$WD
EnvironmentFile=$ENV_FILE
ExecStart=$BIN $UNIT_ARGS
Restart=on-failure
RestartSec=2

[Install]
WantedBy=default.target
UNIT
    if command -v systemctl >/dev/null 2>&1; then
        systemctl --user daemon-reload
        systemctl --user enable --now uulan-host.service
        echo "service uulan-host started (systemctl --user status uulan-host)"
    else
        echo "systemd not found: enable $UNIT manually"
    fi
fi

echo
echo "desktop app: open \"uulan\" in the application menu, or run: $BIN"
echo "host log:    $STATE_DIR/host.log"
echo "config dir:  $CONFIG_DIR"
if [ "$AUTOSTART" = 0 ]; then
    echo "host CLI:    $BIN --host --password '<PW>' --port $PORT$( [ "$WEB" = 1 ] && echo ' --web' )"
    echo "autostart:   rerun with --password '<PW>' --autostart$( [ "$WEB" = 1 ] && echo ' --web' )"
fi
if [ "$WEB" = 1 ]; then
    echo "browser:     https://127.0.0.1:$(($PORT + 3))/ (accept the self-signed certificate once)"
fi
