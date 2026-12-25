#!/usr/bin/env bash
set -euo pipefail

# Bundles a self-contained distro-agnostic release tarball containing a prebuilt
# dynacord-usb binary + udev rule + systemd user unit + zero-compile installer.
# Usage: ./packaging/build-tarball.sh <tag> <suffix> <binary_path> <output_dir>
# Example: ./packaging/build-tarball.sh v0.1.0 linux-x86_64 target/release/dynacord-usb dist/

if [ "$#" -lt 4 ]; then
    echo "Usage: $0 <tag> <suffix> <binary_path> <output_dir>"
    exit 2
fi

TAG="$1"
SUFFIX="$2"
BIN_PATH="$3"
OUT_DIR="${4%/}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

if [ ! -x "${BIN_PATH}" ]; then
    echo "[ERROR] Binary not found or not executable: ${BIN_PATH}"
    exit 1
fi

PKG_NAME="dynacord-usb-${TAG}-${SUFFIX}"
STAGE="$(mktemp -d)"
trap 'rm -rf "${STAGE}"' EXIT

PKG_DIR="${STAGE}/${PKG_NAME}"
mkdir -p "${PKG_DIR}/bin" "${PKG_DIR}/packaging" "${PKG_DIR}/docs"

install -m755 "${BIN_PATH}" "${PKG_DIR}/bin/dynacord-usb"
strip --strip-unneeded "${PKG_DIR}/bin/dynacord-usb" 2>/dev/null || true

install -m644 "${SCRIPT_DIR}/60-dynacord-usb.rules" "${PKG_DIR}/packaging/60-dynacord-usb.rules"
install -m644 "${SCRIPT_DIR}/dynacord-usb.service" "${PKG_DIR}/packaging/dynacord-usb.service"
install -m755 "${SCRIPT_DIR}/install.sh" "${PKG_DIR}/packaging/install.sh"
install -m755 "${SCRIPT_DIR}/uninstall.sh" "${PKG_DIR}/packaging/uninstall.sh"

install -m644 "${REPO_ROOT}/README.md" "${PKG_DIR}/README.md"
install -m644 "${REPO_ROOT}/LICENSE" "${PKG_DIR}/LICENSE"
install -m644 "${REPO_ROOT}/docs/dynacord_usb_audio_technical_paper.md" "${PKG_DIR}/docs/dynacord_usb_audio_technical_paper.md"
install -m644 "${REPO_ROOT}/docs/first_day_with_the_mixer.md" "${PKG_DIR}/docs/first_day_with_the_mixer.md"

mkdir -p "${OUT_DIR}"
OUT_TAR="${OUT_DIR}/${PKG_NAME}.tar.gz"
tar -C "${STAGE}" -czf "${OUT_TAR}" "${PKG_NAME}"
echo "Built release tarball: ${OUT_TAR}"
