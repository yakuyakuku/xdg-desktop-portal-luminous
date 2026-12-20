#!/usr/bin/env bash
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
AUTO_YES=0
SKIP_CONFIG=0
PREBUILT_BIN=""

usage() {
  cat <<'EOF'
Usage: ./install.sh [options]

Options:
  -y, --yes              Non-interactive (auto-accept config setup)
  --no-config            Only build & install files; do not touch ~/.config
  --prebuilt <path>      Install an existing binary instead of running cargo build
  -h, --help             Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    -y|--yes) AUTO_YES=1; shift ;;
    --no-config) SKIP_CONFIG=1; shift ;;
    --prebuilt) PREBUILT_BIN="${2:-}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage; exit 1 ;;
  esac
done

detect_distro() {
  if [[ -r /etc/os-release ]]; then
    # shellcheck disable=SC1091
    . /etc/os-release
    echo "${ID:-unknown} ${ID_LIKE:-}"
  else
    echo "unknown"
  fi
}

print_dep_hint() {
  local distro
  distro="$(detect_distro)"
  echo ""
  echo "Install the missing build dependencies and re-run ./install.sh:"
  if [[ "$distro" == *arch* || "$distro" == *cachyos* || "$distro" == *endeavour* || "$distro" == *manjaro* ]]; then
    echo "  sudo pacman -S --needed rust clang pkgconf pipewire libxkbcommon wayland wayland-protocols glib2 xdg-desktop-portal"
  elif [[ "$distro" == *fedora* || "$distro" == *rhel* ]]; then
    echo "  sudo dnf install cargo rust clang-devel pkgconf-pkg-config pipewire-devel libxkbcommon-devel wayland-devel wayland-protocols-devel glib2-devel xdg-desktop-portal"
  elif [[ "$distro" == *debian* || "$distro" == *ubuntu* || "$distro" == *pop* ]]; then
    echo "  sudo apt install cargo rustc libclang-dev pkg-config libpipewire-0.3-dev libxkbcommon-dev libwayland-dev wayland-protocols libglib2.0-dev xdg-desktop-portal"
  elif [[ "$distro" == *opensuse* ]]; then
    echo "  sudo zypper install cargo rust clang-devel pkg-config pipewire-devel libxkbcommon-devel wayland-devel wayland-protocols-devel glib2-devel xdg-desktop-portal"
  else
    echo "  Required: cargo, rustc, libclang, pkg-config, libpipewire-0.3, xkbcommon, wayland-client, glib-2.0, xdg-desktop-portal"
  fi
}

check_build_deps() {
  local missing=()
  command -v cargo >/dev/null 2>&1 || missing+=("cargo")
  command -v pkg-config >/dev/null 2>&1 || missing+=("pkg-config")

  if command -v pkg-config >/dev/null 2>&1; then
    for pc in libpipewire-0.3 xkbcommon wayland-client glib-2.0; do
      pkg-config --exists "$pc" 2>/dev/null || missing+=("$pc")
    done
  fi

  # pipewire-sys uses bindgen which needs libclang
  if ! ldconfig -p 2>/dev/null | grep -q 'libclang\.so' && ! command -v clang >/dev/null 2>&1; then
    missing+=("libclang/clang")
  fi

  if [[ ${#missing[@]} -gt 0 ]]; then
    echo "Missing required dependencies: ${missing[*]}" >&2
    print_dep_hint
    exit 1
  fi
}

detect_libexecdir() {
  if [[ -x /usr/lib/xdg-desktop-portal ]]; then
    echo "/usr/lib"
  elif [[ -x /usr/libexec/xdg-desktop-portal ]]; then
    echo "/usr/libexec"
  elif [[ -d /usr/libexec ]]; then
    echo "/usr/libexec"
  else
    echo "/usr/lib"
  fi
}

# 1. Build (or use prebuilt)
BIN_PATH="$PREBUILT_BIN"
if [[ -z "$BIN_PATH" ]]; then
  echo "==> Checking build dependencies..."
  check_build_deps
  echo "==> Building xdg-desktop-portal-luminous (release)..."
  (cd "$REPO_DIR" && cargo build --release --bin xdg-desktop-portal-luminous)
  BIN_PATH="$REPO_DIR/target/release/xdg-desktop-portal-luminous"
else
  if [[ ! -f "$BIN_PATH" ]]; then
    echo "Prebuilt binary not found: $BIN_PATH" >&2
    exit 1
  fi
fi

LIBEXECDIR="$(detect_libexecdir)"
SYSTEMD_USER_DIR="/usr/lib/systemd/user"
PORTAL_DIR="/usr/share/xdg-desktop-portal/portals"
DBUS_DIR="/usr/share/dbus-1/services"

echo "==> Installing to ${LIBEXECDIR} (sudo required)..."
systemctl --user stop xdg-desktop-portal-luminous 2>/dev/null || true

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

sed "s|@xdg_install_dir@|${LIBEXECDIR}|g" \
  "$REPO_DIR/misc/org.freedesktop.impl.portal.desktop.luminous.service.in" \
  > "$TMP_DIR/org.freedesktop.impl.portal.desktop.luminous.service"

sed "s|@xdg_install_dir@|${LIBEXECDIR}|g" \
  "$REPO_DIR/misc/xdg-desktop-portal-luminous.service.in" \
  > "$TMP_DIR/xdg-desktop-portal-luminous.service"

sudo install -Dm755 "$BIN_PATH" "${LIBEXECDIR}/xdg-desktop-portal-luminous"
sudo install -Dm644 "$REPO_DIR/misc/luminous.portal" "${PORTAL_DIR}/luminous.portal"
sudo install -Dm644 "$TMP_DIR/org.freedesktop.impl.portal.desktop.luminous.service" \
  "${DBUS_DIR}/org.freedesktop.impl.portal.desktop.luminous.service"
sudo install -Dm644 "$TMP_DIR/xdg-desktop-portal-luminous.service" \
  "${SYSTEMD_USER_DIR}/xdg-desktop-portal-luminous.service"

# 2. Configure ~/.config safely (never breaking FileChooser)
if [[ "$SKIP_CONFIG" -eq 0 ]]; then
  CFG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}"

  # Default dark theme config for luminous
  LUM_CFG="${CFG_DIR}/xdg-desktop-portal-luminous/config.toml"
  if [[ ! -f "$LUM_CFG" ]]; then
    mkdir -p "$(dirname "$LUM_CFG")"
    cat > "$LUM_CFG" <<'EOF'
color_scheme = "dark"
accent_color = "#5865F2"
screenshot_permission_check = false
EOF
    echo "==> Created default dark config: ${LUM_CFG}"
  fi

  # Portal backend routing for current desktop
  RAW_DESKTOP="${XDG_CURRENT_DESKTOP:-sway}"
  DESKTOP="$(echo "${RAW_DESKTOP%%:*}" | tr '[:upper:]' '[:lower:]')"
  PORTALS_CONF="${CFG_DIR}/xdg-desktop-portal/${DESKTOP}-portals.conf"

  if [[ ! -f "$PORTALS_CONF" ]]; then
    mkdir -p "$(dirname "$PORTALS_CONF")"
    cat > "$PORTALS_CONF" <<'EOF'
[preferred]
default=gtk
org.freedesktop.impl.portal.ScreenCast=luminous
org.freedesktop.impl.portal.Screenshot=luminous
org.freedesktop.impl.portal.Settings=luminous;gtk
EOF
    echo "==> Created portal config: ${PORTALS_CONF}"
  elif ! grep -q 'ScreenCast=luminous' "$PORTALS_CONF"; then
    echo ""
    echo "==> Found existing portal config: ${PORTALS_CONF}"
    DO_UPDATE=0
    if [[ "$AUTO_YES" -eq 1 ]]; then
      DO_UPDATE=1
    else
      read -r -p "Update it to route ScreenCast/Screenshot to luminous (backup will be saved)? [Y/n] " ans
      [[ -z "$ans" || "$ans" =~ ^[Yy]$ ]] && DO_UPDATE=1
    fi

    if [[ "$DO_UPDATE" -eq 1 ]]; then
      cp "$PORTALS_CONF" "${PORTALS_CONF}.bak"
      # Remove any existing ScreenCast/Screenshot overrides and append ours under [preferred]
      grep -v -E '^org\.freedesktop\.impl\.portal\.(ScreenCast|Screenshot)=' "$PORTALS_CONF" > "$TMP_DIR/portals.conf" || true
      if ! grep -q '^\[preferred\]' "$TMP_DIR/portals.conf"; then
        printf '[preferred]\ndefault=gtk\n' >> "$TMP_DIR/portals.conf"
      fi
      cat >> "$TMP_DIR/portals.conf" <<'EOF'
org.freedesktop.impl.portal.ScreenCast=luminous
org.freedesktop.impl.portal.Screenshot=luminous
EOF
      mv "$TMP_DIR/portals.conf" "$PORTALS_CONF"
      echo "==> Updated ${PORTALS_CONF} (backup: ${PORTALS_CONF}.bak)"
    else
      echo "Skipped editing ${PORTALS_CONF}. Add these lines under [preferred] manually:"
      echo "  org.freedesktop.impl.portal.ScreenCast=luminous"
      echo "  org.freedesktop.impl.portal.Screenshot=luminous"
    fi
  else
    echo "==> Portal config already routes ScreenCast to luminous: ${PORTALS_CONF}"
  fi
fi

# 3. Reload and restart user portal services
echo "==> Restarting xdg-desktop-portal..."
systemctl --user daemon-reload 2>/dev/null || true
if systemctl --user is-active --quiet graphical-session.target 2>/dev/null || [[ -n "${WAYLAND_DISPLAY:-}" ]]; then
  systemctl --user restart xdg-desktop-portal 2>/dev/null || true
  sleep 1
  PORTAL_STATE="$(systemctl --user is-active xdg-desktop-portal 2>/dev/null || true)"
  LUM_STATE="$(systemctl --user is-active xdg-desktop-portal-luminous 2>/dev/null || true)"
  echo "==> Status: xdg-desktop-portal=${PORTAL_STATE:-unknown}, xdg-desktop-portal-luminous=${LUM_STATE:-on-demand}"
else
  echo "==> No active graphical session detected; portal will start on next login."
fi

echo ""
echo "Done! Restart Discord / Vesktop / your browser if it was already open."
