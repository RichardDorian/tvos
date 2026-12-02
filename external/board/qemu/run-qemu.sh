#!/bin/sh
# Boot the TV OS image in QEMU.
#   run-qemu.sh            window (GTK/SDL), serial console on stdio
#   run-qemu.sh headless   no window; QMP socket for screenshots and keys
#
# BT_HOST=vvvv:pppp passes the host's USB Bluetooth adapter (lsusb shows its
# id, e.g. 8087:0033 for Intel AX211) to the VM, to pair real controllers
# and headphones. The host loses Bluetooth while the VM runs, and needs
# write access to the device (/dev/bus/usb/BBB/DDD).
#
# DATA_DISK=path boots with another data partition image (the smoke test
# uses its own, so it never wipes this one).
#
# GPU=virgl (default): virtio-gpu with 3D (virgl, the host's OpenGL), so the
# shell draws the UI with the GPU as on a box (decision 0018). GPU=none: no
# 3D, the shell falls back to drawing with the CPU.
set -eu
DIR="$(cd "$(dirname "$0")" && pwd)"
MODE="${1:-window}"
QMP="${QMP_SOCKET:-$DIR/qmp.sock}"

GPU="${GPU:-virgl}"
case "$GPU" in
    virgl) GPU_DEV="virtio-gpu-gl-pci" ;;
    none)  GPU_DEV="virtio-gpu-pci" ;;
    *)     echo "GPU must be virgl or none" >&2; exit 2 ;;
esac

# virgl draws with the host's OpenGL: the display backend must have it
# (egl-headless without a window: screendump still works).
case "$MODE/$GPU" in
    # egl-headless has no surface for QMP screendump: the screen is read
    # over VNC on 127.0.0.1, display VNC_DISPLAY (tools/qemu-smoke.py).
    headless/virgl) DISPLAY_OPTS="-display egl-headless -vnc 127.0.0.1:${VNC_DISPLAY:-47}" ;;
    headless/*)     DISPLAY_OPTS="-display none" ;;
    */virgl)        DISPLAY_OPTS="-display gtk,gl=on,zoom-to-fit=on" ;;
    *)              DISPLAY_OPTS="-display gtk,zoom-to-fit=on" ;;
esac

BT_OPTS=""
if [ -n "${BT_HOST:-}" ]; then
    BT_OPTS="-device usb-host,vendorid=0x${BT_HOST%:*},productid=0x${BT_HOST#*:}"
fi

ACCEL="-accel tcg"
[ -w /dev/kvm ] && ACCEL="-accel kvm -cpu host"

exec qemu-system-x86_64 \
    -machine q35 $ACCEL -smp 2 -m 1024 \
    -kernel "$DIR/bzImage" \
    -append "root=/dev/vda ro rootfstype=squashfs console=ttyS0 quiet loglevel=3 init=/sbin/init tvos.console=all drm.edid_firmware=Virtual-1:edid/tvos-tv.bin" \
    -drive file="$DIR/rootfs.squashfs",if=virtio,format=raw,readonly=on \
    -drive file="${DATA_DISK:-$DIR/data.ext4}",if=virtio,format=raw \
    -vga none -device $GPU_DEV,xres=1920,yres=1080,edid=on \
    -netdev user,id=net0 -device virtio-net-pci,netdev=net0 \
    -device qemu-xhci \
    -audiodev none,id=snd0 \
    -device ich9-intel-hda -device hda-output,audiodev=snd0 \
    $BT_OPTS \
    $DISPLAY_OPTS \
    -qmp unix:"$QMP",server=on,wait=off \
    -serial stdio -monitor none -no-reboot
