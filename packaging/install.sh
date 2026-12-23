#!/usr/bin/env bash
set -euo pipefail

# Safe, distro-agnostic installer for dynacord-usb.
# Supports BOTH:
#   - Prebuilt GitHub Release tarballs (auto-detects ./bin/dynacord-usb; zero Rust/gcc needed!)
#   - Building from source (git clone or --from-source)
#
# Installs ONLY:
#   - /usr/local/bin/dynacord-usb
#   - /etc/udev/rules.d/60-dynacord-usb.rules
#   - ~/.config/systemd/user/dynacord-usb.service
# Never modifies kernel modules, boot configuration, or system PipeWire/ALSA config files.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

FORCE_SOURCE=0
for arg in "$@"; do
    case "${arg}" in
        --from-source) FORCE_SOURCE=1 ;;
        -h|--help)
            echo "Usage: $0 [--from-source]"
            exit 0
            ;;
        *)
            echo "[ERROR] Unknown option: ${arg}"
            exit 2
            ;;
    esac
done

echo "=== dynacord-usb installer ==="

PREBUILT_BIN="${ROOT_DIR}/bin/dynacord-usb"
BIN_PATH=""

if [ "${FORCE_SOURCE}" -eq 0 ] && [ -x "${PREBUILT_BIN}" ]; then
    echo "[1/4] Using prebuilt binary: ${PREBUILT_BIN}"
    BIN_PATH="${PREBUILT_BIN}"

    # Verify runtime shared libraries are present on the target system
    if command -v ldd >/dev/null 2>&1; then
        missing_libs="$(ldd "${BIN_PATH}" 2>/dev/null | grep 'not found' || true)"
        if [ -n "${missing_libs}" ]; then
            echo "[ERROR] Missing required runtime libraries:"
            echo "${missing_libs}"
            echo ""
            echo "Install runtime libraries for your distribution:"
            echo "  Debian/Ubuntu: sudo apt install libpipewire-0.3-0t64 libasound2t64  (or libpipewire-0.3-0 libasound2)"
            echo "  Fedora:        sudo dnf install pipewire-libs alsa-lib"
            echo "  Arch/Manjaro:  sudo pacman -S pipewire alsa-lib"
            echo "  openSUSE:      sudo zypper install libpipewire-0_3-0 libasound2"
            exit 1
        fi
    fi
else
    # Build from source
    missing=()
    command -v cargo >/dev/null 2>&1 || missing+=("cargo (Rust toolchain >= 1.75: https://rustup.rs)")
    command -v pkg-config >/dev/null 2>&1 || missing+=("pkg-config")
    command -v cc >/dev/null 2>&1 || missing+=("gcc / C compiler")

    CARGO_ARGS=""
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

    echo "[1/4] Building dynacord-usb from source (release)..."
    # shellcheck disable=SC2086
    (cd "${ROOT_DIR}" && cargo build --release -p dynacord-usb ${CARGO_ARGS})
    BIN_PATH="${ROOT_DIR}/target/release/dynacord-usb"
fi

if [ ! -x "${BIN_PATH}" ]; then
    echo "[ERROR] Binary ${BIN_PATH} not found or not executable."
    exit 1
fi

echo "[2/4] Installing binary to /usr/local/bin/dynacord-usb (requires sudo)..."
sudo install -Dm755 "${BIN_PATH}" /usr/local/bin/dynacord-usb

echo "[3/4] Installing udev rule to /etc/udev/rules.d/60-dynacord-usb.rules..."
sudo install -Dm644 "${SCRIPT_DIR}/60-dynacord-usb.rules" /etc/udev/rules.d/60-dynacord-usb.rules
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=usb --attr-match=idVendor=0562 --attr-match=idProduct=03eb || true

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
