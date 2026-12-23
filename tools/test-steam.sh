#!/usr/bin/env bash
# Test that an installed Kellos has all that Steam needs, on a disk image (no root, no
# real disk touched): tools/install-disk.sh with target/usb (tools/mkusb.sh), twice (the
# second time as --update), then a UEFI boot in QEMU, with a network, that checks:
#   - 32-bit glibc: ldd runs on i386 libraries, and finds everything Mesa's and Steam's
#     packages have need of, for both word sizes;
#   - `steam`, started as from the GUI's launcher by root, gets Valve's launcher, which
#     unpacks the client's bootstrap and finds no 32-bit library missing.
#
#   tools/test-steam.sh [SECONDS]     how long Steam may run (default 60). Around 600
#                                     lets it download its client (~1 GB, from Valve);
#                                     see target/steam-test/screen.ppm.
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
. tools/lib/kellos-esp.sh
kellos_mtools
secs="${1:-60}"
W="$ROOT/target/steam-test"
fail() { echo "FAIL: $*" >&2; exit 1; }
ok() { echo "ok: $*"; }
[ -d target/usb/packages ] || fail "no target/usb/packages (tools/mkusb.sh)"
rm -rf "$W"; mkdir -p "$W"
img="$W/disk.img"
truncate -s 12G "$img"
printf 'label: gpt\nstart=2048, size=204800, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4\n' | sfdisk -q "$img"
for up in "--esp-size 1G" --update; do
  # shellcheck disable=SC2086
  out="$(tools/install-disk.sh "$img" --yes $up --no-toolchain --no-firefox --backup-dir "$W" 2>&1)" || { echo "$out" >&2; fail "install ($up)"; }
  echo "$out" | grep -q "^packages: installed .*steam_" || { echo "$out" >&2; fail "Steam's packages were not installed ($up)"; }
done
ok "$(echo "$out" | grep '^packages:')"
part() { sfdisk -J "$img" | python3 -I -c 'import json,sys
for p in json.load(sys.stdin)["partitiontable"]["partitions"]:
    if p.get("name") == sys.argv[1]: print(p["start"])' "$1"; }
esp=$(part KELLOS-ESP); data=$(part KELLOS-DATA)
ext="$img?offset=$((data * 512))"

cat > "$W/aa-steam-test.sh" <<EOF
if [ ! -e /tmp/.steam-test ]; then
  : > /tmp/.steam-test
  ( sleep 5; while pidof ldconfig >/dev/null; do sleep 1; done
    {
      kpkg list; uname -a
      echo "cache: \$(/sbin/ldconfig -p | grep -c 'libc.so.6.*/lib/i386-linux-gnu')"
      # All in one go per directory: \`ldd\` starts a few processes for each file.
      for d in /opt/mesa/lib /opt/mesa32/lib /opt/steam/lib/x86_64-linux-gnu /opt/steam/lib/i386-linux-gnu /lib/i386-linux-gnu; do
        ldd \$d/*.so* > /tmp/ldd.out 2>&1 || echo "LDD-FAILS \$d \$(grep -v '=>' /tmp/ldd.out | grep -v ':\$' | head -1)"
        grep 'not found' /tmp/ldd.out | sed "s|^|MISSING \$d|"
        echo "\$d: \$(grep -c '=>' /tmp/ldd.out) found"
      done
      ldd /opt/mesa32/lib/libGL.so.1; id; ls -l /dev/snd
      echo CHECKS-DONE
    } > /root/steam-checks.log 2>&1
    sync
    /disk/gui/steam > /root/steam.log 2>&1 &
    i=0; while [ \$i -lt $secs ]; do sleep 5; i=\$((i + 5)); done
    ps > /root/steam-ps.log 2>&1; free -m >> /root/steam-ps.log; df -h /data >> /root/steam-ps.log
    cp /home/steam/.local/share/Steam/logs/*.txt /root/ 2>/dev/null
    sync
    echo "STEAM-TEST: screenshot now" > /dev/console; sleep 5; poweroff -f ) &
fi
EOF
rd="$W/rd.img"
mcopy -n -Q -i "$img@@$((esp * 512))" ::/ramdisk "$rd"
debugfs -w -R "write $W/aa-steam-test.sh /etc/profile.d/aa-steam-test.sh" "$rd" >/dev/null 2>&1
e2fsck -fn "$rd" >/dev/null 2>&1 || fail "ramdisk broken after adding the test script"
mcopy -o -Q -i "$img@@$((esp * 512))" "$rd" ::/ramdisk; rm -f "$rd"

log="$W/serial.log" mon="$W/mon.sock" vars="$W/vars.fd"
cp /usr/share/OVMF/OVMF_VARS_4M.fd "$vars"
kvm=(); [ -w /dev/kvm ] && kvm=(-accel kvm -cpu host)
qemu-system-x86_64 -m 5G -smp 6 -machine q35 -no-reboot -display none "${kvm[@]}" -nic user,model=e1000 \
  -drive "if=pflash,format=raw,unit=0,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd" \
  -drive "if=pflash,format=raw,unit=1,file=$vars" \
  -drive "if=none,id=nv,format=raw,file=$img,cache=unsafe" -device nvme,drive=nv,serial=kellos-steam \
  -monitor "unix:$mon,server,nowait" -serial "file:$log" >/dev/null 2>&1 &
qpid=$!
trap 'kill $qpid 2>/dev/null || true' EXIT
for _ in $(seq $((secs + 240))); do
  grep -q "STEAM-TEST: screenshot now" "$log" 2>/dev/null && break
  kill -0 $qpid 2>/dev/null || break
  sleep 1
done
if grep -q "STEAM-TEST: screenshot now" "$log"; then
  python3 -I -c 'import socket,sys,time
s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); s.sendall(("screendump "+sys.argv[2]+"\n").encode()); time.sleep(2)' "$mon" "$W/screen.ppm"
fi
for _ in $(seq 40); do kill -0 $qpid 2>/dev/null || break; sleep 1; done
kill $qpid 2>/dev/null && fail "Kellos did not power off (serial: $log)"
e2fsck -fn "$ext" > "$W/fsck.log" 2>&1 || echo "note: e2fsck complains after the boot ($W/fsck.log)"
for f in steam-checks steam steam-ps; do debugfs -R "cat /root/$f.log" "$ext" 2>/dev/null > "$W/$f.log"; done
grep -q CHECKS-DONE "$W/steam-checks.log" || { cat "$W/steam-checks.log"; fail "the checks did not finish (above; serial: $log)"; }
grep -E "^(LDD-FAILS|MISSING)" "$W/steam-checks.log" && fail "libraries (above)"
grep -q "^cache: [1-9]" "$W/steam-checks.log" || fail "the 32-bit libc is not in ld.so.cache"
ok "32- and 64-bit libraries: nothing missing"
cat "$W/steam.log" | tail -40
grep -q "steam.sh\[" "$W/steam.log" || fail "Valve's steam.sh did not run (above)"
grep -qi "missing the following 32-bit\|Cannot run as root\|Unsupported Operating\|Permission denied" "$W/steam.log" && fail "Steam's own check (above)"
ok "Valve's steam.sh ran and found no 32-bit library missing"
grep -qE "steamrt64/steam|ubuntu12_32/steam" "$W/steam-ps.log" || { cat "$W/steam-ps.log"; fail "the Steam client is not running (above)"; }
ok "the Steam client is running"
echo "PASS"
