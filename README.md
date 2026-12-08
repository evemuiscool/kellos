# rust-os

OS coded in Rust with Linux-compatible syscalls and userland.

Ordinary static x86_64 Linux programs (BusyBox, GNU bash, CPython) run unmodified. See
[SYSCALLS.md](SYSCALLS.md) for the system call list and details.

## Kernel

- x86_64 long mode boot (bootloader 0.9) ✅
- Paging and per-process address spaces ✅
- Buddy physical frame allocator (4 KiB..4 MiB blocks, DMA32 zone), memory reclaimed on exit/exec/munmap/COW ✅
- Kernel heap, grows on demand (own PML4 slot, up to 64 GiB) ✅
- vmalloc / ioremap with guard pages; PAT (WB/WC/UC/UC-/WT) ✅
- DMA API: coherent buffers, streaming maps, scatter-gather (no IOMMU yet) ✅
- Copy-on-write fork ✅
- Demand paging / swap ❌
- Preemptive multitasking (100 Hz) ✅
- Ring 3 user mode ✅
- Multi-core (SMP) ❌
- Local APIC (timer = 100 Hz tick) + I/O APIC routing with MADT overrides; 8259 masked ✅
- MSI / MSI-X with an IDT vector allocator ✅
- SMP (other CPUs not started yet) ❌
- Threads (`clone(CLONE_VM)`, futex) ❌
- ELF static executables ✅
- Dynamic linking / shared libraries ❌
- `#!` scripts ✅

## System calls and processes

- Linux x86_64 syscall ABI (~100 calls) ✅
- fork / execve / wait4 / exit ✅
- POSIX signals with handlers ✅
- Job control (Ctrl+Z, `fg`, `bg`, stop/continue) ✅
- Process groups and foreground terminal ✅
- Pipes ✅
- poll / select ✅
- epoll ❌
- Anonymous mmap ✅
- File-backed mmap ❌
- Enforced mprotect ❌
- Users and permissions (everyone is root) ❌

## Filesystems

- In-memory root filesystem (`/bin`, `/etc`, `/tmp`) ✅
- `/proc` (ps, meminfo, uptime, per-process info) ✅
- `/dev` (null, zero, random, tty, `/dev/fd/N`) ✅
- ext2 read/write on disk (`/disk`, persistent) ✅
- Symlinks ❌
- Hard links on ext2 ✅
- ext4 / FAT ❌

## Devices

- VGA text console with VT100/ANSI escape codes ✅
- PS/2 keyboard ✅
- PS/2 mouse ❌
- Serial port (COM1) ✅
- ATA/IDE disk (bus-master DMA via PIIX, PIO fallback) ✅
- AHCI / NVMe / virtio-blk ❌
- PCI bus scan ✅
- ACPI tables (RSDP/RSDT/XSDT, MADT, MCFG, HPET; no AML) ✅
- PCIe ECAM config access from MCFG, extended capabilities, 64-bit BARs + sizing ✅ (port I/O fallback on i440fx)
- e1000 network card ✅
- virtio-net ❌
- CMOS real-time clock ✅
- Framebuffer graphics ❌
- GPU acceleration ❌
- Sound ❌
- USB ❌

## Networking

- ARP / IPv4 / ICMP (ping) ✅
- UDP ✅
- TCP client ✅
- TCP server (`listen` / `accept`) ✅
- Loopback (127.0.0.1) ✅
- DNS (resolver in user space) ✅
- DHCP (static QEMU config) ❌
- IPv6 ❌
- TLS / HTTPS ❌
- Unix domain sockets ❌

## Userland

- GNU bash 5.3 (login shell) ✅
- BusyBox 1.37 (ash, coreutils, vi, less, top, wget, httpd, nc...) ✅
- CPython 3.13 ✅
- Python `sqlite3`, `curses`, `zlib` ✅
- Python `threading`, `ctypes`, `ssl` ❌
- pip ❌
- Terminal job control in the shell ✅
- Persistent bash history (`/disk/.bash_history`) ✅
- GUI / window system ❌

## Building and running

Needs a nightly Rust toolchain (pinned in `rust-toolchain.toml`), `bootimage`, QEMU and e2fsprogs.

```sh
tools/build-busybox.sh      # BusyBox (static musl), embedded in the kernel
tools/build-bash.sh         # GNU bash, embedded in the kernel
tools/build-python.sh       # CPython + zlib, ncurses, SQLite
tools/install-python.sh     # put Python on disk.img
cargo run                   # boot in QEMU
cargo test                  # run the test suite in QEMU
```

`cargo run` forwards host `localhost:8080` to guest port 80 and `localhost:2323` to guest port 23.
