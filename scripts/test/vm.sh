#!/bin/bash
# Runs a command as root in a virtual machine with a full Ubuntu kernel, whose drivers and
# hardware simulators the tests use, and which can be lost. For a computer or a CI runner
# whose own kernel has less.
#
#     sudo scripts/test/vm.sh COMMAND...
#
# The machine sees this computer's files, read-only, and runs the command in this folder; only
# /tmp and /run are its own. It has some USB devices plugged in: a memory stick, a UAS disk
# and a sound card, whose sound goes to /run/vm/sound.wav. It ends with the command's status.
# Needs apt, KVM, and
# qemu-system-x86 busybox-static cpio zstd kmod.
set -euo pipefail
cache=${VM_CACHE:-/var/cache/glidedesk-vm}
seconds=${VM_SECONDS:-300}

mkdir -p "$cache"; here=$PWD; cd "$cache"
image=$(apt-cache depends linux-image-generic | awk '/Depends: linux-image-[0-9]/{print $2; exit}')
v=${image#linux-image-}
if [ ! -e "$v/ready" ]; then
    rm -rf "$v"; mkdir -p "$v/debs"
    # `_apt` cannot write here, and need not.
    (cd "$v/debs" && apt-get -qq -o APT::Sandbox::User=root download "$image" "linux-modules-$v")
    apt-cache show "linux-modules-extra-$v" > /dev/null 2>&1 &&
        (cd "$v/debs" && apt-get -qq -o APT::Sandbox::User=root download "linux-modules-extra-$v")
    for d in "$v"/debs/*.deb; do dpkg-deb -x "$d" "$v/root"; done
    rm -r "$v/debs"
    [ -d "$v/root/usr/lib/modules" ] || { mkdir -p "$v/root/usr/lib"; mv "$v/root/lib/modules" "$v/root/usr/lib/"; }
    depmod -b "$v/root/usr" "$v"
    touch "$v/ready"
fi

work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
mkdir -p "$work"/ird/{bin,proc,sys,dev,host,modules} "$work/run"
cp "$(command -v busybox)" "$work/ird/bin/busybox"; ln -s busybox "$work/ird/bin/sh"
# Each module after those it needs.
for m in 9p 9pnet_virtio virtio_pci vhci-hcd dln2 gpio-dln2 i2c-dev i2c-tiny-usb cdc-acm uvcvideo btusb \
    usb-storage uas sd_mod gpio-sim loop ext4 fuse configfs sch_netem snd-usb-audio usbip-vudc usb_f_hid usbhid hid-generic evdev; do
    modprobe -d "$cache/$v/root/usr" -S "$v" --show-depends "$m" 2>/dev/null | awk '$1=="insmod"{print $2}' || true
done | awk '!seen[$0]++' | while read -r f; do
    n=$(basename "$f" .zst)
    if [[ $f == *.zst ]]; then zstd -qdf "$f" -o "$work/ird/modules/$n"; else cp "$f" "$work/ird/modules/$n"; fi
    echo "$n" >> "$work/ird/order"
done
cat > "$work/ird/init" <<'E'
#!/bin/sh
B=/bin/busybox
$B mount -t proc proc /proc; $B mount -t sysfs sys /sys; $B mount -t devtmpfs dev /dev
$B mkdir -p /dev/pts /dev/shm; $B mount -t devpts devpts /dev/pts; $B mount -t tmpfs shm /dev/shm
while read m; do $B insmod /modules/$m 2>/dev/null; done < /order
$B mount -t 9p -o trans=virtio,version=9p2000.L,ro,msize=262144 root /host || $B poweroff -f
for d in proc sys dev; do $B mount -o bind /$d /host/$d; done
$B mount -o bind /dev/pts /host/dev/pts; $B mount -o bind /dev/shm /host/dev/shm
$B mount -t tmpfs tmp /host/tmp; $B mount -t tmpfs run /host/run
$B mount -t configfs c /host/sys/kernel/config
$B ip link set lo up
$B mkdir /host/run/vm
$B mount -t 9p -o trans=virtio,version=9p2000.L,ro work /host/run/vm
$B chroot /host /bin/bash /run/vm/command 2>&1
$B poweroff -f
E
chmod +x "$work/ird/init"
(cd "$work/ird" && find . | cpio -o -H newc --quiet | gzip -1) > "$work/initrd"
{
    echo 'export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin HOME=/tmp TMPDIR=/tmp LANG=C.UTF-8'
    printf 'cd %q && %s\n' "$here" "$(printf '%q ' "$@")"
    echo 'echo "vm.sh: status $?"'
} > "$work/run/command"

log=$work/log
truncate -s 256M "$work/stick" "$work/uas"
timeout "$seconds" qemu-system-x86_64 -enable-kvm -cpu host -m 2048 -smp 4 -nographic -no-reboot -nic none \
    -kernel "$v/root/boot/vmlinuz-$v" -initrd "$work/initrd" -append "console=ttyS0 quiet loglevel=3 panic=-1" \
    -fsdev local,id=r,path=/,security_model=none,readonly=on,multidevs=remap \
    -device virtio-9p-pci,fsdev=r,mount_tag=root \
    -fsdev "local,id=w,path=$work/run,security_model=none,readonly=on" \
    -device virtio-9p-pci,fsdev=w,mount_tag=work \
    -device qemu-xhci,id=usb3 -device usb-ehci,id=usb2 \
    -drive "if=none,id=stick,format=raw,file=$work/stick" -device usb-storage,bus=usb3.0,drive=stick \
    -drive "if=none,id=uas,format=raw,file=$work/uas" -device usb-uas,bus=usb2.0,id=hba \
    -device scsi-hd,bus=hba.0,scsi-id=0,lun=0,drive=uas \
    -audiodev "wav,id=sound,path=$work/run/sound.wav,out.frequency=48000" \
    -device usb-audio,bus=usb3.0,audiodev=sound < /dev/null |
    sed -u 's/\r//g; s/\x1b\[[0-9;?]*[a-zA-Z]//g; s/\x1bc//g' | tee "$log" || true
status=$(sed -n 's/^vm\.sh: status //p' "$log" | tail -1)
[ -n "$status" ] || { echo "vm.sh: the machine did not finish" >&2; exit 124; }
exit "$status"