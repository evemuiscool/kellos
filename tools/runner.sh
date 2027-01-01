#!/usr/bin/env bash
# Cargo runner (`cargo run` / `cargo test`): kernel ELF -> boot image -> QEMU.
#
#   tools/runner.sh <kernel-elf> [extra QEMU args...]
#
# Environment:
#   KELLOS_BOOT=uefi|bios     firmware (default uefi: OVMF; bios: SeaBIOS fallback)
#   KELLOS_MACHINE=q35|pc     QEMU machine (default q35; pc = i440fx with PIIX IDE)
#   KELLOS_SMP=4              CPUs (default 4; tests named *_up get 1)
#   KELLOS_DISPLAY=...        QEMU -display for `cargo run` (default: QEMU's own choice)
#   KELLOS_RES=WxH            `cargo run` at this screen size (e.g. 3840x2160, for a sharp
#                             fullscreen window on a 4K monitor; default: 1280x800)
#   KELLOS_SERIAL=stdio       QEMU -serial target for `cargo run` (e.g. file:serial.log)
#   KELLOS_QEMU_EXTRA="..."   extra QEMU arguments
#   KELLOS_KVM=1              run on the host's CPU (KVM), not an emulated one
#   KELLOS_TEST_TIMEOUT=300   seconds before a test kernel is killed
#   KELLOS_RAMDISK=file       load `file` as the bootloader ramdisk (mounted at /disk)
#   KELLOS_DISK=file          data disk for `cargo run` (default disk.img; "none" = no disk)
#   KELLOS_SNAPSHOT=1         don't write the data disk (QEMU snapshot)
#   KELLOS_NIC=e1000|igb|virtio|none  network card for `cargo run` (default e1000)
#   KELLOS_VIRTIO=1           `cargo run` on virtio devices: disk, network, screen, input, ...
#   KELLOS_USB=1              `cargo run` with an xHCI controller, a USB keyboard and mouse
#
# Test kernels (anything under target/*/deps/) get isa-debug-exit, no display, the
# test disk as a snapshot, and the per-test devices below; the runner turns QEMU's
# exit code into pass/fail. Part B tests by name: nvme* (NVMe scratch disks + a GPT
# disk), ramdisk* (bootloader ramdisk), xhci* (xHCI, USB keyboards, a hub, and key
# presses injected over QMP), igb* (82576 instead of e1000), nohw* (no PS/2, PIT,
# HPET, VGA or NIC), ext4* (target/test-ext.img, ext3/ext4 partitions, as a third
# AHCI disk, snapshot), fsck* (256 MiB of RAM and, instead of the test disk, a fresh
# writable scratch ext2 image, target/test-fsck.img, checked with the host's
# `e2fsck -fn` after QEMU exits: fsck_clean* fails unless it is clean, fsck_crash*
# only saves the report to target/fsck_crash.log; fsck3* the same with an ext3 image
# (4 KiB blocks, journal): fsck3_crash* must be clean once e2fsck has replayed the
# journal, and leaves the unreplayed image to fsck3_replay*, where Kellos replays it
# and it must then be clean; fsck3_flush* must be clean too), persist* (an xHCI controller with a USB stick,
# target/test-persist.img, holding only KELLOS-DATA: made fresh for persist1*, kept for
# persist2*, after which the runner checks it with e2fsck and debugfs), mbr* (three NVMe
# disks from tools/mkmbrtest.sh: an MBR disk laid out like Debian + Kellos, and two whose
# partitions must not count as Kellos's; checked by it afterwards), usbstick* (an xHCI controller with
# a USB stick, target/test-usbstick.img, writable; afterwards the runner reads its log
# partition with tools/usblog.py into target/<test>.usblog: usbstick_log* fails unless
# it holds "usbstick: marker", usbstick_panic* unless the last boot panicked), mouse*
# (two USB mice, one behind a hub, besides the PS/2 mouse; the test moves them through
# tools/qmp-mouse.py, writing its commands to the debugcon port 0xE9), swap* (256 MiB
# of RAM and a blank 512 MiB scratch disk, target/test-swap.img, as a third AHCI disk),
# nettools* (a second e1000 on its own user-mode network, and an HTTPS server on the host
# at 10.0.2.100:443), fat* (a fresh writable copy of the FAT12/16/32 disk,
# target/test-fat.img, as a third AHCI disk; afterwards tools/fatcheck.sh runs
# fsck.fat -n on each partition and reads back what the test wrote), sound* (an ICH9 HD
# Audio controller and QEMU's hda-output codec recording to target/test-sound.wav;
# afterwards tools/wavcheck.py must find the test's tones in it), iommu* (QEMU's AMD
# IOMMU, plus an NVMe disk, an xHCI controller with a hub, and HD Audio behind it),
# rustc* (3 GiB of RAM and, instead of the test disk, target/test-rust.img with a Rust
# toolchain: the native one from tools/install-kellos-toolchain.sh if it has been built,
# else the host's from tools/install-rust.sh; made when missing, used as a snapshot),
# selfhost* (Kellos building itself, tests/selfhost.rs: 6 GiB of RAM, 8 CPUs, KVM when
# /dev/kvm is usable, an hour, and instead of the test disk a fresh writable
# target/test-selfhost.img from tools/install-selfhost.sh; afterwards the kernel it built
# is taken off that disk and booted, and must reach "[serial] kernel up").
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
exe="$1"; shift
name="$(basename "$exe")"
BOOT="${KELLOS_BOOT:-uefi}"
MACHINE="${KELLOS_MACHINE:-q35}"
# Tests that need the i440fx machine (PIIX IDE) are named *_pc.
case "$name" in *_pc-*|*_pc) MACHINE=pc ;; esac
OUT="$ROOT/target/boot"
mkdir -p "$OUT"

# ---- the image builder (host tool, bootloader 0.11) ----
# Built from outside the kernel tree so the kernel's .cargo/config.toml (custom target,
# build-std) doesn't apply. Cargo only rebuilds it when its sources change.
IB="$ROOT/target/image-builder/release/image-builder"
( cd / && cargo +nightly build -q --release --manifest-path "$ROOT/tools/image-builder/Cargo.toml" \
    --target-dir "$ROOT/target/image-builder" ) || { echo "runner: building tools/image-builder failed" >&2; exit 1; }

test_mode=false
# Test binaries live in target/<triple>/<profile>/deps/ (or build/*/out/ on newer cargo);
# the main kernel is target/<triple>/<profile>/kellos.
[ "$(basename "$(dirname "$exe")")" != debug ] && [ "$(basename "$(dirname "$exe")")" != release ] && test_mode=true

img="$OUT/$name-$BOOT.img"
ib_args=("$exe" "--$BOOT" "$img")
$test_mode && ib_args+=(--quiet)
ramdisk="${KELLOS_RAMDISK:-}"
if $test_mode; then
  "$ROOT/tools/mktestdisks.sh" "$ROOT/target" # scratch disks: fresh every run
  case "$name" in ramdisk*) ramdisk="$ROOT/target/test-ramdisk.img" ;; esac
fi
[ -n "$ramdisk" ] && ib_args+=(--ramdisk "$ramdisk")
res=""
if ! $test_mode && [ -n "${KELLOS_RES:-}" ]; then
  [[ "$KELLOS_RES" =~ ^[0-9]+x[0-9]+$ ]] || { echo "runner: KELLOS_RES must be WxH, like 3840x2160" >&2; exit 1; }
  res=$KELLOS_RES
  ib_args+=(--fb "$res")
fi
"$IB" "${ib_args[@]}"

# ---- QEMU command line ----
serial=stdio
$test_mode || serial="${KELLOS_SERIAL:-stdio}"
mem="${KELLOS_MEM:-1G}"
$test_mode || mem="${KELLOS_MEM:-4G}"  # cargo run: room for Firefox
fsck_img=""
if $test_mode; then
  case "$name" in
    fsck*)
      mem=256M
      fsck_img="$ROOT/target/test-fsck.img"
      rm -f "$fsck_img"
      case "$name" in
        fsck3_replay*)
          # What fsck3_crash left (the journal not replayed): Kellos replays it.
          [ -f "$ROOT/target/test-fsck3-crashed.img" ] || { echo "runner: $name: run fsck3_crash first" >&2; exit 1; }
          cp "$ROOT/target/test-fsck3-crashed.img" "$fsck_img" ;;
        fsck3*)
          truncate -s 512M "$fsck_img"
          PATH="$PATH:/sbin:/usr/sbin" mkfs.ext3 -q -F -b 4096 -L scratch "$fsck_img" ;;
        *)
          truncate -s 512M "$fsck_img"
          PATH="$PATH:/sbin:/usr/sbin" mkfs.ext2 -q -F -b 1024 -L scratch "$fsck_img" ;;
      esac ;;
    mbr*)
      # Kellos's data partition on an MBR disk next to Linux, plus disks whose
      # partitions must not count as Kellos's (tools/mkmbrtest.sh; made fresh).
      "$ROOT/tools/mkmbrtest.sh" make "$ROOT/target" ;;
    installer*)
      # kellos-install onto a disk like the NVMe, from a payload disk (tools/mkinsttest.sh).
      "$ROOT/tools/mkinsttest.sh" make "$ROOT/target"
      KELLOS_TEST_TIMEOUT=${KELLOS_TEST_TIMEOUT:-900} ;;
    claude*)
      # Claude Code (tests/claude.rs): glibc is on the test disk (build.rs); the program
      # goes on a USB stick's KELLOS-DATA partition by tools/install-claude.sh --image,
      # as on a real install. Remade when the host's claude or the script changes.
      mem=${KELLOS_MEM:-3G}
      KELLOS_TEST_TIMEOUT=${KELLOS_TEST_TIMEOUT:-900}
      [ -w /dev/kvm ] && use_kvm=1
      claude_bin="$(readlink -f "${KELLOS_CLAUDE:-$(command -v claude || echo "$HOME/.local/bin/claude")}" 2>/dev/null || true)"
      claude_img="$ROOT/target/test-claude.img"
      if [ -z "$claude_bin" ] || [ ! -x "$claude_bin" ]; then
        echo "runner: $name: no claude on this host (KELLOS_CLAUDE=path)" >&2; exit 1
      fi
      if [ ! -f "$claude_img" ] || [ "$claude_bin" -nt "$claude_img" ] || [ "$ROOT/tools/install-claude.sh" -nt "$claude_img" ]; then
        rm -f "$claude_img"
        truncate -s 1G "$claude_img"
        PATH="$PATH:/sbin:/usr/sbin" sfdisk -q "$claude_img" <<'GPT'
label: gpt
first-lba: 2048
start=2048, size=2093056, type=326B31F5-4C58-4EE9-806B-4EBBC6B98DDC, name="KELLOS-DATA"
GPT
        PATH="$PATH:/sbin:/usr/sbin" mkfs.ext3 -q -F -b 4096 -L KELLOS-DATA -E offset=$((2048 * 512)) "$claude_img" $((2093056 / 8))
        bash "$ROOT/tools/install-claude.sh" --claude "$claude_bin" --image "$claude_img" --offset $((2048 * 512)) >/dev/null \
          || { rm -f "$claude_img"; echo "runner: tools/install-claude.sh --image failed" >&2; exit 1; }
      fi
      # A writable copy: the test writes ~/.claude.
      cp --sparse=always "$claude_img" "$OUT/claude-run.img" ;;
    git*)
      # Debian's git (tests/git.rs): glibc is on the test disk (build.rs); git goes on a
      # USB stick's KELLOS-DATA partition by tools/install-git.sh --image, as on a real
      # install. Remade when the host's git or the script changes.
      KELLOS_TEST_TIMEOUT=${KELLOS_TEST_TIMEOUT:-900}
      [ -w /dev/kvm ] && use_kvm=1
      git_img="$ROOT/target/test-git.img"
      if [ ! -f "$git_img" ] || [ /usr/bin/git -nt "$git_img" ] || [ "$ROOT/tools/install-git.sh" -nt "$git_img" ]; then
        rm -f "$git_img"
        truncate -s 256M "$git_img"
        PATH="$PATH:/sbin:/usr/sbin" sfdisk -q "$git_img" <<'GPT'
label: gpt
first-lba: 2048
start=2048, size=520192, type=326B31F5-4C58-4EE9-806B-4EBBC6B98DDC, name="KELLOS-DATA"
GPT
        PATH="$PATH:/sbin:/usr/sbin" mkfs.ext3 -q -F -b 4096 -L KELLOS-DATA -E offset=$((2048 * 512)) "$git_img" $((520192 / 8))
        bash "$ROOT/tools/install-git.sh" --image "$git_img" --offset $((2048 * 512)) >/dev/null \
          || { rm -f "$git_img"; echo "runner: tools/install-git.sh --image failed" >&2; exit 1; }
      fi
      # A writable copy: the test makes repositories in /root.
      cp --sparse=always "$git_img" "$OUT/git-run.img" ;;
    pkg*)
      # kpkg (tests/pkg.rs, docs/packages.md): a USB stick with a fresh KELLOS-DATA
      # partition whose /etc/kpkg points at test repositories, target/test-pkg-repo/,
      # signed by target/test-pkg.key and served over HTTPS at 10.0.2.100 by
      # test/serve.py in the kpkg checkout (KELLOS_PKG), with a certificate from a test
      # CA (target/pkg-tls) that the stick's /etc/kpkg/ca trusts. a: hello 1.0 (kpkg's
      # test/), ca-certificates and git (its recipes/); b: hello 2.0 and the same; c: b
      # with its list changed after signing; d: b with hello's package changed after
      # signing. a and b also hold hello-native (test/), a native Kellos program with
      # its own library.
      case "$name" in pkg_rust*|pkg_apps*|pkg_python*|pkg_devtools*|pkg_buildtools*|pkg_clitools*) KELLOS_TEST_TIMEOUT=${KELLOS_TEST_TIMEOUT:-2400} ;; esac
      KELLOS_TEST_TIMEOUT=${KELLOS_TEST_TIMEOUT:-900}
      [ -w /dev/kvm ] && use_kvm=1
      . "$ROOT/tools/lib/config.sh" "$ROOT"
      # kpkg's recipes build with this tree (its libc, toolchain settings).
      P="$KELLOS_PKG"; export KELLOS="$ROOT"
      [ -x "$P/tools/pkg-build.sh" ] || { echo "runner: no kpkg checkout at $P (tools/build-kpkg.sh clones it)" >&2; exit 1; }
      [ -x "$ROOT/user/prebuilt/kpkg/usr/bin/kpkg" ] || { echo "runner: no kpkg in the image: run tools/build-kpkg.sh, then build again" >&2; exit 1; }
      pkg_repo="$ROOT/target/test-pkg-repo"; pkg_key="$ROOT/target/test-pkg.key"
      if [ ! -f "$pkg_repo/d/index.json" ] || [ -n "$(find "$P/test" "$P/recipes" "$P/kpkg/src" "$P/tools/pkg-build.sh" /usr/bin/git -newer "$pkg_repo/d/index.json" | head -1)" ]; then
        rm -rf "$pkg_repo"
        HELLO_VERSION=1.0 bash "$P/tools/pkg-build.sh" --out "$pkg_repo/a" "$P/test/hello.sh" "$P/test/hello-native.sh" \
          "$P/recipes/ca-certificates.sh" "$P/recipes/git.sh" >/dev/null || { echo "runner: building the test packages failed" >&2; exit 1; }
        HELLO_VERSION=2.0 bash "$P/tools/pkg-build.sh" --out "$pkg_repo/b" "$P/test/hello.sh" >/dev/null
        cp "$pkg_repo"/a/ca-certificates_* "$pkg_repo"/a/git_* "$pkg_repo"/a/hello-native_* "$pkg_repo/b/"
        kr="$P/target/kpkg-host/release/kpkg-repo"
        [ -f "$pkg_key" ] || "$kr" keygen "$pkg_key" >/dev/null
        "$kr" index "$pkg_repo/a" "$pkg_key" >/dev/null
        "$kr" index "$pkg_repo/b" "$pkg_key" >/dev/null
        cp -r "$pkg_repo/b" "$pkg_repo/c"; sed -i 's/Says hello/Says HELLO/' "$pkg_repo/c/index.json"
        cp -r "$pkg_repo/b" "$pkg_repo/d"; printf X | dd of="$pkg_repo/d/hello_2.0.kpkg" bs=1 seek=100 conv=notrunc 2>/dev/null
      fi
      # pkg_apps*: native GCC and Firefox (recipes/{gcc,firefox}.sh) from
      # repository x; 4 GiB of RAM and a 3 GiB stick.
      # pkg_buildtools*: perl, m4, autoconf, automake, libtool, bison, flex, patch,
      # diffutils with gcc, make and pkgconf from repository g, and GNU hello's tarball;
      # 3 GiB of RAM and a 2 GiB stick.
      # pkg_clitools*: vim, nano, htop, tmux, less, tree, zip, unzip, xz, zstd, jq, rsync,
      # sqlite, openssh, coreutils and dbus from repository t; 2 GiB of RAM and a 1 GiB stick.
      # pkg_devtools*: gcc, curl, make, cmake, ninja and pkgconf from repository v; 3 GiB
      # of RAM and a 2 GiB stick.
      # pkg_python*: Python (recipes/python.sh) and ca-certificates from repository
      # p; 2 GiB of RAM and a 1 GiB stick.
      # pkg_rusttools*: ripgrep, fd, bat, eza, hyperfine and zoxide from repository u; 2 GiB
      # of RAM and a 1 GiB stick.
      # pkg_rust*: the native Rust toolchain (recipes/rust.sh) from repository r,
      # built from the Kellos toolchain's dist tarballs when they are newer; 3 GiB of
      # RAM (rustc) and a 2 GiB stick.
      pkg_sectors=1044480 pkg_list=a
      case "$name" in
        pkg_apps*)
          mem=4G pkg_sectors=6283264 pkg_list=x
          if [ ! -f "$pkg_repo/x/index.json" ] || [ -n "$(find "$P/recipes/gcc.sh" "$P/recipes/firefox.sh" \
               "$ROOT/tools/lib/firefox-data.sh" /usr/lib/firefox-esr/firefox-esr -newer "$pkg_repo/x/index.json" | head -1)" ]; then
            rm -rf "$pkg_repo/x"
            bash "$P/tools/pkg-build.sh" --out "$pkg_repo/x" --key "$pkg_key" "$P/recipes/gcc.sh" "$P/recipes/firefox.sh" >/dev/null \
              || { echo "runner: building the gcc and firefox packages failed" >&2; exit 1; }
          fi ;;
        pkg_buildtools*)
          mem=3G pkg_sectors=4186112 pkg_list=g
          if [ ! -f "$pkg_repo/g/index.json" ] || [ -n "$(find "$P/recipes" "$P/tools/build-kellos-native.sh" "$KELLOS_TOOLCHAIN_DIR/native-gcc/bin/gcc" \
               -newer "$pkg_repo/g/index.json" | head -1)" ]; then
            rm -rf "$pkg_repo/g"
            bash "$P/tools/pkg-build.sh" --out "$pkg_repo/g" --key "$pkg_key" "$P"/recipes/{ca-certificates,gcc,make,pkgconf,curl}.sh \
              "$P"/recipes/{perl,m4,autoconf,automake,libtool,bison,flex,patch,diffutils}.sh >/dev/null \
              || { echo "runner: building the build tool packages failed" >&2; exit 1; }
          fi
          # GNU hello's release, for building from a tarball (tests/pkg_buildtools.rs).
          h="$pkg_repo/g/hello-2.12.3.tar.gz"
          [ -f "$h" ] || curl -fsSL -o "$h" https://ftp.gnu.org/gnu/hello/hello-2.12.3.tar.gz
          echo "0d5f60154382fee10b114a1c34e785d8b1f492073ae2d3a6f7b147687b366aa0  $h" | sha256sum -c --quiet - \
            || { rm -f "$h"; echo "runner: hello-2.12.3.tar.gz doesn't match its checksum" >&2; exit 1; } ;;
        pkg_clitools*)
          mem=2G pkg_sectors=2093056 pkg_list=t
          if [ ! -f "$pkg_repo/t/index.json" ] || [ -n "$(find "$P/recipes" "$P/tools/build-kellos-native.sh" \
               -newer "$pkg_repo/t/index.json" | head -1)" ]; then
            rm -rf "$pkg_repo/t"
            bash "$P/tools/pkg-build.sh" --out "$pkg_repo/t" --key "$pkg_key" \
              "$P"/recipes/{vim,nano,htop,tmux,less,tree,zip,unzip,xz,zstd,jq,rsync,sqlite,openssh,coreutils,dbus}.sh >/dev/null \
              || { echo "runner: building the command-line tool packages failed" >&2; exit 1; }
          fi ;;
        pkg_devtools*)
          mem=3G pkg_sectors=4186112 pkg_list=v
          if [ ! -f "$pkg_repo/v/index.json" ] || [ -n "$(find "$P/recipes" "$P/tools/build-kellos-native.sh" "$KELLOS_TOOLCHAIN_DIR/native-gcc/bin/gcc" \
               -newer "$pkg_repo/v/index.json" | head -1)" ]; then
            rm -rf "$pkg_repo/v"
            bash "$P/tools/pkg-build.sh" --out "$pkg_repo/v" --key "$pkg_key" "$P/recipes/ca-certificates.sh" "$P/recipes/gcc.sh" \
              "$P"/recipes/{curl,make,cmake,ninja,pkgconf}.sh >/dev/null || { echo "runner: building the developer tool packages failed" >&2; exit 1; }
          fi ;;
        pkg_python*)
          mem=2G pkg_sectors=2093056 pkg_list=p
          if [ ! -f "$pkg_repo/p/index.json" ] || [ -n "$(find "$P/recipes/python.sh" "$P/recipes/ca-certificates.sh" \
               "$P/tools/build-kellos-python.sh" -newer "$pkg_repo/p/index.json" | head -1)" ]; then
            rm -rf "$pkg_repo/p"
            bash "$P/tools/pkg-build.sh" --out "$pkg_repo/p" --key "$pkg_key" "$P/recipes/ca-certificates.sh" "$P/recipes/python.sh" >/dev/null \
              || { echo "runner: building the python package failed" >&2; exit 1; }
          fi ;;
        pkg_rusttools*)
          mem=2G pkg_sectors=2093056 pkg_list=u
          if [ ! -f "$pkg_repo/u/index.json" ] || [ -n "$(find "$P/recipes" "$P/tools/build-kellos-rust.sh" \
               -newer "$pkg_repo/u/index.json" | head -1)" ]; then
            rm -rf "$pkg_repo/u"
            bash "$P/tools/pkg-build.sh" --out "$pkg_repo/u" --key "$pkg_key" \
              "$P"/recipes/{ripgrep,fd,bat,eza,hyperfine,zoxide}.sh >/dev/null \
              || { echo "runner: building the Rust tool packages failed" >&2; exit 1; }
          fi ;;
        pkg_rust*)
          mem=3G pkg_sectors=4186112 pkg_list=r
          if [ ! -f "$pkg_repo/r/index.json" ] || [ -n "$(find "$KELLOS_TOOLCHAIN_DIST" "$P/recipes/rust.sh" -newer "$pkg_repo/r/index.json" | head -1)" ]; then
            rm -rf "$pkg_repo/r"
            bash "$P/tools/pkg-build.sh" --out "$pkg_repo/r" --key "$pkg_key" "$P/recipes/rust.sh" >/dev/null \
              || { echo "runner: building the rust package failed (KELLOS_TOOLCHAIN_DIST)" >&2; exit 1; }
          fi ;;
      esac
      bash "$P/test/tls.sh" "$ROOT/target/pkg-tls" 10.0.2.100
      pkg_img="$OUT/pkg-run-$name.img"
      rm -f "$pkg_img"
      truncate -s $(( (pkg_sectors + 4096) * 512 )) "$pkg_img"
      printf 'label: gpt\nfirst-lba: 2048\nstart=2048, size=%s, type=326B31F5-4C58-4EE9-806B-4EBBC6B98DDC, name="KELLOS-DATA"\n' "$pkg_sectors" |
        PATH="$PATH:/sbin:/usr/sbin" sfdisk -q "$pkg_img"
      PATH="$PATH:/sbin:/usr/sbin" mkfs.ext3 -q -F -b 4096 -L KELLOS-DATA -E offset=$((2048 * 512)) "$pkg_img" $((pkg_sectors / 8))
      pkg_tmp="$(mktemp -d)"
      echo "https://10.0.2.100/$pkg_list/" > "$pkg_tmp/repos"
      printf 'mkdir /root\nsif /root mode 040700\nmkdir /etc\nmkdir /etc/kpkg\nmkdir /etc/kpkg/keys\nmkdir /etc/kpkg/ca\nwrite %s /etc/kpkg/repos\nwrite %s /etc/kpkg/keys/test.pub\nwrite %s /etc/kpkg/ca/test.pem\n' \
        "$pkg_tmp/repos" "$pkg_key.pub" "$ROOT/target/pkg-tls/ca.crt" > "$pkg_tmp/cmds"
      PATH="$PATH:/sbin:/usr/sbin" debugfs -w -f "$pkg_tmp/cmds" "$pkg_img?offset=$((2048 * 512))" >/dev/null 2>&1
      rm -rf "$pkg_tmp"
      rm -f "$OUT/pkg-port"
      python3 "$P/test/serve.py" "$pkg_repo" "$ROOT/target/pkg-tls/server.crt" "$ROOT/target/pkg-tls/server.key" "$OUT/pkg-port" &
      tls_pid=$!
      for _ in $(seq 50); do [ -s "$OUT/pkg-port" ] && break; sleep 0.1; done
      [ -s "$OUT/pkg-port" ] || { echo "runner: the test HTTPS server didn't start" >&2; exit 1; }
      pkg_port=$(cat "$OUT/pkg-port") ;;
    persist*)
      # A USB stick with only a KELLOS-DATA partition (ext3, 4 KiB blocks, as the
      # installer makes it): fresh for persist1*, holding a file at its top level as
      # an older tools/flashusb.sh left /root; persist2* boots again from it.
      persist_img="$ROOT/target/test-persist.img"
      case "$name" in
        persist1*)
          rm -f "$persist_img" "$OUT/persist-data.img"
          truncate -s 64M "$persist_img"
          PATH="$PATH:/sbin:/usr/sbin" sfdisk -q "$persist_img" <<'GPT'
label: gpt
first-lba: 2048
start=2048, size=126976, type=326B31F5-4C58-4EE9-806B-4EBBC6B98DDC, name="KELLOS-DATA"
GPT
          truncate -s $(( 126976 * 512 )) "$OUT/persist-data.img"
          PATH="$PATH:/sbin:/usr/sbin" mkfs.ext3 -q -F -b 4096 -L KELLOS-DATA "$OUT/persist-data.img"
          echo "legacy from an old stick" > "$OUT/legacy.txt"
          PATH="$PATH:/sbin:/usr/sbin" debugfs -w -R "write $OUT/legacy.txt legacy.txt" "$OUT/persist-data.img" >/dev/null 2>&1
          dd if="$OUT/persist-data.img" of="$persist_img" bs=512 seek=2048 conv=notrunc status=none
          rm -f "$OUT/persist-data.img" "$OUT/legacy.txt" ;;
        *) [ -f "$persist_img" ] || { echo "runner: $name: run persist1_fresh first" >&2; exit 1; } ;;
      esac ;;
    fat*)
      # A fresh copy of the FAT test disk: the test writes to it (tests/fat.rs).
      cp "$ROOT/target/test-fat-pristine.img" "$ROOT/target/test-fat.img" ;;
    rustc*)
      # A Rust toolchain disk instead of the test disk, and room for rustc
      # (tests/rustc.rs): the native x86_64-unknown-kellos toolchain when it has been
      # built (tools/build-kellos-toolchain.sh), else the host's (tools/install-rust.sh).
      # Rebuilt when the installer or the toolchain changes.
      mem=${KELLOS_MEM:-3G}
      rust_img="$ROOT/target/test-rust.img"
      dist="$(. "$ROOT/tools/lib/config.sh" "$ROOT"; echo "$KELLOS_TOOLCHAIN_DIST")"
      native=$(ls "$dist"/rustc-*-x86_64-unknown-kellos.tar.xz 2>/dev/null | head -1 || true)
      if [ -n "$native" ]; then installer="$ROOT/tools/install-kellos-toolchain.sh"; else installer="$ROOT/tools/install-rust.sh"; fi
      if [ ! -f "$rust_img" ] || [ "$installer" -nt "$rust_img" ] || { [ -n "$native" ] && [ "$native" -nt "$rust_img" ]; } \
         || [ "$(cat "$rust_img.installer" 2>/dev/null)" != "$installer" ]; then
        rm -f "$rust_img"
        bash "$installer" "$rust_img" >/dev/null || { echo "runner: $installer failed" >&2; exit 1; }
        echo "$installer" > "$rust_img.installer"
      fi ;;
    selfhost*)
      # Kellos builds itself (tests/selfhost.rs) on a disk with the native Rust toolchain,
      # GCC, vendored crates and this source tree, written to (the runner reads the
      # result back afterwards): made fresh every run. cache=unsafe: each guest cache
      # flush (sync, fsync, journal commits) would be an fsync of this image on the host;
      # the image is thrown away unless QEMU exits normally, so nothing needs them.
      mem=${KELLOS_MEM:-6G}
      KELLOS_SMP=${KELLOS_SMP:-8}
      KELLOS_TEST_TIMEOUT=${KELLOS_TEST_TIMEOUT:-3600}
      rust_img="$ROOT/target/test-selfhost.img"
      rust_img_writable=1
      bash "$ROOT/tools/install-selfhost.sh" "$rust_img" >/dev/null || { echo "runner: tools/install-selfhost.sh failed" >&2; exit 1; }
      [ -w /dev/kvm ] && use_kvm=1
      # `echo nmi | socat - UNIX-CONNECT:target/boot/selfhost-monitor.sock` dumps the
      # tasks to the serial log if the build hangs (smp::nmi).
      monitor_sock="$OUT/selfhost-monitor.sock" ;;
    wifi_card*) # a real card's timing (tools/wifi-test/card.sh)
      [ -w /dev/kvm ] && use_kvm=1 ;;
    golang*)
      # user/go/gotest on a copy of the test disk, if there is a Go compiler
      # (tests/golang.rs). Nothing is downloaded: it uses only the standard library.
      mem=1G
      go=$(command -v go || { [ -x "$HOME/go/bin/go" ] && echo "$HOME/go/bin/go"; } || true)
      if [ -n "$go" ]; then
        rust_img="$ROOT/target/test-go.img"
        (cd "$ROOT/user/go/gotest" && GOPATH="$ROOT/target/go/path" GOCACHE="$ROOT/target/go/cache" GOTOOLCHAIN=local \
          GOFLAGS=-mod=mod GOPROXY=off CGO_ENABLED=0 "$go" build -ldflags="-s -w" -trimpath -o "$ROOT/target/go/gotest" .) \
          || { echo "runner: building user/go/gotest failed" >&2; exit 1; }
        cp --sparse=always "$ROOT/target/test-disk.img" "$rust_img"
        printf 'write %s gotest\nset_inode_field gotest mode 0100755\n' "$ROOT/target/go/gotest" |
          PATH="$PATH:/sbin:/usr/sbin" debugfs -w -f - "$rust_img" >/dev/null 2>&1
      fi ;;
    virtio*)
      # Scratch disks of this run's own (the virtio suites may run side by side).
      for x in a:32M b:16M c:24M d:16M; do
        rm -f "$OUT/$name-${x%:*}.img"; truncate -s "${x#*:}" "$OUT/$name-${x%:*}.img"
      done ;;
    swap*)
      # Less RAM than the test uses, and a blank 512 MiB disk to swap to (tests/swap.rs).
      mem=256M
      rm -f "$ROOT/target/test-swap.img"
      truncate -s 512M "$ROOT/target/test-swap.img"
      # Room for a 64 MiB swap file, which the test disk as build.rs makes it hasn't.
      rust_img="$ROOT/target/test-swapfile.img"
      cp --sparse=always "$ROOT/target/test-disk.img" "$rust_img"
      if [ "$(stat -c %s "$rust_img")" -lt $((256 << 20)) ]; then
        truncate -s 256M "$rust_img"
        PATH="$PATH:/sbin:/usr/sbin" resize2fs -f "$rust_img" >/dev/null 2>&1
      fi ;;
  esac
fi
[ "${KELLOS_KVM:-0}" = 1 ] && use_kvm=1
smp="${KELLOS_SMP:-4}"
case "$name" in *_up-*|*_up) smp=1 ;; esac
q=(qemu-system-x86_64 -m "$mem" -smp "$smp" -serial "$serial" -no-reboot)
[ "${use_kvm:-0}" = 1 ] && q+=(-accel kvm -cpu host)
[ -n "${KELLOS_MONITOR:-}" ] && monitor_sock="$KELLOS_MONITOR" # a QEMU monitor socket (an NMI dumps the tasks)
[ -n "${monitor_sock:-}" ] && { rm -f "$monitor_sock"; q+=(-monitor "unix:$monitor_sock,server,nowait"); }
case "$MACHINE" in
  q35) q+=(-machine q35) ;;
  pc)  q+=(-machine pc) ;;
  *) echo "runner: unknown KELLOS_MACHINE=$MACHINE" >&2; exit 1 ;;
esac
if [ "$BOOT" = uefi ]; then
  OVMF_CODE=/usr/share/OVMF/OVMF_CODE_4M.fd
  vars="$OUT/$name-OVMF_VARS_4M.fd"
  cp /usr/share/OVMF/OVMF_VARS_4M.fd "$vars" # fresh NVRAM every boot
  q+=(-drive "if=pflash,format=raw,unit=0,readonly=on,file=$OVMF_CODE"
      -drive "if=pflash,format=raw,unit=1,file=$vars")
fi
# Disks: the boot image is disk 0, the ext2 data disk is disk 1. `if=ide` puts them on
# the PIIX IDE primary channel (master/slave) on pc, on AHCI ports 0/1 on q35.
q+=(-drive "format=raw,file=$img,if=ide,index=0")

qmp=""
qmp_tool=() # what drives QEMU over $qmp during the test (default: tools/qmp-keys.py)
if $test_mode; then
  # cache=unsafe: each guest cache flush (sync, fsync, every journal commit: two) is
  # an fsync of the image on the host, slow on a hard disk, and none is needed: QEMU
  # exits normally, so every write the guest made is in the image. No cache mode loses
  # the unflushed writes of a "crash", so the crash tests check the order of writes,
  # not of flushes; fsck3_flush checks the flush barriers from the guest's side.
  if [ -n "$fsck_img" ]; then data="file=$fsck_img,format=raw,if=ide,index=1,cache=unsafe"
  elif [ -n "${rust_img:-}" ]; then data="file=$rust_img,format=raw,if=ide,index=1$([ -n "${rust_img_writable:-}" ] && echo ,cache=unsafe || echo ,snapshot=on)"
  else data="file=$ROOT/target/test-disk.img,format=raw,if=ide,index=1,snapshot=on"; fi
  q+=(-device isa-debug-exit,iobase=0xf4,iosize=0x04 -display none
      -drive "$data"
      # edu (PCI 1234:11e8) raises MSIs on command; nvme (1b36:0010, no namespace) is
      # the MSI-X test device. See tests/msi.rs.
      -device edu -device nvme,serial=kellos-msix)
  case "$name" in
    igb*|nohw*|nettools*|wifi*|pkg*|virtio*) ;;
    *) q+=(-netdev user,id=net0 -device e1000,netdev=net0) ;;
  esac
  case "$name" in
    pcie_q35*) q+=(-machine q35 -device pcie-root-port,id=rp0,chassis=1,bus=pcie.0) ;;
    iommu*)
      # An AMD IOMMU in front of everything, plus a device of each DMA-using driver:
      # an NVMe disk, an xHCI controller with a hub, and HD Audio (tests/iommu.rs).
      q+=(-device amd-iommu
          -drive "file=$ROOT/target/test-nvme.img,if=none,id=nvm0,format=raw"
          -device nvme,serial=kellos-nvme0,drive=nvm0
          -device qemu-xhci,id=xhci -device usb-hub,bus=xhci.0,port=1
          -audiodev none,id=snd0 -device ich9-intel-hda,id=hda -device hda-output,audiodev=snd0,bus=hda.0) ;;
    nvme*)
      # A 512-byte-sector scratch disk, a 4 KiB-sector scratch namespace, and a GPT disk
      # (KELLOS + OTHER partitions, read through a snapshot).
      q+=(-drive "file=$ROOT/target/test-nvme.img,if=none,id=nvm0,format=raw"
          -device nvme,serial=kellos-nvme0,drive=nvm0
          -device nvme,serial=kellos-nvme4k,id=nvme4k
          -drive "file=$ROOT/target/test-nvme4k.img,if=none,id=nvm1,format=raw"
          -device nvme-ns,drive=nvm1,bus=nvme4k,nsid=1,logical_block_size=4096,physical_block_size=4096
          -drive "file=$ROOT/target/test-gpt.img,if=none,id=nvm2,format=raw,snapshot=on"
          -device nvme,serial=kellos-gpt,drive=nvm2) ;;
    xhci*)
      # A keyboard on a root port and another behind a hub; tools/qmp-keys.py types on
      # them. QMP input-send-event can only address a keyboard through the display it is
      # bound to, so each gets its own (vga0, vga1). No vc consoles (-monitor/-parallel
      # none): QEMU 10 aborts looking up a device name among fixed text consoles.
      qmp="$OUT/$name.qmp"
      q+=(-vga none -device VGA,id=vga0 -device secondary-vga,id=vga1 -monitor none -parallel none
          -device qemu-xhci,id=xhci
          -device usb-kbd,id=kbd0,bus=xhci.0,port=1,display=vga0
          -device usb-hub,id=hub0,bus=xhci.0,port=2
          -device usb-kbd,id=kbd1,bus=xhci.0,port=2.1,display=vga1
          -qmp "unix:$qmp,server=on,wait=off") ;;
    igb*) q+=(-netdev user,id=net0 -device igb,netdev=net0) ;;
    virtio*)
      # Every virtio device Kellos drives (tests/virtio/common.rs). virtio_legacy*: those
      # that can be are the 0.9.5 kind; virtio_intx*: without MSI-X; virtio_iommu*: behind an AMD IOMMU, by its
      # addresses. tools/virtio-host.py is the host's side of the test.
      opt=disable-legacy=on,disable-modern=off; vopt=$opt
      case "$name" in
        virtio_legacy*) opt=disable-legacy=off,disable-modern=on ;;
        virtio_intx*) opt=$opt,vectors=0; vopt=$opt ;;
        virtio_iommu*) q+=(-device amd-iommu,device-iotlb=on); opt=$opt,iommu_platform=on,ats=on; vopt=$opt ;;
      esac
      qmp="$OUT/$name.qmp"
      vs="$OUT/$name"
      rm -f "$vs.ctl" "$vs.hvc" "$vs.port" "$vs.wav"
      # Two shared directories: one whose owners and modes are kept in extended
      # attributes, and one where everything is the user's who runs this.
      rm -rf "$vs-share" "$vs-plain"; mkdir -p "$vs-share" "$vs-plain"
      cid=$((1000 + $$ % 1000000))
      qmp_tool=(python3 "$ROOT/tools/virtio-host.py" "$qmp" "$vs" "$cid")
      # (vhost can't translate addresses for this IOMMU.)
      case "$name" in virtio_iommu*) ;; *) [ -w /dev/vhost-vsock ] && q+=(-device "vhost-vsock-pci,disable-legacy=on,guest-cid=$cid") ;; esac
      q+=(-vga none -device "virtio-vga,$vopt"
          -drive "file=$vs-a.img,if=none,id=va,format=raw" -device "virtio-blk-pci,$opt,drive=va,serial=kellos-vda"
          -drive "file=$vs-b.img,if=none,id=vb,format=raw"
          -device "virtio-blk-pci,$opt,drive=vb,serial=kellos-vdb,logical_block_size=4096,physical_block_size=4096"
          -drive "file=$ROOT/target/test-gpt.img,if=none,id=vc,format=raw,readonly=on" -device "virtio-blk-pci,$opt,drive=vc,serial=kellos-vdc"
          -device "virtio-scsi-pci,$opt,id=scsi0"
          -drive "file=$vs-c.img,if=none,id=sa,format=raw" -device scsi-hd,bus=scsi0.0,scsi-id=2,lun=0,drive=sa
          -drive "file=$vs-d.img,if=none,id=sb,format=raw"
          -device scsi-hd,bus=scsi0.0,scsi-id=5,lun=3,drive=sb,logical_block_size=4096,physical_block_size=4096
          -netdev user,id=net0 -device "virtio-net-pci,$opt,netdev=net0,id=nic0"
          -device "virtio-rng-pci,$opt" -device "virtio-balloon-pci,$opt"
          -device "virtio-keyboard-pci,$vopt" -device "virtio-mouse-pci,$vopt" -device "virtio-tablet-pci,$vopt"
          -fsdev "local,id=share,path=$vs-share,security_model=mapped-xattr" -device "virtio-9p-pci,$opt,fsdev=share,mount_tag=share"
          -fsdev "local,id=plain,path=$vs-plain,security_model=none" -device "virtio-9p-pci,$opt,fsdev=plain,mount_tag=plain"
          -audiodev "wav,id=snd0,path=$vs.wav" -device "virtio-sound-pci,$vopt,audiodev=snd0"
          -device "virtio-serial-pci,$opt,id=vser"
          -chardev "socket,id=hvc,path=$vs.hvc,server=on,wait=off" -device virtconsole,bus=vser.0,chardev=hvc
          -chardev "socket,id=vport,path=$vs.port,server=on,wait=off"
          -device virtserialport,bus=vser.0,chardev=vport,name=org.kellos.test
          -chardev "socket,id=ctl,path=$vs.ctl,server=on,wait=on" -device isa-debugcon,iobase=0xe9,chardev=ctl
          -qmp "unix:$qmp,server=on,wait=off") ;;
    amdgpu*)
      # No Radeon in QEMU: a second display for Linux's bochs DRM driver, which runs on
      # the same DRM core, TTM and glue (tests/amdgpu.rs).
      q+=(-device bochs-display) ;;
    nettools*)
      # eth0 as usual, with 10.0.2.100:443 leading to a TLS server on the host (openssl
      # s_server -www, self-signed; each guest connection runs a socat bridge to it), and
      # eth1 on a second user-mode network, 10.0.3.0/24 and fec1::/64 (gateway 10.0.3.2).
      tls_key="$ROOT/target/tls-test.key"; tls_crt="$ROOT/target/tls-test.crt"
      [ -f "$tls_crt" ] || openssl req -x509 -newkey rsa:2048 -nodes -keyout "$tls_key" -out "$tls_crt" \
          -days 3650 -subj /CN=kellos-test >/dev/null 2>&1
      tls_port=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
      openssl s_server -quiet -accept "127.0.0.1:$tls_port" -www -cert "$tls_crt" -key "$tls_key" >/dev/null 2>&1 &
      tls_pid=$!
      q+=(-netdev "user,id=net0,guestfwd=tcp:10.0.2.100:443-cmd:socat - TCP:127.0.0.1:$tls_port" -device e1000,netdev=net0
          -netdev user,id=net1,net=10.0.3.0/24,ipv6-net=fec1::/64 -device e1000,netdev=net1) ;;
    ext4*) q+=(-drive "file=$ROOT/target/test-ext.img,format=raw,if=ide,index=2,snapshot=on") ;;
    fat*) q+=(-drive "file=$ROOT/target/test-fat.img,format=raw,if=ide,index=2") ;;
    swap*) q+=(-drive "file=$ROOT/target/test-swap.img,format=raw,if=ide,index=2") ;;
    sound*)
      # An ICH9 HD Audio controller with QEMU's output codec, recorded to a WAV file
      # that tools/wavcheck.py checks afterwards for the tones tests/sound.rs plays.
      rm -f "$ROOT/target/test-sound.wav"
      q+=(-audiodev "wav,id=snd0,path=$ROOT/target/test-sound.wav" -device ich9-intel-hda,id=hda
          -device hda-output,audiodev=snd0,bus=hda.0) ;;
    installer*)
      for x in target payload; do
        q+=(-drive "file=$ROOT/target/test-inst-$x.img,if=none,id=inst$x,format=raw,cache=unsafe"
            -device "nvme,serial=kellos-inst-$x,drive=inst$x")
      done ;;
    mbr*)
      for x in a b c; do
        q+=(-drive "file=$ROOT/target/test-mbr-$x.img,if=none,id=mbr$x,format=raw,cache=unsafe"
            -device "nvme,serial=kellos-mbr-$x,drive=mbr$x")
      done ;;
    claude*)
      q+=(-device qemu-xhci,id=xhci
          -drive "file=$OUT/claude-run.img,if=none,id=stick,format=raw,cache=unsafe"
          -device usb-storage,bus=xhci.0,port=1,drive=stick) ;;
    git*)
      q+=(-device qemu-xhci,id=xhci
          -drive "file=$OUT/git-run.img,if=none,id=stick,format=raw,cache=unsafe"
          -device usb-storage,bus=xhci.0,port=1,drive=stick) ;;
    pkg*)
      q+=(-device qemu-xhci,id=xhci
          -drive "file=$OUT/pkg-run-$name.img,if=none,id=stick,format=raw,cache=unsafe"
          -device usb-storage,bus=xhci.0,port=1,drive=stick
          -netdev "user,id=net0,guestfwd=tcp:10.0.2.100:443-cmd:socat - TCP:127.0.0.1:$pkg_port" -device e1000,netdev=net0) ;;
    persist*)
      q+=(-device qemu-xhci,id=xhci
          -drive "file=$ROOT/target/test-persist.img,if=none,id=stick,format=raw,cache=unsafe"
          -device usb-storage,bus=xhci.0,port=1,drive=stick) ;;
    usbstick*)
      q+=(-device qemu-xhci,id=xhci
          -drive "file=$ROOT/target/test-usbstick.img,if=none,id=stick,format=raw"
          -device usb-storage,bus=xhci.0,port=1,drive=stick) ;;
    mouse*)
      # A USB mouse on root port 1 and one behind a (full-speed) hub, besides q35's PS/2
      # mouse. tools/qmp-mouse.py moves them when the test writes commands to port 0xE9
      # (isa-debugcon -> the ctl socket; wait=on: QEMU starts the guest only once the
      # script is connected, so no command is lost).
      qmp="$OUT/$name.qmp"
      ctl="$OUT/$name.ctl"
      rm -f "$ctl"
      qmp_tool=(python3 "$ROOT/tools/qmp-mouse.py" "$qmp" "$ctl")
      q+=(-monitor none -parallel none
          -device qemu-xhci,id=xhci
          -device usb-mouse,id=mouse0,bus=xhci.0,port=1
          -device usb-hub,id=hub0,bus=xhci.0,port=2
          -device usb-mouse,id=mouse1,bus=xhci.0,port=2.1
          -chardev "socket,id=ctl,path=$ctl,server=on,wait=on"
          -device isa-debugcon,iobase=0xe9,chardev=ctl
          -qmp "unix:$qmp,server=on,wait=off") ;;
    nohw*)
      # No 8042, PIT or HPET (q35 options), no VGA, no NIC: boot must carry on. Under
      # SeaBIOS the VGA stays: bootloader 0.11's BIOS stage needs VBE to set a video mode
      # and hangs before the kernel without it (UEFI boots fine with -vga none).
      q+=(-machine q35,i8042=off,pit=off,hpet=off -nic none)
      [ "$BOOT" = uefi ] && q+=(-vga none) ;;
  esac
else
  # Host localhost:8080 -> guest :80 (try `httpd -f -p 80 -h /etc &`, then curl
  # localhost:8080/motd), localhost:2323 -> guest :23 (telnetd / nc -l -p 23),
  # localhost:2222 -> guest :22 (ssh; docs/ssh.md).
  disk="${KELLOS_DISK:-$ROOT/disk.img}"
  snap=""; [ "${KELLOS_SNAPSHOT:-0}" = 1 ] && snap=",snapshot=on"
  if [ "${KELLOS_VIRTIO:-0}" = 1 ]; then
    # A machine of virtio devices (and the PC's own: PS/2, the serial port).
    [ "$disk" != none ] && q+=(-drive "file=$disk,format=raw,if=virtio$snap")
    KELLOS_NIC=${KELLOS_NIC:-virtio}
    q+=(-vga none -device virtio-vga -device virtio-rng-pci -device virtio-balloon-pci
        -device virtio-keyboard-pci -device virtio-mouse-pci)
  elif [ "$disk" != none ]; then q+=(-drive "file=$disk,format=raw,if=ide,index=1$snap"); fi
  fwd="hostfwd=tcp:127.0.0.1:8080-:80,hostfwd=tcp:127.0.0.1:2323-:23,hostfwd=tcp:127.0.0.1:2222-:22"
  case "${KELLOS_NIC:-e1000}" in
    e1000) q+=(-netdev "user,id=net0,$fwd" -device e1000,netdev=net0) ;;
    igb)   q+=(-netdev "user,id=net0,$fwd" -device igb,netdev=net0) ;;
    virtio) q+=(-netdev "user,id=net0,$fwd" -device virtio-net-pci,netdev=net0) ;;
    none)  q+=(-nic none) ;;
    *) echo "runner: unknown KELLOS_NIC=${KELLOS_NIC}" >&2; exit 1 ;;
  esac
  [ "${KELLOS_USB:-0}" = 1 ] && q+=(-device qemu-xhci,id=xhci -device usb-kbd,bus=xhci.0 -device usb-mouse,bus=xhci.0)
  [ -n "${KELLOS_DISPLAY:-}" ] && q+=(-display "$KELLOS_DISPLAY")
  if [ -n "$res" ]; then
    # A VGA whose EDID offers this size, with the memory for it; the bootloader asks
    # the firmware for the mode (image-builder --fb).
    w=${res%x*} h=${res#*x}
    vmem=$(( (w * h * 4 + 1048575) / 1048576 + 1 ))
    q+=(-vga none -device "VGA,edid=on,xres=$w,yres=$h,xmax=$w,ymax=$h,vgamem_mb=$vmem")
  fi
fi
# shellcheck disable=SC2206
[ -n "${KELLOS_QEMU_EXTRA:-}" ] && q+=($KELLOS_QEMU_EXTRA)
q+=("$@")

if ! $test_mode; then
  exec "${q[@]}"
fi

# isa-debug-exit: QEMU exits with (code << 1) | 1; the kernel writes 0x10 for success.
set +e
keys_pid=""
if [ -n "$qmp" ]; then
  rm -f "$qmp"
  [ ${#qmp_tool[@]} -eq 0 ] && qmp_tool=(python3 "$ROOT/tools/qmp-keys.py" "$qmp")
  "${qmp_tool[@]}" &
  keys_pid=$!
fi
timeout --foreground "${KELLOS_TEST_TIMEOUT:-300}" "${q[@]}"
rc=$?
[ -n "$keys_pid" ] && { kill "$keys_pid" 2>/dev/null; wait "$keys_pid" 2>/dev/null; }
[ -n "${tls_pid:-}" ] && { kill "$tls_pid" 2>/dev/null; wait "$tls_pid" 2>/dev/null; }
set -e
if [ "$rc" = 33 ] && [ -n "$fsck_img" ]; then
  log="$ROOT/target/${name%%-*}.log"
  set +e
  PATH="$PATH:/sbin:/usr/sbin" e2fsck -fn "$fsck_img" > "$log" 2>&1
  frc=$?
  set -e
  echo "runner: e2fsck -fn exit code $frc (report: $log)"
  cat "$log"
  case "$name" in
    fsck_clean*|fsck3_clean*|fsck3_flush*|fsck3_replay*) [ "$frc" = 0 ] || { echo "runner: $name: e2fsck found problems" >&2; exit 1; } ;;
    fsck3_crash*)
      # Kept for fsck3_replay (Kellos replays it); here the host's e2fsck replays the
      # journal of a copy, and then it must be clean.
      cp "$fsck_img" "$ROOT/target/test-fsck3-crashed.img"
      cp "$fsck_img" "$fsck_img.host"
      set +e
      PATH="$PATH:/sbin:/usr/sbin" e2fsck -E journal_only -y "$fsck_img.host" >> "$log" 2>&1
      PATH="$PATH:/sbin:/usr/sbin" e2fsck -fn "$fsck_img.host" > "$log.replayed" 2>&1
      frc=$?
      set -e
      echo "runner: after replaying the journal, e2fsck -fn exit code $frc"
      cat "$log.replayed"
      rm -f "$fsck_img.host"
      [ "$frc" = 0 ] || { echo "runner: $name: inconsistent after journal replay" >&2; exit 1; } ;;
  esac
fi
if [ "$rc" = 33 ]; then
  case "$name" in
    sound*) python3 "$ROOT/tools/wavcheck.py" "$ROOT/target/test-sound.wav" 1000:600 1500:600 2500:600 \
              || { echo "runner: $name: the tones are not in the recorded audio" >&2; exit 1; } ;;
    virtio*) python3 "$ROOT/tools/wavcheck.py" "$OUT/$name.wav" 1000:600 1500:600 2500:600 \
              || { echo "runner: $name: the tones are not in the recorded audio" >&2; exit 1; } ;;
    pkg*)
      # The test unmounts the stick at its end: the partition must be clean.
      dd if="$OUT/pkg-run-$name.img" of="$OUT/pkg-check-$name.img" bs=512 skip=2048 count="$pkg_sectors" status=none
      PATH="$PATH:/sbin:/usr/sbin" e2fsck -fn "$OUT/pkg-check-$name.img" \
        || { echo "runner: $name: the data partition is not clean after kpkg's work" >&2; exit 1; }
      rm -f "$OUT/pkg-check-$name.img" "$OUT/pkg-run-$name.img" ;;
    fat*) "$ROOT/tools/fatcheck.sh" "$ROOT/target/test-fat.img" || { echo "runner: $name: the FAT partitions are not as the test left them" >&2; exit 1; } ;;
    selfhost*)
      # The kernel Kellos built: off the disk, into a boot image, and booted.
      k="$ROOT/target/selfhost-kernel"
      rm -f "$k"
      PATH="$PATH:/sbin:/usr/sbin" debugfs -R "dump /src/kellos/target/x86_64-kellos/debug/kellos $k" "$rust_img" >/dev/null 2>&1
      [ -s "$k" ] || { echo "runner: $name: no kernel at /disk/src/kellos/target/x86_64-kellos/debug/kellos" >&2; exit 1; }
      "$IB" "$k" --uefi "$OUT/selfhost-kernel-uefi.img"
      cp /usr/share/OVMF/OVMF_VARS_4M.fd "$OUT/selfhost-kernel-OVMF_VARS_4M.fd"
      log="$ROOT/target/selfhost-kernel.log"
      set +e
      timeout --foreground 120 qemu-system-x86_64 -m 1G -smp 2 -machine q35 -no-reboot -display none \
        $([ "${use_kvm:-0}" = 1 ] && echo "-accel kvm -cpu host") \
        -drive "if=pflash,format=raw,unit=0,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd" \
        -drive "if=pflash,format=raw,unit=1,file=$OUT/selfhost-kernel-OVMF_VARS_4M.fd" \
        -drive "format=raw,file=$OUT/selfhost-kernel-uefi.img,if=ide,index=0" \
        -serial "file:$log" &
      qpid=$!
      for _ in $(seq 1 110); do grep -q 'kernel up' "$log" 2>/dev/null && break; sleep 1; done
      kill "$qpid" 2>/dev/null; wait "$qpid" 2>/dev/null
      set -e
      grep -q '\[serial\] kernel up' "$log" || { echo "runner: $name: the kernel built on Kellos did not boot (serial log: $log)" >&2; tail -20 "$log" >&2; exit 1; }
      echo "runner: $name: the kernel built on Kellos boots ($(stat -c %s "$k") bytes; serial log: $log)" ;;
    mbr*) "$ROOT/tools/mkmbrtest.sh" check "$ROOT/target" || { echo "runner: $name: the disks are not as they must be" >&2; exit 1; } ;;
    installer*) "$ROOT/tools/mkinsttest.sh" check "$ROOT/target" || { echo "runner: $name: the installed disk is not as it must be" >&2; exit 1; } ;;
    persist2*)
      # The partition must be clean and hold what persist1_fresh wrote, where it belongs.
      d="$OUT/persist-data.img"
      dd if="$ROOT/target/test-persist.img" of="$d" bs=512 skip=2048 count=126976 status=none
      PATH="$PATH:/sbin:/usr/sbin" e2fsck -fn "$d" || { echo "runner: $name: e2fsck found problems in the data partition" >&2; exit 1; }
      for f in /README /.kellos-layout /root/note.txt /root/legacy.txt /usr/local/bin/hello-persist \
               /opt/demo/bin/demo-tool /etc/profile.d/demo.sh /etc/motd /etc/passwd /var/log/test.log; do
        PATH="$PATH:/sbin:/usr/sbin" debugfs -R "stat $f" "$d" 2>/dev/null | grep -q '^Inode:' \
          || { echo "runner: $name: $f is not on the data partition" >&2; exit 1; }
      done
      PATH="$PATH:/sbin:/usr/sbin" debugfs -R "cat /etc/motd" "$d" 2>/dev/null | grep -q 'edited motd' \
        || { echo "runner: $name: /etc/motd lost its edit" >&2; exit 1; }
      echo "runner: $name: the data partition is clean and holds the files"
      rm -f "$d" ;;
    usbstick*)
      log="$ROOT/target/${name%%-*}.usblog"
      python3 "$ROOT/tools/usblog.py" --all "$ROOT/target/test-usbstick.img" > "$log" 2>&1 || true
      echo "runner: the stick's log partition (from tools/usblog.py, in $log):"
      grep '^=====' "$log" || cat "$log"
      case "$name" in
        usbstick_log*) grep -q 'usbstick: marker' "$log" || { echo "runner: $name: marker not in the stick's log" >&2; exit 1; } ;;
        usbstick_data*)
          # The data partition (4: sectors 69632..86015) must be clean and hold the file.
          dd if="$ROOT/target/test-usbstick.img" of="$ROOT/target/usbstick-data.img" bs=512 skip=69632 count=16384 status=none
          PATH="$PATH:/sbin:/usr/sbin" e2fsck -fn "$ROOT/target/usbstick-data.img" || { echo "runner: $name: e2fsck found problems in the data partition" >&2; exit 1; }
          PATH="$PATH:/sbin:/usr/sbin" debugfs -R "cat /notes/persist.txt" "$ROOT/target/usbstick-data.img" 2>/dev/null | grep -q 'written on kellos' \
            || { echo "runner: $name: /notes/persist.txt is not on the data partition" >&2; exit 1; } ;;
        usbstick_panic*) python3 "$ROOT/tools/usblog.py" "$ROOT/target/test-usbstick.img" | head -1 | grep -q panicked \
                           && grep -q 'deliberate panic for the log test' "$log" \
                           || { echo "runner: $name: the panic is not in the stick's log" >&2; exit 1; } ;;
      esac ;;
  esac
fi
case $rc in
  33) exit 0 ;;
  124) echo "runner: $name timed out after ${KELLOS_TEST_TIMEOUT:-300}s" >&2; exit 1 ;;
  *) echo "runner: $name failed (QEMU exit code $rc)" >&2; exit 1 ;;
esac
