# Kellos

unix-like OS coded in Rust with Linux-compatibility layer.

**Website: [kellos.org](https://kellos.org)** · [Install](https://kellos.org/install.html) · [Open fuzzing bugs](https://kellos.org/fuzz/) · [Contributing](#contributing)

Native rust and GCC toolchain is used to build the kernel.

Ordinary static x86_64 Linux programs (BusyBox, GNU bash, CPython) run unmodified. See
[SYSCALLS.md](SYSCALLS.md) for the system call list and details.

## Kernel

- UEFI boot, legacy BIOS fallback ✅
- Boot splash (wordmark + progress bar; Esc shows the log) ✅
- Higher-half kernel ✅
- Paging, per-process address spaces ✅
- Buddy frame allocator ✅
- Growable kernel heap ✅
- vmalloc / ioremap, PAT ✅
- DMA API (coherent, streaming, scatter-gather) ✅
- IOMMU: AMD-Vi DMA remapping ✅
- IOMMU: Intel VT-d ❌
- IOMMU: interrupt remapping ❌
- Copy-on-write fork ✅
- Demand paging ✅
- Swap (partitions and files) ✅
- Preemptive multitasking ✅
- Ring 3 user mode ✅
- SMP (multi-core) ✅
- Local APIC + I/O APIC ✅
- MSI / MSI-X ✅
- Threads (musl and glibc pthreads) ✅
- ELF executables: static, PIE, dynamic ✅
- Shared libraries, `dlopen` ✅
- glibc programs from Debian ✅
- `#!` scripts ✅
- C drivers in the kernel (Linux-style API, see [csrc/README.md](csrc/README.md)) ✅
- Shutdown and restart (`poweroff`, `reboot`; ACPI S5, reset register) ✅
- Suspend (S3) ❌

## System calls and processes

- Linux x86_64 syscall ABI (see [SYSCALLS.md](SYSCALLS.md)) ✅
- Kellos native ABI personality (ELF-branded binaries, see [docs/abi.md](docs/abi.md)) ✅
- Kellos libc (musl-based, branded crt, /lib/ld-kellos-x86_64.so.1) ✅
- Kellos-only syscalls (kellos_abi_info; ENOSYS for Linux programs) ✅
- fork / vfork / execve / wait4 / exit ✅
- POSIX signals with handlers ✅
- Job control (Ctrl+Z, `fg`, `bg`) ✅
- Process groups and foreground terminal ✅
- Pseudo-terminals ✅
- Pipes ✅
- poll / select ✅
- epoll (level, edge, one-shot, nested) ✅
- eventfd, memfd (with seals) ✅
- timerfd, signalfd ✅
- inotify (accepted, never reports events) ✅
- futexes (PI and robust too) ✅
- Anonymous mmap, private and shared ✅
- File-backed mmap, private and shared ✅
- mprotect, mremap, madvise, mincore, msync, mlock ✅
- Users, groups, set*id credentials ✅
- Capabilities (capget/capset), personality ✅
- kill() permission checks ✅
- File permission checks (everyone may access everything) ❌

## Filesystems

- In-memory root filesystem (tmpfs) ✅
- `/proc` ✅
- `/proc/sys` (incl. `vm/drop_caches`) ✅
- `/dev` ✅
- ext2 read/write ✅
- ext3 read/write, journalled (ordered data, jbd2 format; survives power cuts) ✅
- ext3 / ext4 read-only (journal replayed in memory) ✅
- ext4 writing ❌
- FAT12 / FAT16 / FAT32 read/write (`vfat`, `msdos`) ✅
- Long file names on FAT ✅
- exFAT, NTFS ❌
- Symlinks ✅
- Hard links ✅
- Page cache with writeback ✅
- GPT and MBR partitions ✅
- Persistent `/root` on the boot stick ✅
- Data partition on an internal MBR or GPT disk, next to another OS ✅
- Installer for dual boot next to another OS (`tools/install-disk.sh`, docs/install.md) ✅
- Persistent `/home`, `/usr/local`, `/opt`, `/var`, `/etc` on the data partition (`/data`) ✅
- Edited `/etc` files survive updates (new defaults as `.kellos-new`) ✅
- Kernel log (`dmesg`, `/dev/kmsg`) ✅

## Devices

- Framebuffer console (VT100/ANSI) ✅
- Serial port (buffered, interrupt-driven) ✅
- PS/2 keyboard and mouse ✅
- USB: xHCI ✅
- USB keyboards and mice ✅
- USB hubs (one level, USB 2) ✅
- USB mass storage ✅
- UAS, SuperSpeed hubs, nested hubs ❌
- Input layer: `/dev/input/eventN` (evdev), `/dev/input/mice` ✅
- Kernel log on the boot stick ✅
- ATA/IDE disks ✅
- AHCI SATA ✅
- NVMe ✅
- Disk write cache flushed only on sync/fsync/unmount and journal commits ✅
- RAM disk ✅
- Real disks read-only except Kellos's own partitions ✅
- Logical (extended) MBR partitions ✅
- virtio-blk ❌
- PCI / PCIe ✅
- ACPI tables (no AML) ✅
- e1000 network card ✅
- Intel igb (82576, I350, I210/I211) ✅
- virtio-net ❌
- Wi-Fi ❌
- Real-time clock ✅
- `/dev/fb0` framebuffer ✅
- Missing hardware skipped cleanly ✅
- NVIDIA GPU (RTX 2080 Ti, driver 610.43.02, see [csrc/nvidia/README.md](csrc/nvidia/README.md)) ✅
- NVIDIA display: mode setting, page flips ✅
- DRM/KMS (`/dev/dri`, Linux's DRM core) ✅
- AMD GPU (Linux's amdgpu, see [csrc/amdgpu/README.md](csrc/amdgpu/README.md)), on a real card ❌
- `nvidia-smi` ✅
- CUDA ✅
- Vulkan ✅
- Intel GPUs ❌
- Sound: Intel HD Audio playback (analog outputs) ✅
- ALSA (`/dev/snd`, alsa-lib's `aplay`, `amixer`, `speaker-test`) ✅
- OSS (`/dev/dsp`, `/dev/mixer`) ✅
- Sound capture, HDMI/DisplayPort audio, mixing several streams (dmix) ❌

## Networking

- Loopback ✅
- Multiple interfaces ✅
- Ethernet, ARP ✅
- IPv4 ✅
- IPv6 (SLAAC, neighbour discovery) ✅
- Fragmentation and reassembly ✅
- Routing table ✅
- Forwarding between interfaces ❌
- ICMP, ping ✅
- UDP (broadcast, multicast) ✅
- TCP (SACK, window scaling, NewReno, keepalives) ✅
- Raw and packet sockets ✅
- Unix domain sockets ✅
- Netlink (`ip` works) ✅
- TAP devices (`/dev/net/tun`; IFF_TUN ❌) ✅
- `ifconfig`, `route`, `arp`, `netstat` ✅
- `/proc/net` ✅
- DHCP client ✅
- DNS ✅
- HTTPS (BusyBox `wget`) ✅
- Netconsole ✅
- Firewall ❌

## Userland

- GNU bash 5.3 ✅
- Claude Code (docs/claude-code.md) in QEMU ✅, logged in ❌ (untested), on bare metal ❌ (untested)
- git, incl. HTTPS clone (Debian's, docs/software.md) in QEMU ✅, on bare metal ❌ (untested)
- BusyBox 1.37 ✅
- SSH client and server, `scp` (Dropbear 2026.95, key login only, see [docs/ssh.md](docs/ssh.md)) ✅
- CPython 3.13 ✅
- Python `sqlite3`, `curses`, `zlib`, `threading` ✅
- Python `ctypes`, `ssl` ❌
- pip ❌
- Rust toolchain (host's rustc + cargo, proc macros, build scripts; gcc/ld) ✅
- Native Rust toolchain (`x86_64-unknown-kellos`: rustc, cargo, rustdoc, rustfmt, rust-lld built for Kellos) ✅
- Rust toolchain brands Kellos executables (ELF ABI note) ✅
- Native Rust toolchain on the Kellos libc (/lib/ld-kellos-x86_64.so.1) ✅
- std::os::kellos + Kellos-only syscalls (kellos_abi_info) ✅
- Rust std ported with explicit Kellos cfgs (no blanket Linux rewrite) ✅
- Rust toolchain makes no raw Linux syscalls (rustix via libc) ✅
- Native GCC 14.2 + binutils 2.44 (on the Kellos libc) ✅
- Self-hosting: Kellos builds its own kernel, which boots ✅
- Persistent bash history ✅
- Installed programs: `/usr/local/bin`, `/opt/*/bin` on PATH, `/etc/profile.d` ✅
- GUI: own compositor and toolkit ([kellos-gui](https://github.com/evemuiscool/kellos-gui)) ✅
- GUI apps: terminal, text editor, file manager, taskbar ✅
- Firefox (Debian's, via Wayland: kellos-gui's wlbridge) in QEMU ✅, on bare metal ✅
- Firefox sound (cubeb → ALSA) in QEMU ✅, on bare metal ❌
- Wayland / X11 ❌

## Installing

Kellos installs next to another OS (dual boot) from a USB stick with a graphical
installer. Download it from [kellos.org](https://kellos.org/install.html) or
[Releases](https://github.com/evemuiscool/kellos/releases) and follow the guide there, or build it yourself:

1. Build the installer stick image: `tools/build.sh` (first time), then `tools/mkinstaller.sh`
   (`target/installer/kellos-installer.img`).
2. Write it to a stick (this erases the stick; check the device with `lsblk`):
   `sudo dd if=target/installer/kellos-installer.img of=/dev/sdX bs=4M conv=fsync status=progress`
3. Back up the target disk, then boot the stick in UEFI mode. It opens the "Install Kellos"
   window: pick the disk and how much space to take. It can shrink an ext4 partition
   for room; it adds an EFI partition and a `KELLOS-DATA` partition and leaves the rest
   of the disk alone.
4. Reboot and choose Kellos's EFI entry in the firmware boot menu. The other OS keeps
   booting as before.

To update an installed system later (new kernel and ramdisk, data kept), from Linux:
`tools/build.sh --update-disk /dev/nvme0n1` (a kernel built on Kellos itself: `kellos-install-kernel`).
Installing from Linux without the stick, recovery and uninstalling: [docs/install.md](docs/install.md).

## Building and running

Needs a nightly Rust toolchain (pinned in `rust-toolchain.toml`), QEMU, OVMF
(`/usr/share/OVMF/OVMF_CODE_4M.fd`, `OVMF_VARS_4M.fd`) and e2fsprogs. Boot images are made
by `tools/image-builder` (bootloader 0.11), which `tools/runner.sh` builds and runs
automatically; no `bootimage` needed.

From a fresh clone, `tools/build.sh` builds everything in order (it downloads BusyBox,
bash and musl, clones [kellos-gui](https://github.com/evemuiscool/kellos-gui) beside the
tree, and makes `target/usb/kellos-usb.img`); `tools/build.sh --check` lists what the host
is missing. Paths that differ per machine go in `kellos.env` (`kellos.env.example`).
The steps one by one:

```sh
tools/build-busybox.sh      # BusyBox (static musl), embedded in the kernel
tools/build-bash.sh         # GNU bash, embedded in the kernel
tools/build-python.sh       # CPython + zlib, ncurses, SQLite
tools/build-dropbear.sh     # Dropbear (SSH), embedded in the kernel; also builds on Kellos
tools/build-dynamic.sh      # musl + Kellos libc.so (dynamic linkers) + test libraries/programs, embedded
tools/install-glibc.sh [img] [/usr/bin/prog...]   # host glibc (+ those programs) on disk.img
tools/install-python.sh     # put Python on disk.img
tools/build-kellos-toolchain.sh DIR   # native rustc/cargo for x86_64-unknown-kellos (~60 GB, hours)
tools/install-kellos-toolchain.sh [img]   # put it on disk.img (/disk/rust)
tools/build-kellos-gcc.sh DIR   # native GCC + binutils for Kellos (in the toolchain's DIR)
tools/install-selfhost.sh img   # disk for building Kellos on Kellos (cargo test --test selfhost)
tools/install-rust.sh [img] # host's rustup toolchain + gcc/ld on disk.img instead (~650 MB)
tools/install-firefox.sh [img]   # host Firefox ESR + GTK files on disk.img (rebuilds it, ~1.1 GB)
tools/build-nvidia.sh       # optional: NVIDIA nv-kernel.o + GSP firmware (prebuilt, in third_party/nvidia) into target/nvidia/
tools/build-amdgpu.sh       # optional: Linux's amdgpu into target/amdgpu/ (fetches the Linux source)
tools/build.sh              # all of the above that the boot image needs, then the image (--help)
cargo run                   # boot in QEMU (UEFI, q35, AHCI disks)
cargo test                  # run the test suite, one QEMU per test binary
./run-headless.sh           # boot without a window, save screen.png + serial.log
tools/mkusb.sh [--netconsole IP:PORT]   # bootable USB image: target/usb/kellos-usb.img
tools/mkinstaller.sh        # installer stick: boots into the "Install Kellos" window (target/installer/kellos-installer.img)
sudo tools/install-disk.sh /dev/nvme0n1 --dry-run   # dual boot from Linux instead: see docs/install.md
tools/build.sh --update-disk /dev/nvme0n1   # rebuild, then put the new kernel + ramdisk on an installed system
tools/test-desktop.sh       # QEMU check of an installed desktop (GUI, /opt/rust, Firefox)
tools/install-claude.sh; sudo tools/install-claude.sh --to /dev/sdXN   # Claude Code: docs/claude-code.md
tools/install-git.sh; sudo tools/install-git.sh --to /dev/sdXN         # git: docs/software.md
```

`tools/mkusb.sh` builds a GPT disk image with an EFI system partition holding the
bootloader, the kernel and a ramdisk (a copy of `disk.img`, plus the GUI from
[kellos-gui](https://github.com/evemuiscool/kellos-gui) unless `--no-gui`) that becomes `/disk`
on the machine, and a 16 MiB `KELLOS-LOG` partition for the kernel log. It only writes image files; copying it to a stick is up to you (this
erases the stick, check the device name with `lsblk` first):

```sh
sudo dd if=target/usb/kellos-usb.img of=/dev/sdX bs=4M conv=fsync status=progress
```

The kernel writes its log to the stick's `KELLOS-LOG` partition as it boots (every second,
and at a panic), one slot per boot, keeping the last 8. Plug the stick back into Linux and:

```sh
sudo tools/usblog.py              # newest boot (--list, --all, --boot N)
```

That partition is the only thing on the stick the kernel writes: on bare metal a USB disk
is read-only like the internal ones, except for a partition with that name *and* our
type GUID `20F8B975-F1C5-438A-8C6F-F1ED4FC691A0`.

On real hardware the machine's own disks are only ever read: writes to AHCI/ATA/NVMe
disks are refused in the block layer unless the kernel is built with
`cargo build --features real-disk-writes`, except inside Kellos's own data and log
partitions (GPT name and type, or MBR type 0x7F and label: see docs/persistence.md), and `/disk` is only mounted from the ramdisk or
a GPT partition named exactly `KELLOS` (read-only, like its disk). The machine's other
Linux partitions can be looked at by hand, read-only: `mount -t ext4 /dev/nvme0n1-part2 /mnt`
(an unclean journal is replayed in memory only), and FAT ones too: `mount -t vfat -o ro /dev/sdb1 /mnt`. Test-boot the image in
QEMU as a USB stick: `KELLOS_DISK=none KELLOS_USB=1 KELLOS_QEMU_EXTRA="-drive if=none,id=stick,format=raw,snapshot=on,file=target/usb/kellos-usb.img -device usb-storage,bus=xhci.0,drive=stick" cargo run`.

Environment switches for `cargo run` / `cargo test` / `run-headless.sh` (see `tools/runner.sh`):
`KELLOS_BOOT=bios` (SeaBIOS instead of OVMF), `KELLOS_MACHINE=pc` (i440fx with PIIX IDE
instead of q35), `KELLOS_SMP=N` (CPUs, default 4; tests named `*_up` get 1), `KELLOS_MEM` (RAM, default 1G), `KELLOS_DISPLAY`, `KELLOS_SERIAL`, `KELLOS_QEMU_EXTRA`, `KELLOS_TEST_TIMEOUT`,
`KELLOS_RAMDISK=file` (bootloader ramdisk), `KELLOS_DISK=file|none`, `KELLOS_SNAPSHOT=1`,
`KELLOS_NIC=e1000|igb|none`, `KELLOS_USB=1` (xHCI + USB keyboard and mouse).
Build-time: `KELLOS_NVIDIA=$PWD/target/nvidia/nv-kernel.o` links NVIDIA's resource manager
and the glue in `csrc/nvidia/` (`cargo test --test nvidia` checks it starts and answers `/dev/nvidiactl` ioctls).
`KELLOS_AMDGPU=$PWD/target/amdgpu/linux.o` links Linux's amdgpu (`tools/build-amdgpu.sh`; `cargo test --test amdgpu`).
`KELLOS_IOMMU=on|pt|off`: AMD IOMMU translating (default), passing every device through, or left off.

Some test binaries get their own devices from `tools/runner.sh` (by name): `nvme` (NVMe
scratch disks from `tools/mktestdisks.sh`, a 4 KiB-sector namespace, a GPT disk),
`ramdisk`, `xhci` (two USB keyboards, one behind a hub, typed on by `tools/qmp-keys.py`; also read through evdev),
`mouse` (the PS/2 mouse and two USB mice, one behind a hub, moved by `tools/qmp-mouse.py`; `mousetest` reads them),
`igb`, `iommu` (QEMU's AMD IOMMU, with NVMe, xHCI and HD Audio behind it), `nohw_q35` (no 8042, PIT, HPET, VGA or NIC), `ext4_ro` (a GPT disk of ext3/ext4
filesystems from `tools/mkexttest.sh`, one with a journal to replay), `fsck*` (a fresh
ext2 scratch disk, checked with `e2fsck -fn` afterwards; `fsck3*` the same on ext3: `fsck3_crash`
pulls the plug mid-stress and must be clean once e2fsck replays the journal, `fsck3_replay` has
Kellos replay it instead), `fat` (FAT12/16/32 partitions from
`tools/mkfattest.sh`, written to, then checked with `fsck.fat -n` and mtools by `tools/fatcheck.sh`;
mtools comes from `tools/get-mtools.sh` if it is not installed), `usbstick*` (a USB
stick with a log partition; the runner reads it back with `tools/usblog.py`).

`cargo run` forwards host `localhost:8080` to guest port 80, `localhost:2323` to guest port 23 and `localhost:2222` to guest port 22.

## Contributing

Bug reports, hardware reports and pull requests are welcome.

**Good places to start**

- Any ❌ in the lists above. For something large, open an issue first so work isn't done twice.
- A crash from [kellos.org/fuzz](https://kellos.org/fuzz/): each one comes with its report and, usually, a C reproducer.
- Trying Kellos on real hardware. AMD graphics above all: the driver has never run on a card.

**Reporting a bug**

[Open an issue](https://github.com/evemuiscool/kellos/issues) with what you did, what
happened, the commit or release, and your hardware (or the QEMU command). For a crash, add
the kernel log: from a boot stick, `sudo tools/usblog.py`; in QEMU, `serial.log` from
`./run-headless.sh`. Read a log before you post it: it can name your disks and network.

**Sending a change**

1. Fork the repository and make a branch from `master`.
2. Set up the tree with `tools/build.sh --check`, then `tools/build.sh` ([Building and running](#building-and-running)).
3. Make the change. Where Linux has the same feature, behave as Linux does, errno values included.
4. Add a test: one file per area in `tests/`. A kernel crash gets a small C reproducer,
   `user/c/repro_*.c`, run by `tests/trinity.rs`.
5. Run the tests for what you touched, such as `cargo test --test disk`, then `cargo test`.
   Some tests need optional parts, such as the Rust toolchain or NVIDIA's driver: say in the
   pull request which ones you couldn't run.
6. If a feature landed, update its line in this file, and `SYSCALLS.md` for system calls.
7. Open a pull request that says what changed, why, and what you tested it on.

Keep each pull request to one subject. Contributions are licensed GPL-2.0-only, like the
rest of the kernel; don't paste code whose license doesn't allow that.

The desktop is in [kellos-gui](https://github.com/evemuiscool/kellos-gui) and the fuzzing
harness in [kellos-fuzz](https://github.com/evemuiscool/kellos-fuzz).

## License

GPL-2.0-only (`LICENSE`). Third-party code keeps its own license: `third_party/bootloader`
(MIT or Apache-2.0), the musl patch in `tools/kellos-libc` (MIT), the Rust patch in
`tools/kellos-toolchain` (MIT or Apache-2.0).
