#!/usr/bin/env bash
set -euo pipefail

# Safe, distro-agnostic installer for dynacord-usb.
# Installs ONLY:
#   - /usr/local/bin/dynacord-usb
#   - /etc/udev/rules.d/60-dynacord-usb.rules
#   - ~/.config/systemd/user/dynacord-usb.service
# Never touches kernel modules, boot config, or system PipeWire/ALSA config files.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

echo "=== dynacord-usb installer ==="

# 1. Check required tools & libraries
missing=()
command -v cargo >/dev/null 2>&1 || missing+=("cargo (Rust toolchain: https://rustup.rs)")
command -v pkg-config >/dev/null 2>&1 || missing+=("pkg-config")
command -v cc >/dev/null 2>&1 || missing+=("gcc / C compiler")

if command -v pkg-config >/dev/null 2>&1; then
    pkg-config --exists alsa || missing+=("alsa dev headers (libasound2-dev / alsa-lib-devel / alsa-lib)")
    if ! pkg-config --exists libpipewire-0.3; then
        echo "[WARN] libpipewire-0.3 dev headers not found."
        echo "       For full desktop PipeWire support, install:"
        echo "         Debian/Ubuntu: sudo apt install libpipewire-0.3-dev"
        echo "         Fedora:        sudo dnf install pipewire-devel"
        echo "         Arch:          sudo pacman -S pipewire"
        echo "         openSUSE:      sudo zypper install pipewire-devel"
        echo "       Continuing with --no-default-features (ALSA/CLI only)..."
        CARGO_ARGS="--no-default-features"
    else
        CARGO_ARGS=""
    fi
fi

if [ ${#missing[@]} -gt 0 ]; then
    echo "[ERROR] Missing build dependencies:"
    for dep in "${missing[@]}"; do
        echo "  - ${dep}"
    done
    echo ""
    echo "Distro package hints:"
    echo "  Debian/Ubuntu: sudo apt install build-essential pkg-config libpipewire-0.3-dev libasound2-dev"
    echo "  Fedora:        sudo dnf install gcc pkgconf-pkg-config pipewire-devel alsa-lib-devel"
    echo "  Arch/Manjaro:  sudo pacman -S base-devel pkgconf pipewire alsa-lib"
    echo "  openSUSE:      sudo zypper install gcc pkg-config pipewire-devel alsa-devel"
    exit 1
fi

# 2. Build release binary
echo "[1/4] Building dynacord-usb (release)..."
(cd "${REPO_ROOT}" && cargo build --release -p dynacord-usb ${CARGO_ARGS})

BIN_PATH="${REPO_ROOT}/target/release/dynacord-usb"
if [ ! -x "${BIN_PATH}" ]; then
    echo "[ERROR] Build succeeded but ${BIN_PATH} not found."
    exit 1
fi

# 3. Install binary & udev rule
echo "[2/4] Installing binary to /usr/local/bin/dynacord-usb (requires sudo)..."
sudo install -Dm755 "${BIN_PATH}" /usr/local/bin/dynacord-usb

echo "[3/4] Installing udev rule to /etc/udev/rules.d/60-dynacord-usb.rules..."
sudo install -Dm644 "${SCRIPT_DIR}/60-dynacord-usb.rules" /etc/udev/rules.d/60-dynacord-usb.rules
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=usb --attr-match=idVendor=0562 --attr-match=idProduct=03eb || true

# 4. Install systemd --user unit (if systemd user dir available)
echo "[4/4] Installing systemd user unit to ~/.config/systemd/user/dynacord-usb.service..."
mkdir -p "${HOME}/.config/systemd/user"
install -m644 "${SCRIPT_DIR}/dynacord-usb.service" "${HOME}/.config/systemd/user/dynacord-usb.service"
if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload 2>/dev/null || true
fi

echo ""
echo "=== Installation complete! ==="
echo "Next steps:"
echo "  1. Plug in (or replug) your Dynacord PowerMate 3 / CMS 3."
echo "  2. Run diagnostics first:"
echo "       dynacord-usb doctor --save dynacord-doctor.log"
echo "  3. Test audio directly (plays tones to USB 1-4, records MAS/AUX to WAV):"
echo "       dynacord-usb test-tone --rate 48000 --seconds 5 --wav capture.wav"
echo "  4. Start the driver manually OR enable it automatically on login:"
echo "       dynacord-usb run"
echo "       systemctl --user enable --now dynacord-usb.service"
