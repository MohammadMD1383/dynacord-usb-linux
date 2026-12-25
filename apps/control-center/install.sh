#!/usr/bin/env bash
set -euo pipefail

# Installs the Dynacord Control Center to /usr/local. Works in a release archive (uses the program that
# comes with it) and in the source tree (builds it first).

ID=io.github.mohammadmd1383.DynacordControlCenter
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN="${HERE}/dynacord-control-center"

if [ "${1:-}" = "--uninstall" ]; then
    sudo rm -f "/usr/local/bin/dynacord-control-center" \
        "/usr/local/share/applications/${ID}.desktop" \
        "/usr/local/share/icons/hicolor/scalable/apps/${ID}.svg"
    echo "The Dynacord Control Center has been removed."
    exit 0
fi

if [ ! -x "${BIN}" ]; then
    if ! command -v cargo >/dev/null 2>&1 || ! pkg-config --atleast-version=1.5 libadwaita-1; then
        echo "[ERROR] Building needs Rust (https://rustup.rs) and libadwaita 1.5 or later:"
        echo "  Debian/Ubuntu 24.04+: sudo apt install build-essential pkg-config libadwaita-1-dev"
        echo "  Fedora:               sudo dnf install gcc pkgconf-pkg-config libadwaita-devel"
        echo "  Arch/Manjaro:         sudo pacman -S base-devel libadwaita"
        exit 1
    fi
    (cd "${HERE}" && cargo build --release --locked)
    BIN="${HERE}/target/release/dynacord-control-center"
elif ldd "${BIN}" 2>/dev/null | grep "not found"; then
    echo "[ERROR] These libraries are missing. Install GTK 4 and libadwaita 1.5 or later."
    exit 1
fi

sudo install -Dm755 "${BIN}" /usr/local/bin/dynacord-control-center
sudo install -Dm644 "${HERE}/data/${ID}.desktop" "/usr/local/share/applications/${ID}.desktop"
sudo install -Dm644 "${HERE}/data/${ID}.svg" "/usr/local/share/icons/hicolor/scalable/apps/${ID}.svg"
sudo gtk-update-icon-cache -q /usr/local/share/icons/hicolor 2>/dev/null || true
echo "Done. Look for \"Dynacord Control Center\" among your applications."
