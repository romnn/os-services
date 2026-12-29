#!/usr/bin/env bash
# Runs check.sh in a virtual machine with two displays and a small desktop:
#
#   machine.sh APPIMAGE STANDIN FOLDER
#
# The new FOLDER then has the results, the logs and the pictures. The machine
# is made from Debian's image each time, which takes a few minutes. This needs
# QEMU, KVM and the internet.
set -euo pipefail

image=https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-generic-amd64-20261217-2695.qcow2
checksum=92a8719093c4412930e76414d0a45cda31015dad9a655654a7b30e5aa59ac745

mkdir "$3"
folder=$(realpath "$3")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/shared" "$work/seed"
install "$1" "$work/shared/service.AppImage"
install "$2" "$work/shared/standin"
cp "$(dirname "$0")/check.sh" "$work/shared"

# What sway starts, as the user of the desktop.
cat > "$work/shared/sway.conf" <<'SWAY'
output Virtual-1 mode 1920x1080 position 0 0
output Virtual-2 mode 1920x1080 position 1920 0
exec "/shared/check.sh /opt/squashfs-root/AppRun /shared/standin /tmp/session > /tmp/results.txt 2>&1; swaymsg exit"
SWAY

# The image runs this once, as root, at its first start.
touch "$work/seed/meta-data"
cat > "$work/seed/user-data" <<'SETUP'
#!/bin/sh
trap poweroff EXIT
mkdir /shared
mount -t 9p shared /shared
exec > /shared/setup.log 2>&1
set -eux
export DEBIAN_FRONTEND=noninteractive
echo 'Acquire::Retries "5";' > /etc/apt/apt.conf.d/retries
apt-get -qq update
install() {
  apt-get -qq install --no-install-recommends dbus-user-session ffmpeg grim libegl1 libgles2 \
    libva-drm2 libva2 sway usbip wl-clipboard x11-xserver-utils xdotool xterm xwayland
}
# The retries of apt did not get over a connection that the server had closed. A new
# call downloads only what is still missing.
install || { sleep 10; install; } || { sleep 30; install; }
useradd --create-home --shell /bin/bash test
echo 'test ALL=(ALL) NOPASSWD: ALL' > /etc/sudoers.d/test
cd /opt
/shared/service.AppImage --appimage-extract > /dev/null
chmod -R a+rX squashfs-root
SUDO_UID=$(id -u test) squashfs-root/AppRun --install-linux-access
# QEMU gives the first display a window, and leaves the second one unplugged.
echo on | tee /sys/class/drm/card*-Virtual-2/status
# The desktop takes the terminal of the login prompt.
systemctl stop getty@tty1
systemd-run --wait --property=User=test --property=PAMName=login \
  --property=TTYPath=/dev/tty1 --property=StandardInput=tty \
  --setenv=XDG_SESSION_TYPE=wayland --setenv=WLR_RENDERER=pixman \
  sway --config /shared/sway.conf || true
cp -R /tmp/results.txt /tmp/session /shared/
SETUP

curl -fsSL --retry 5 --max-time 600 -o "$work/disk.qcow2" "$image"
echo "$checksum  $work/disk.qcow2" | sha256sum --check --quiet
qemu-img resize -q "$work/disk.qcow2" 8G
ended=0
timeout --kill-after=10 1200 qemu-system-x86_64 -accel kvm -cpu host -smp 4 -m 4G -nodefaults -display none \
  -drive "file=$work/disk.qcow2,if=virtio,cache=unsafe" \
  -drive "file.driver=vvfat,file.dir=$work/seed,file.label=cidata,format=raw,if=virtio,read-only=on" \
  -virtfs "local,path=$work/shared,mount_tag=shared,security_model=mapped-xattr" \
  -device virtio-vga,max_outputs=2 -nic user,model=virtio-net-pci,ipv6=off -device virtio-rng-pci \
  -serial "file:$folder/machine.log" || ended=$?
cp -R "$work/shared/setup.log" "$work/shared/results.txt" "$work/shared/session/." "$folder" || true
cat "$folder/results.txt" || tail -n 30 "$folder/setup.log"
((ended == 0)) && grep -qx PASSED "$folder/results.txt"
