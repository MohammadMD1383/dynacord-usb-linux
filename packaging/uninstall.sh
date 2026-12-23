#!/usr/bin/env bash
set -euo pipefail

echo "=== dynacord-usb uninstaller ==="

if command -v systemctl >/dev/null 2>&1; then
    systemctl --user disable --now dynacord-usb.service 2>/dev/null || true
fi

rm -f "${HOME}/.config/systemd/user/dynacord-usb.service"
if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload 2>/dev/null || true
fi

sudo rm -f /usr/local/bin/dynacord-usb
sudo rm -f /etc/udev/rules.d/60-dynacord-usb.rules
sudo udevadm control --reload-rules || true

echo "dynacord-usb has been completely removed."
