#!/usr/bin/env bash
# Test an installed Kellos as a desktop, on a disk image (no root, no real disk touched):
# tools/install-disk.sh with the default boot image (target/usb/kellos-usb.img from
# tools/mkusb.sh: the GUI in the ramdisk) and the native Rust toolchain on the data
# partition (/opt/rust) and Firefox there too (/opt/firefox), then a UEFI boot in
# QEMU (NVMe) that checks:
#   - rustc and cargo are on a login shell's PATH from the data partition, and cargo
#     builds and runs a program (in /root, which is on the data partition);
#   - Kellos boots into the GUI: the compositor and the terminal run (and a screenshot,
#     target/desktop-test/screen.ppm);
#   - the taskbar's Firefox entry (/disk/gui/firefox) starts Firefox from /opt/firefox,
#     under wlbridge, and it is still running a minute later.
#
#   tools/test-desktop.sh            (tools/mkusb.sh first, as for a real install)
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
. tools/lib/kellos-esp.sh
kellos_mtools
W="$ROOT/target/desktop-test"
USB="${1:-$ROOT/target/usb/kellos-usb.img}"
fail() { echo "FAIL: $*" >&2; exit 1; }
ok() { echo "ok: $*"; }
[ -f "$USB" ] || fail "no $USB (tools/mkusb.sh)"
rm -rf "$W"; mkdir -p "$W"

# A GPT disk with another OS's partition and free space.
img="$W/disk.img"
truncate -s 8G "$img"
printf 'label: gpt\nstart=2048, size=204800, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4\n' | sfdisk -q "$img"
out="$(tools/install-disk.sh "$img" --yes --esp-size 1G --backup-dir "$W" 2>&1)" || { echo "$out" >&2; fail "install failed"; }
echo "$out" | grep -q "^rust: installed" || { echo "$out" >&2; fail "the toolchain was not installed"; }
ok "installed: $(echo "$out" | grep '^rust:')"
echo "$out" | grep -q "^firefox: installed" || { echo "$out" >&2; fail "Firefox was not installed"; }
ok "installed: $(echo "$out" | grep '^firefox:')"
part() { sfdisk -J "$img" | python3 -I -c 'import json,sys
for p in json.load(sys.stdin)["partitiontable"]["partitions"]:
    if p.get("name") == sys.argv[1]: print(p["start"])' "$1"; }
esp=$(part KELLOS-ESP); data=$(part KELLOS-DATA)
ext="$img?offset=$((data * 512))"
for f in /opt/rust/bin/rustc /opt/rust/bin/cargo /etc/profile.d/rust.sh /opt/firefox/bin/firefox /opt/firefox/lib/firefox-esr/libxul.so; do
  debugfs -R "stat $f" "$ext" 2>/dev/null | grep -q '^Inode:' || fail "$f not on the data partition"
done

# The test script, read by the login shell before gui.sh (/disk/etc/profile.d is read in
# order): the toolchain checks, then in the background (once the GUI is up) a process
# list, then power off. The GUI starts as on a real boot.
cat > "$W/aa-desktop-test.sh" <<'EOF'
if [ ! -e /tmp/.desktop-test ]; then
  : > /tmp/.desktop-test
  {
    echo "PATH=$PATH CARGO_HOME=$CARGO_HOME"
    command -v rustc cargo
    rustc --version && cargo --version
    rm -rf /root/hello && cd /root && cargo new -q hello && cd hello && cargo build -q --release && ./target/release/hello && echo CARGO-OK
    cd /
  } > /root/desktop-test.log 2>&1
  sync
  echo "DESKTOP-TEST: toolchain done" > /dev/console
  ( sleep 40; /disk/gui/firefox > /root/desktop-firefox.log 2>&1 &
    sleep 60; ps > /root/desktop-ps.log 2>&1; ls /tmp >> /root/desktop-ps.log
    cat /tmp/firefox.log >> /root/desktop-firefox.log 2>&1; sync
    echo "DESKTOP-TEST: screenshot now" > /dev/console; sleep 8; poweroff -f ) &
fi
EOF
rd="$W/rd.img"
mcopy -n -Q -i "$img@@$((esp * 512))" ::/ramdisk "$rd"
debugfs -w -R "write $W/aa-desktop-test.sh /etc/profile.d/aa-desktop-test.sh" "$rd" >/dev/null 2>&1
e2fsck -fn "$rd" >/dev/null 2>&1 || fail "ramdisk broken after adding the test script"
mcopy -o -Q -i "$img@@$((esp * 512))" "$rd" ::/ramdisk; rm -f "$rd"

# Boot: UEFI, the image as NVMe, 4 GiB (rustc), a monitor socket for the screenshot.
log="$W/serial.log" mon="$W/mon.sock" vars="$W/vars.fd"
cp /usr/share/OVMF/OVMF_VARS_4M.fd "$vars"
kvm=(); [ -w /dev/kvm ] && kvm=(-accel kvm -cpu host)
qemu-system-x86_64 -m 4G -smp 4 -machine q35 -no-reboot -display none "${kvm[@]}" -nic none \
  -drive "if=pflash,format=raw,unit=0,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd" \
  -drive "if=pflash,format=raw,unit=1,file=$vars" \
  -drive "if=none,id=nv,format=raw,file=$img,cache=unsafe" -device nvme,drive=nv,serial=kellos-desktop \
  -monitor "unix:$mon,server,nowait" -serial "file:$log" >/dev/null 2>&1 &
qpid=$!
for _ in $(seq 900); do
  grep -q "DESKTOP-TEST: screenshot now" "$log" 2>/dev/null && break
  kill -0 $qpid 2>/dev/null || break
  sleep 1
done
if grep -q "DESKTOP-TEST: screenshot now" "$log"; then
  python3 -I -c 'import socket,sys,time
s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); s.sendall(("screendump "+sys.argv[2]+"\n").encode()); time.sleep(2)' "$mon" "$W/screen.ppm"
fi
for _ in $(seq 60); do kill -0 $qpid 2>/dev/null || break; sleep 1; done
kill $qpid 2>/dev/null && fail "Kellos did not power off (serial: $log)"
grep -q "kernel up" "$log" || fail "the kernel did not come up (serial: $log)"

e2fsck -fn "$ext" >/dev/null 2>&1 || fail "data partition not clean after the boot"
debugfs -R "cat /root/desktop-test.log" "$ext" 2>/dev/null > "$W/toolchain.log"
cat "$W/toolchain.log"
grep -q "^rustc 1\..*" "$W/toolchain.log" || fail "rustc --version (above)"
grep -q "/opt/rust/bin/cargo" "$W/toolchain.log" || fail "cargo not found in /opt/rust (above)"
grep -q "CARGO_HOME=/root/.cargo" "$W/toolchain.log" || fail "CARGO_HOME is not /root/.cargo (above)"
grep -q "Hello, world!" "$W/toolchain.log" && grep -q CARGO-OK "$W/toolchain.log" || fail "cargo build/run (above)"
ok "toolchain from /opt/rust: $(grep '^rustc' "$W/toolchain.log"), cargo built and ran hello in /root"
debugfs -R "cat /root/desktop-ps.log" "$ext" 2>/dev/null > "$W/ps.log"
grep -q "compositor" "$W/ps.log" || { cat "$W/ps.log"; fail "no compositor running (above)"; }
grep -q "term" "$W/ps.log" || { cat "$W/ps.log"; fail "no terminal running (above)"; }
ok "booted into the GUI: compositor and terminal running"
grep -q "/opt/firefox/lib/firefox-esr/firefox-esr" "$W/ps.log" && grep -q "wlbridge" "$W/ps.log" \
  || { cat "$W/ps.log"; debugfs -R "cat /root/desktop-firefox.log" "$ext" 2>/dev/null | tail -30; fail "Firefox not running from /opt/firefox under wlbridge (above)"; }
ok "Firefox from /opt/firefox running under wlbridge ($(grep -c firefox-esr "$W/ps.log") processes)"
[ -s "$W/screen.ppm" ] && ok "screenshot: $W/screen.ppm"
echo "PASS"
