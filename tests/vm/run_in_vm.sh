#!/usr/bin/env bash
set -euo pipefail

# Runs check.py in a throwaway virtual machine: the driver on a real Linux kernel, with the
# simulated mixer plugged in over USB/IP. Changes nothing on this computer; the VM sees its files
# read-only.
#
# Usage: run_in_vm.sh <kernel_root> <dynacord-usb binary> [check.py options]
#   kernel_root: unpacked linux-image + linux-modules + linux-modules-extra packages, for example
#       apt-get download linux-image-$V linux-modules-$V linux-modules-extra-$V
#       for d in *.deb; do dpkg-deb -x "$d" kernel; done
# Set REPLAY=FILE.bulk to send a real recording, and pass --replayed FILE.s24.
# Set HALT=1 to let the mixer stop when it runs dry, as a real one does (needs KVM).
# The VM has its own /tmp and /run, so keep all files elsewhere.
# Needs: qemu-system-x86, busybox-static, cpio, zstd, kmod, python3, pipewire, wireplumber, dbus.

KROOT="$(realpath "$1")"
BINARY="$(realpath "$2")"
shift 2
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
KVER="$(basename "$(echo "${KROOT}"/lib/modules/*)")"
WORK="$(mktemp -d)"
SIM=""
trap 'if [ -n "${SIM}" ]; then kill "${SIM}"; fi; rm -rf "${WORK}"' EXIT

mkdir -p "${WORK}/fs/"{bin,mods,proc,sys,dev,root}
cp "$(command -v busybox)" "${WORK}/fs/bin/busybox"
depmod -b "${KROOT}" "${KVER}"
n=100
for m in 9pnet_virtio 9p virtio_pci virtio_net e1000 usbip-core vhci-hcd snd-seq; do
    while read -r kind path _; do
        [ "${kind}" = insmod ] || continue
        name="$(basename "${path%.zst}")"
        compgen -G "${WORK}/fs/mods/*-${name}" >/dev/null && continue
        n=$((n + 1))
        case "${path}" in
            *.zst) zstd -qdc "${path}" > "${WORK}/fs/mods/${n}-${name}" ;;
            *) cp "${path}" "${WORK}/fs/mods/${n}-${name}" ;;
        esac
    done < <(modprobe -d "${KROOT}" -S "${KVER}" --show-depends "${m}")
done

cat > "${WORK}/fs/init" <<'EOF'
#!/bin/busybox sh
B=/bin/busybox
$B mount -t proc proc /proc
$B mount -t sysfs sys /sys
$B mount -t devtmpfs dev /dev
for m in /mods/*.ko; do $B insmod $m || echo "insmod $m failed"; done
$B mount -t 9p -o trans=virtio,version=9p2000.L,ro,msize=262144,cache=loose host /root
for d in proc sys dev; do $B mount -o bind /$d /root/$d; done
for d in tmp run; do $B mount -t tmpfs tmpfs /root/$d; done
$B mkdir -p /root/run/dyn
$B mount -t 9p -o trans=virtio,version=9p2000.L,ro work /root/run/dyn
$B ip link set lo up; $B ip link set eth0 up
$B ip addr add 10.0.2.15/24 dev eth0
$B chroot /root /bin/bash /run/dyn/guest.sh
$B poweroff -f
EOF
chmod +x "${WORK}/fs/init"

cat > "${WORK}/guest.sh" <<EOF
export PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin HOME=/tmp/home XDG_RUNTIME_DIR=/run/user
export DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/bus PYTHONDONTWRITEBYTECODE=1
mkdir -p \$HOME \$XDG_RUNTIME_DIR /run/systemd/seats /run/systemd/sessions /run/systemd/users /run/systemd/machines
chmod 700 \$XDG_RUNTIME_DIR
uname -a
python3 '${HERE}/mixer_sim.py' --host 10.0.2.2 attach
sleep 3
'${BINARY}' doctor
dbus-daemon --session --address=\$DBUS_SESSION_BUS_ADDRESS --fork
for p in pipewire wireplumber; do \$p >/tmp/\$p.log 2>&1 & sleep 3; done
python3 '${HERE}/check.py' '${BINARY}' --host 10.0.2.2 $*
echo "check.py exit code: \$?"
EOF

(cd "${WORK}/fs" && find . | cpio -o -H newc --quiet | gzip -1) > "${WORK}/initrd.gz"
python3 "${HERE}/mixer_sim.py" serve ${REPLAY:+--replay "${REPLAY}"} ${HALT:+--halt} &
SIM=$!

ACCEL=tcg,thread=multi
[ -w /dev/kvm ] && ACCEL=kvm
qemu-system-x86_64 -accel "${ACCEL}" -cpu max -smp 3 -m 2048 -nographic -no-reboot \
    -kernel "${KROOT}/boot/vmlinuz-${KVER}" -initrd "${WORK}/initrd.gz" \
    -append "console=ttyS0 quiet panic=-1 mitigations=off" \
    -virtfs local,path=/,mount_tag=host,security_model=none,readonly=on,multidevs=remap \
    -virtfs "local,path=${WORK},mount_tag=work,security_model=none,readonly=on" \
    -nic user,model=virtio-net-pci < /dev/null | tee "${WORK}/log"
grep -q "check.py exit code: 0" "${WORK}/log"
