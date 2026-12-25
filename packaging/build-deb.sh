#!/usr/bin/env bash
set -euo pipefail

# Builds a clean native Debian/Ubuntu .deb package for dynacord-usb.
# Usage: ./packaging/build-deb.sh <version> <deb_arch> <binary_path> <output_dir>
# Example: ./packaging/build-deb.sh 0.1.0 amd64 target/release/dynacord-usb dist/

if [ "$#" -lt 4 ]; then
    echo "Usage: $0 <version> <deb_arch> <binary_path> <output_dir>"
    exit 2
fi

VERSION="${1#v}"
DEB_ARCH="$2"
BIN_PATH="$3"
OUT_DIR="${4%/}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

if [ ! -x "${BIN_PATH}" ]; then
    echo "[ERROR] Binary not found or not executable: ${BIN_PATH}"
    exit 1
fi

STAGE="$(mktemp -d)"
trap 'rm -rf "${STAGE}"' EXIT
chmod 755 "${STAGE}"

mkdir -p \
    "${STAGE}/DEBIAN" \
    "${STAGE}/usr/bin" \
    "${STAGE}/usr/lib/udev/rules.d" \
    "${STAGE}/usr/lib/systemd/user" \
    "${STAGE}/usr/share/doc/dynacord-usb"

install -m755 "${BIN_PATH}" "${STAGE}/usr/bin/dynacord-usb"
strip --strip-unneeded "${STAGE}/usr/bin/dynacord-usb" 2>/dev/null || true

install -m644 "${SCRIPT_DIR}/60-dynacord-usb.rules" "${STAGE}/usr/lib/udev/rules.d/60-dynacord-usb.rules"
sed 's|/usr/local/bin/dynacord-usb|/usr/bin/dynacord-usb|g' \
    "${SCRIPT_DIR}/dynacord-usb.service" \
    > "${STAGE}/usr/lib/systemd/user/dynacord-usb.service"
chmod 644 "${STAGE}/usr/lib/systemd/user/dynacord-usb.service"

install -m644 "${REPO_ROOT}/LICENSE" "${STAGE}/usr/share/doc/dynacord-usb/copyright"
install -m644 "${REPO_ROOT}/README.md" "${STAGE}/usr/share/doc/dynacord-usb/README.md"
install -m644 "${REPO_ROOT}/docs/first_day_with_the_mixer.md" "${STAGE}/usr/share/doc/dynacord-usb/first_day_with_the_mixer.md"

INSTALLED_KB="$(du -sk "${STAGE}/usr" | awk '{print $1}')"

cat > "${STAGE}/DEBIAN/control" <<EOF
Package: dynacord-usb
Version: ${VERSION}
Section: sound
Priority: optional
Architecture: ${DEB_ARCH}
Installed-Size: ${INSTALLED_KB}
Depends: libc6 (>= 2.35), libpipewire-0.3-0t64 | libpipewire-0.3-0, libasound2t64 | libasound2
Recommends: rtkit
Maintainer: MohammadMD1383 <https://github.com/MohammadMD1383/dynacord-usb-linux>
Homepage: https://github.com/MohammadMD1383/dynacord-usb-linux
Description: Linux userspace USB Audio & dual-port MIDI driver for Dynacord PowerMate 3 / CMS 3
 Clean-room Rust userspace driver for the Dynacord PowerMate 3 / CMS 3
 integrated USB Digital Audio & MIDI Interface (VID 0x0562, PID 0x03EB).
 Provides native PipeWire 4x4 audio, ALSA Sequencer dual-port MIDI
 (DYNACORD USB-MIDI and DYNACORD SystemCtrl), and hardware diagnostic tools.
EOF

cat > "${STAGE}/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
[ "$1" = "configure" ] || exit 0
UNIT=dynacord-usb.service

if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules >/dev/null 2>&1 || true
    udevadm trigger --subsystem-match=usb --attr-match=idVendor=0562 --attr-match=idProduct=03eb >/dev/null 2>&1 || true
fi

for f in /usr/local/bin/dynacord-usb /etc/udev/rules.d/60-dynacord-usb.rules; do
    if [ -e "$f" ]; then
        echo "dynacord-usb: WARNING: an older copy hides this package. Remove it: sudo rm '$f'"
    fi
done
getent passwd | while IFS=: read -r _ _ uid _ _ home _; do
    f="$home/.config/systemd/user/$UNIT"
    if [ "$uid" -ge 1000 ] && [ -e "$f" ]; then
        echo "dynacord-usb: WARNING: an older copy hides this package. Remove it: rm '$f'"
    fi
done

command -v systemctl >/dev/null 2>&1 || exit 0
# Versions before 0.3.0 did not start by themselves. Afterwards respect what the user has set.
if [ -z "$2" ] || dpkg --compare-versions "$2" lt 0.3.0; then
    systemctl --global enable "$UNIT" >/dev/null 2>&1 || true
    action=restart
else
    action=try-restart
fi
if [ -d /run/systemd/system ]; then
    loginctl list-users --no-legend 2>/dev/null | while read -r uid name _; do
        [ "$uid" -ge 1000 ] || continue
        timeout 10 systemctl --user --machine="$name@.host" daemon-reload >/dev/null 2>&1 </dev/null || true
        timeout 20 systemctl --user --machine="$name@.host" "$action" "$UNIT" >/dev/null 2>&1 </dev/null || true
    done
fi
echo "dynacord-usb: the driver starts by itself. Check it with: dynacord-usb status"
echo "dynacord-usb: to turn that off for you: systemctl --user mask --now $UNIT"
exit 0
EOF
chmod 755 "${STAGE}/DEBIAN/postinst"

cat > "${STAGE}/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "remove" ] && command -v systemctl >/dev/null 2>&1; then
    systemctl --global disable dynacord-usb.service >/dev/null 2>&1 || true
    if [ -d /run/systemd/system ]; then
        loginctl list-users --no-legend 2>/dev/null | while read -r uid name _; do
            [ "$uid" -ge 1000 ] || continue
            timeout 20 systemctl --user --machine="$name@.host" stop dynacord-usb.service >/dev/null 2>&1 </dev/null || true
        done
    fi
fi
exit 0
EOF
chmod 755 "${STAGE}/DEBIAN/prerm"

cat > "${STAGE}/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules >/dev/null 2>&1 || true
fi
exit 0
EOF
chmod 755 "${STAGE}/DEBIAN/postrm"

mkdir -p "${OUT_DIR}"
OUT_DEB="${OUT_DIR}/dynacord-usb_${VERSION}_${DEB_ARCH}.deb"
dpkg-deb --root-owner-group --build "${STAGE}" "${OUT_DEB}"
echo "Built Debian package: ${OUT_DEB}"
