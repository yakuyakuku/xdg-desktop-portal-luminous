#!/usr/bin/env bash
set -euo pipefail

echo "==> Stopping xdg-desktop-portal-luminous..."
systemctl --user stop xdg-desktop-portal-luminous 2>/dev/null || true

echo "==> Removing installed files (sudo required)..."
sudo rm -f \
  /usr/lib/xdg-desktop-portal-luminous \
  /usr/libexec/xdg-desktop-portal-luminous \
  /usr/share/xdg-desktop-portal/portals/luminous.portal \
  /usr/share/dbus-1/services/org.freedesktop.impl.portal.desktop.luminous.service \
  /usr/lib/systemd/user/xdg-desktop-portal-luminous.service

systemctl --user daemon-reload 2>/dev/null || true
systemctl --user restart xdg-desktop-portal 2>/dev/null || true

echo ""
echo "Uninstalled xdg-desktop-portal-luminous."
echo "Note: your user configs were left untouched:"
echo "  ~/.config/xdg-desktop-portal-luminous/config.toml"
echo "  ~/.config/xdg-desktop-portal/*-portals.conf"
