# rust-os

OS coded in Rust with Linux-compatible syscalls and userland.

Ordinary static x86_64 Linux programs (BusyBox, GNU bash, CPython) run unmodified. See
[SYSCALLS.md](SYSCALLS.md) for the system call list and details.

## Kernel

- UEFI boot (bootloader 0.11, OVMF in QEMU); legacy BIOS boot as a fallback ✅
- Higher-half kernel (0xFFFF_FFFF_8000_0000), fixed PML4 slot map ✅
- Paging and per-process address spaces: VMAs (split/merge, gap finder), `/proc/<pid>/maps`, `smaps` ✅
- Buddy physical frame allocator (4 KiB..4 MiB blocks, DMA32 zone), memory reclaimed on exit/exec/munmap/COW ✅
- Kernel heap, grows on demand (own PML4 slot, up to 64 GiB) ✅
- vmalloc / ioremap with guard pages; PAT (WB/WC/UC/UC-/WT) ✅
- DMA API: coherent buffers, streaming maps, scatter-gather (no IOMMU yet) ✅
- Copy-on-write fork ✅
- Demand paging (zero-fill, file pages from the page cache with fault-around, stack growth) ✅
- Swap: partitions and swap files (`mkswap`/`swapon`/`swapoff`, priorities, `/proc/swaps`); page-table scanning with a second chance (no reverse map), clustered I/O and swap-in read-ahead; `mlock` keeps pages in ✅
- Preemptive multitasking (100 Hz) ✅
- Ring 3 user mode ✅
- Multi-core (SMP): every CPU in the MADT started (INIT-SIPI-SIPI, real-mode trampoline), one shared run queue, per-CPU idle tasks, ticks and clock events, reschedule/timer IPIs, synchronous TLB shootdowns, per-CPU ksoftirqd; `/proc/cpuinfo`, `nproc`, `getcpu` ✅
- Local APIC (timer = 100 Hz tick) + I/O APIC routing with MADT overrides; 8259 masked ✅
- MSI / MSI-X with an IDT vector allocator ✅
- Threads: `clone`/`clone3` with `CLONE_THREAD`, thread groups (getpid/gettid, exit vs exit_group, execve from a thread), per-thread signal masks with process-wide dispositions, tgkill, futex requeue/wake-op, robust futexes, `/proc/<pid>/task`; musl and glibc pthreads (tests/threads.rs) ✅
- ELF executables, mapped from the page cache (shared between processes): static, PIE, and dynamically linked through their `PT_INTERP` dynamic linker ✅
- Shared libraries: musl's `libc.so`/dynamic linker in `/lib`, `dlopen`; the host's glibc, libstdc++ and Debian binaries run too (`tools/install-glibc.sh`) ✅
- `#!` scripts ✅
- Drivers live in `src/drivers/<class>/` (Rust: `block`, `net`, `input`, `usb`) and `csrc/drivers/` (C); the subsystems they plug into (block layer, network stack, VFS) stay outside ✅
- Freestanding C in the kernel (`csrc/`): Linux-style C API (printk, kmalloc, spinlocks/mutexes/wait queues, timers, work, kthreads, PCI drivers, MSI/MSI-X, DMA, char devices with ioctl/mmap/poll), stack protector, ABI layout checked at boot, prebuilt objects via `RUSTOS_KC_OBJECTS`; reference C driver for QEMU's edu device. See [csrc/README.md](csrc/README.md) ✅

## System calls and processes

- Linux x86_64 syscall ABI (~100 calls) ✅
- fork / execve / wait4 / exit ✅
- POSIX signals with handlers ✅
- Job control (Ctrl+Z, `fg`, `bg`, stop/continue) ✅
- Process groups and foreground terminal ✅
- Pipes ✅
- poll / select ✅
- epoll ❌
- Anonymous mmap, private and shared ✅
- File-backed mmap: `MAP_PRIVATE` (copy-on-write) and `MAP_SHARED` (written back by msync/fsync/munmap/exit/flusher; `SIGBUS` past EOF) ✅
- Enforced mprotect, mremap, madvise, mincore, msync ✅
- Users and permissions (everyone is root) ❌

## Filesystems

- In-memory root filesystem (`/bin`, `/etc`, `/tmp`) ✅
- `/proc` (ps, meminfo, uptime, per-process info) ✅
- `/dev` (null, zero, random, tty, `/dev/fd/N`, `/dev/mem`, `/dev/fb0`, `/dev/input/*`) ✅
- ext2 read/write at `/disk`: from the bootloader ramdisk, a GPT partition named `RUSTOS`, or (only under a hypervisor) a whole emulated disk ✅
- GPT partition tables (CRC-checked, backup header), MBR fallback; `/proc/partitions` ✅
- Kernel log ring: `/proc/kmsg`, `/dev/kmsg`, `dmesg` (syslog(2)) ✅
- Symlinks ❌
- Hard links on ext2 ✅
- ext3 and ext4, read-only (`mount -t ext4`): extent trees, 64-bit block numbers, `flex_bg`, `meta_bg`, inline data, htree directories (read linearly), huge files, nanosecond timestamps, superblock checksum; a journal needing recovery is replayed into memory, never onto the disk ✅
- ext3/ext4 writing, encrypted files, external journals ❌
- FAT12/16/32 read/write (`mount -t vfat`, or `msdos` for 8.3 names only): long file names and their `NAME~1.EXT` aliases, case-insensitive lookup, `uid=`/`gid=`/`umask=`/`fmask=`/`dmask=`, the read-only attribute, FSInfo and the dirty bit; no hard links, symlinks or holes, as on Linux ✅
- FAT ❌

## Devices

- Framebuffer console (UEFI GOP / VESA, any pixel format, write-combining, Terminus font) with VT100/ANSI escape codes; VGA text mode fallback ✅
- PS/2 keyboard (probed: FADT 8042 flag, controller self-test; skipped cleanly if absent) ✅
- USB: xHCI (BIOS handoff, MSI-X/MSI/INTx), HID boot keyboards with key repeat, one level of USB 2 hubs; `/proc/usb` ✅
- USB mass storage (bulk-only transport, SCSI; sticks become `usb0`, `usb1`, ...) ✅
- Kernel log on the boot stick (`RUSTOS-LOG` partition, last 8 boots, panics included; `tools/usblog.py`) ✅
- Mice: PS/2 (8042 aux port, ImPS/2 wheel) and USB HID boot mice, hot-unplug and replug ✅
- Input layer the Linux way: `/dev/input/eventN` (evdev: `struct input_event`, EVIOCG* ioctls, EVIOCGRAB, EVIOCSCLOCKID, poll/select), `/dev/input/mice` (merged PS/2 packets, ImPS/2 knock), `/proc/input`; `mousetest` ✅
- Keyboards in the input layer too: PS/2 and USB keyboards are `/dev/input/eventN` (Linux key codes, autorepeat as value 2); EVIOCGRAB keeps their keys from the console ✅
- UAS, SuperSpeed hubs, hubs behind hubs ❌
- Serial port (COM1) ✅
- ATA/IDE disk (bus-master DMA via PIIX, PIO fallback) ✅
- AHCI SATA (BIOS handoff, DMA, MSI) ✅
- Block device layer: real disks (AHCI, ATA, NVMe) are read-only on bare metal unless built with `--features real-disk-writes`; RAM disk and QEMU disks writable; device files (`/dev/ahci0p2`) writable when the device is, nothing is mounted from it and it isn't swap ✅
- NVMe (admin + one I/O queue pair, MSI-X, PRP lists, 512 B and 4 KiB sectors) ✅
- Bootloader ramdisk as a block device (`ram0`) ✅
- virtio-blk ❌
- PCI bus scan ✅
- ACPI tables (RSDP/RSDT/XSDT, MADT, MCFG, HPET; no AML) ✅
- PCIe ECAM config access from MCFG, extended capabilities, 64-bit BARs + sizing ✅ (port I/O fallback on i440fx)
- e1000 network card ✅
- Intel igb family: 82576 (QEMU), I350, I210/I211 (MAC from RAL/RAH, NVM or iNVM; advanced descriptors; MSI-X; link handling) ✅
- Missing PS/2, PIT, HPET, CMOS, VGA, ATA or NIC: logged as skipped (`/proc/hardware`), boot continues ✅
- virtio-net ❌
- CMOS real-time clock ✅
- Framebuffer graphics: `/dev/fb0` (FBIOGET_*SCREENINFO, mmap write-combining), `KDSETMODE` hands the screen over ✅
- NVIDIA GPU driver (open-gpu-kernel-modules 610.43.02, target RTX 2080 Ti): NVIDIA's resource manager core (`nv-kernel.o`) links into the kernel with our own glue and initialises in QEMU; on the 2080 Ti on bare metal the GPU comes up (GSP firmware boots, `nvctl` gets the GPU's name and memory size through `/dev/nvidia0`). User mappings of video and system memory work on bare metal too. NVIDIA's display core (NVKMS, `nv-modeset-kernel.o`) is linked with its own glue and serves `/dev/nvidia-modeset`; `nvkms` lists the GPU's connectors, connected monitors (EDID) and their modes (works on bare metal). `nvscan` sets a mode and scans out our own surfaces from video memory (register surface, take ownership, set mode, flip); works on bare metal (3840x2160 on HDMI, page flips, console restored afterwards). Optional, built with `RUSTOS_NVIDIA`. See [csrc/nvidia/README.md](csrc/nvidia/README.md) 🚧
- GPU acceleration ❌
- Sound ❌

## Networking

- Interfaces: `lo` plus an `ethN` for every supported NIC found (e1000, igb family); interrupt-driven receive (NIC interrupt → `net-rx` tasklet) plus a background poll for timers; link up/down tracked, interfaces can be brought up and down, renamed and given another MTU ✅
- Ethernet, ARP and IPv6 neighbour discovery: one neighbour cache, requests on demand with retries, packets queued while an address resolves, unreachable-host errors, static entries (`arp -s`, `ip neigh`) ✅
- Routing table for both families: connected, default and static routes, longest prefix then metric, per-route source address, `SO_BINDTODEVICE`; one default route per interface (DHCP metric 100 + n). The machine does not forward packets between interfaces ✅
- IPv4: unicast, limited and subnet broadcast, multicast groups (`IP_ADD_MEMBERSHIP`); fragmentation on output (unless DF / `IP_MTU_DISCOVER`) and reassembly on input (overlaps dropped, 30 s timeout) ✅
- IPv6: link-local address, duplicate address detection, router solicitation, SLAAC addresses and default routes from router advertisements (prefixes, MTU, RDNSS DNS servers), MLDv2 reports, extension headers, fragmentation and reassembly, ICMPv6 errors and Packet Too Big; dual-stack sockets (IPv4 peers as `::ffff:a.b.c.d`, `IPV6_V6ONLY`) ✅
- ICMP and ICMPv6: echo answered, errors reported to the sockets that caused them; Linux "ping sockets" (`SOCK_DGRAM` + `IPPROTO_ICMP` / `IPPROTO_ICMPV6`), so `ping` and `ping6` work ✅
- UDP: broadcast, multicast, `SO_REUSEADDR`/`SO_REUSEPORT`, port unreachable ✅
- TCP: handshake both ways with MSS, window scaling and SACK-permitted options; out-of-order queueing with SACK blocks; NewReno congestion control (slow start, congestion avoidance, fast retransmit and recovery driven by duplicate ACKs or the SACK scoreboard); RFC 6298 retransmission timer with backoff; delayed ACKs; zero-window probes; keepalives (`SO_KEEPALIVE`, `TCP_KEEPIDLE`/`KEEPINTVL`/`KEEPCNT`); `TCP_NODELAY`, `TCP_MAXSEG`, `TCP_INFO`; both close directions, TIME_WAIT, RST for closed ports and for `close` with unread data or `SO_LINGER` 0; `listen` backlog (up to 4096) ✅
- `shutdown(SHUT_RD / SHUT_WR / SHUT_RDWR)`: half-close sends the FIN while reading carries on; UDP and raw sockets too ✅
- Socket API (`AF_INET`, `AF_INET6`, `AF_PACKET`, `AF_NETLINK`): `socket`/`bind`/`connect`/`listen`/`accept4`, `send*`/`recv*` including `sendmmsg`/`recvmmsg`, `read`/`write`, `getsockname`/`getpeername`, `poll`/`select`, non-blocking connect (`EINPROGRESS`), `MSG_PEEK`/`MSG_TRUNC`/`MSG_WAITALL`/`MSG_DONTWAIT`/`MSG_NOSIGNAL`, `SO_RCVTIMEO`/`SO_SNDTIMEO`, control messages (`IP_PKTINFO`, `IP_TTL`, `IPV6_PKTINFO`, `IPV6_HOPLIMIT`, `SO_TIMESTAMP`, `PACKET_AUXDATA`), `FIONREAD`/`SIOCOUTQ` ✅
- Raw sockets: `SOCK_RAW` for any IP protocol (`IP_HDRINCL`, `ICMP_FILTER`, `ICMP6_FILTER`, `IPV6_CHECKSUM`), and packet sockets (`AF_PACKET` `SOCK_RAW`/`SOCK_DGRAM`, `ETH_P_ALL` sees outgoing frames too, promiscuous mode); BusyBox `traceroute`, `traceroute6` and `arping` work ✅
- Configuration tools: the interface ioctls (`SIOCGIFCONF`, `SIOCGIF*`/`SIOCSIF*` for flags, addresses, netmask, broadcast, MTU, name; MAC address and index read-only), `SIOCADDRT`/`SIOCDELRT`, `SIOC[SGD]ARP`, and rtnetlink (links, addresses, routes, neighbours: dump, add, delete, `ip route get`), so BusyBox `ifconfig`, `route`, `arp`, `ip` (`addr`, `link`, `route`, `neigh`) and `udhcpc` work. Static addresses and routes set this way stop the kernel's DHCP client on that interface. (No change notifications to netlink groups, so `ip monitor` stays quiet.) ✅
- Linux-format `/proc/net`: `dev`, `route`, `ipv6_route`, `if_inet6`, `arp`, `tcp`, `tcp6`, `udp`, `udp6`, `raw`, `raw6`, `packet`, `unix`, `snmp`, `sockstat`, so `netstat` works (with `-p`: sockets show as `socket:[inode]` in `/proc/<pid>/fd`); `/proc/net/stack` has an overview (interfaces, leases, routes, neighbours, sockets) ✅
- Loopback: `127.0.0.0/8` and `::1` on `lo`, works before DHCP has an address ✅
- DHCP client in the kernel on every Ethernet interface (lease renewal/rebinding, up to three DNS servers from option 6); IPv4 and IPv6 DNS servers go into `/etc/resolv.conf` ✅
- DNS (resolver in user space) ✅
- TLS / HTTPS in user space: BusyBox `wget https://...` with its built-in TLS client (BusyBox does not check certificates) ✅
- Netconsole (kernel log as UDP: `RUSTOS_NETCONSOLE=ip:port` at build time, or `/disk/etc/netconsole.conf`) ✅
- Unix domain sockets (stream, seqpacket, datagram; paths + abstract names; SCM_RIGHTS, SCM_CREDENTIALS, SO_PEERCRED) ✅

## Userland

- GNU bash 5.3 (login shell) ✅
- BusyBox 1.37 (ash, coreutils, vi, less, top, wget, httpd, nc...) ✅
- CPython 3.13 ✅
- Python `sqlite3`, `curses`, `zlib` ✅
- Python `ctypes`, `ssl` ❌ (`threading` works)
- pip ❌
- Terminal job control in the shell ✅
- Persistent bash history (`/disk/.bash_history`) ✅
- GUI / window system ❌

## Building and running

Needs a nightly Rust toolchain (pinned in `rust-toolchain.toml`), QEMU, OVMF
(`/usr/share/OVMF/OVMF_CODE_4M.fd`, `OVMF_VARS_4M.fd`) and e2fsprogs. Boot images are made
by `tools/image-builder` (bootloader 0.11), which `tools/runner.sh` builds and runs
automatically; no `bootimage` needed.

```sh
tools/build-busybox.sh      # BusyBox (static musl), embedded in the kernel
tools/build-bash.sh         # GNU bash, embedded in the kernel
tools/build-python.sh       # CPython + zlib, ncurses, SQLite
tools/build-dynamic.sh      # musl libc.so (dynamic linker) + test libraries/programs, embedded
tools/install-glibc.sh [img] [/usr/bin/prog...]   # host glibc (+ those programs) on disk.img
tools/install-python.sh     # put Python on disk.img
tools/build-nvidia.sh       # optional: NVIDIA nv-kernel.o + GSP firmware into target/nvidia/
cargo run                   # boot in QEMU (UEFI, q35, AHCI disks)
cargo test                  # run the test suite, one QEMU per test binary
./run-headless.sh           # boot without a window, save screen.png + serial.log
tools/mkusb.sh [--netconsole IP:PORT]   # bootable USB image: target/usb/rust-os-usb.img
```

`tools/mkusb.sh` builds a GPT disk image with an EFI system partition holding the
bootloader, the kernel and a ramdisk (a copy of `disk.img`, 256 MiB) that becomes `/disk`
on the machine, and a 16 MiB `RUSTOS-LOG` partition for the kernel log. It only writes image files; copying it to a stick is up to you (this
erases the stick, check the device name with `lsblk` first):

```sh
sudo dd if=target/usb/rust-os-usb.img of=/dev/sdX bs=4M conv=fsync status=progress
```

The kernel writes its log to the stick's `RUSTOS-LOG` partition as it boots (every second,
and at a panic), one slot per boot, keeping the last 8. Plug the stick back into Linux and:

```sh
sudo tools/usblog.py              # newest boot (--list, --all, --boot N)
```

That partition is the only thing on the stick the kernel writes: on bare metal a USB disk
is read-only like the internal ones, except for a partition with that name *and* our
type GUID `20F8B975-F1C5-438A-8C6F-F1ED4FC691A0`.

On real hardware the machine's own disks are only ever read: writes to AHCI/ATA/NVMe
disks are refused in the block layer unless the kernel is built with
`cargo build --features real-disk-writes`, and `/disk` is only mounted from the ramdisk or
a GPT partition named exactly `RUSTOS` (read-only, like its disk). The machine's other
Linux partitions can be looked at by hand, read-only: `mount -t ext4 /dev/nvme0n1-part2 /mnt`
(an unclean journal is replayed in memory only), and FAT ones too: `mount -t vfat -o ro /dev/sdb1 /mnt`. Test-boot the image in
QEMU as a USB stick: `RUSTOS_DISK=none RUSTOS_USB=1 RUSTOS_QEMU_EXTRA="-drive if=none,id=stick,format=raw,snapshot=on,file=target/usb/rust-os-usb.img -device usb-storage,bus=xhci.0,drive=stick" cargo run`.

Environment switches for `cargo run` / `cargo test` / `run-headless.sh` (see `tools/runner.sh`):
`RUSTOS_BOOT=bios` (SeaBIOS instead of OVMF), `RUSTOS_MACHINE=pc` (i440fx with PIIX IDE
instead of q35), `RUSTOS_SMP=N` (CPUs, default 4; tests named `*_up` get 1), `RUSTOS_DISPLAY`, `RUSTOS_SERIAL`, `RUSTOS_QEMU_EXTRA`, `RUSTOS_TEST_TIMEOUT`,
`RUSTOS_RAMDISK=file` (bootloader ramdisk), `RUSTOS_DISK=file|none`, `RUSTOS_SNAPSHOT=1`,
`RUSTOS_NIC=e1000|igb|none`, `RUSTOS_USB=1` (xHCI + USB keyboard and mouse).
Build-time: `RUSTOS_NVIDIA=$PWD/target/nvidia/nv-kernel.o` links NVIDIA's resource manager
and the glue in `csrc/nvidia/` (`cargo test --test nvidia` checks it starts and answers `/dev/nvidiactl` ioctls).

Some test binaries get their own devices from `tools/runner.sh` (by name): `nvme` (NVMe
scratch disks from `tools/mktestdisks.sh`, a 4 KiB-sector namespace, a GPT disk),
`ramdisk`, `xhci` (two USB keyboards, one behind a hub, typed on by `tools/qmp-keys.py`; also read through evdev),
`mouse` (the PS/2 mouse and two USB mice, one behind a hub, moved by `tools/qmp-mouse.py`; `mousetest` reads them),
`igb`, `nohw_q35` (no 8042, PIT, HPET, VGA or NIC), `ext4_ro` (a GPT disk of ext3/ext4
filesystems from `tools/mkexttest.sh`, one with a journal to replay), `fat` (FAT12/16/32 partitions from
`tools/mkfattest.sh`, written to, then checked with `fsck.fat -n` and mtools by `tools/fatcheck.sh`;
mtools comes from `tools/get-mtools.sh` if it is not installed), `usbstick*` (a USB
stick with a log partition; the runner reads it back with `tools/usblog.py`).

`cargo run` forwards host `localhost:8080` to guest port 80 and `localhost:2323` to guest port 23.
