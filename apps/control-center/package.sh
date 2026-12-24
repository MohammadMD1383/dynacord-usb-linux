#!/usr/bin/env bash
set -euo pipefail

# Packs the built control center as .deb and .tar.gz.
# Usage: package.sh <version> <deb_arch> <tar_suffix> <output_dir>
if [ "$#" -lt 4 ]; then
    echo "Usage: $0 <version> <deb_arch> <tar_suffix> <output_dir>"
    exit 2
fi
VERSION="${1#v}"
ARCH="$2"
NAME="dynacord-control-center-v${VERSION}-$3"
mkdir -p "$4"
OUT="$(cd "$4" && pwd)"
ID=io.github.mohammadmd1383.DynacordControlCenter
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN="${HERE}/target/release/dynacord-control-center"
STAGE="$(mktemp -d)"
trap 'rm -rf "${STAGE}"' EXIT
chmod 755 "${STAGE}"

install -Dm755 "${BIN}" "${STAGE}/deb/usr/bin/dynacord-control-center"
install -Dm644 "${HERE}/data/${ID}.desktop" "${STAGE}/deb/usr/share/applications/${ID}.desktop"
install -Dm644 "${HERE}/data/${ID}.svg" "${STAGE}/deb/usr/share/icons/hicolor/scalable/apps/${ID}.svg"
install -Dm644 "${HERE}/../../LICENSE" "${STAGE}/deb/usr/share/doc/dynacord-control-center/copyright"
mkdir "${STAGE}/deb/DEBIAN"
cat > "${STAGE}/deb/DEBIAN/control" <<EOF
Package: dynacord-control-center
Version: ${VERSION}
Section: sound
Priority: optional
Architecture: ${ARCH}
Depends: libc6 (>= 2.39), libgtk-4-1 (>= 4.12), libadwaita-1-0 (>= 1.5)
Recommends: dynacord-usb (>= 0.3)
Maintainer: MohammadMD1383 <https://github.com/MohammadMD1383/dynacord-usb-linux>
Homepage: https://github.com/MohammadMD1383/dynacord-usb-linux
Description: Control center for the Dynacord USB driver
 Shows the levels of all inputs and outputs, records them, lists every dropout
 and changes the settings of the dynacord-usb driver.
EOF
dpkg-deb --root-owner-group --build "${STAGE}/deb" "${OUT}/dynacord-control-center_${VERSION}_${ARCH}.deb"

mkdir "${STAGE}/${NAME}"
cp -r "${BIN}" "${HERE}/data" "${HERE}/install.sh" "${HERE}/../../LICENSE" "${STAGE}/${NAME}/"
tar -C "${STAGE}" -czf "${OUT}/${NAME}.tar.gz" "${NAME}"
echo "Built ${OUT}/${NAME}.tar.gz"
