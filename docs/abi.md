# Kellos ABI personalities

Every Kellos process has a system call personality, its ABI:

- **linux**: the Linux x86_64 syscall ABI. Every binary without a Kellos ABI note
  gets it, so ordinary Linux programs (static or dynamic, musl or glibc) run
  unmodified, exactly as before personalities existed.
- **kellos**: the native Kellos ABI, for binaries branded with the note below.

32-bit programs have the same two: see [abi32.md](abi32.md).

The kernel picks the personality at `execve` from the main executable (the file
given to `execve`, never its `PT_INTERP` dynamic linker or the libraries it loads),
and `fork`/`vfork`/`clone` children inherit their parent's. A process's personality
is shown in `/proc/<pid>/status`:

```
Abi:	kellos
```

## The Kellos ABI note

A binary is Kellos-native if one of its `PT_NOTE` segments holds this note, in the
standard ELF note layout (the same as FreeBSD's `.note.tag` and NetBSD's
`.note.netbsd.ident`; all fields little-endian):

| Field      | Size    | Value                                     |
|------------|---------|-------------------------------------------|
| `n_namesz` | 4       | `7`                                       |
| `n_descsz` | 4       | `4`                                       |
| `n_type`   | 4       | `1` (`NT_KELLOS_ABI`)                     |
| name       | 7 (+1)  | `"Kellos\0"`, padded to a 4-byte boundary |
| desc       | 4       | ABI version, a `u32`: `1`                 |

The section holding it should be `SHT_NOTE` and allocated (`SHF_ALLOC`), 4-byte
aligned, e.g. named `.note.kellos.abi`, so the linker puts it in a `PT_NOTE`
segment. In assembly ([user/kellos/note.S](../user/kellos/note.S)):

```asm
    .section .note.kellos.abi, "a", @note
    .balign 4
    .long 7, 4, 1           /* namesz, descsz, NT_KELLOS_ABI */
    .asciz "Kellos"
    .balign 4
    .long 1                 /* ABI version */
```

Rules:

- Notes in a `PT_NOTE` segment with `p_align` 8 are padded to 8 bytes; others to 4.
- Other notes (GNU build ID, ABI tag, properties) may share the segment and are ignored.
- A Kellos note with an ABI version the kernel does not support makes `execve`
  fail with `ENOEXEC`: such a program is never run with the wrong system calls.
- `readelf -n` shows the note (as owner `Kellos`).

## Rust: the `x86_64-unknown-kellos` toolchain brands automatically

Every executable linked for the `x86_64-unknown-kellos` Rust target carries the note,
with nothing to add to the program or its build. The target's self-contained C runtime
(`lib/rustlib/x86_64-unknown-kellos/lib/self-contained/`: `crt1.o`, `Scrt1.o`, `rcrt1.o`,
`libc.a`, `libc.so`) is the Kellos C library's (below), whose start files carry it; links
through a C compiler driver instead also get `kellos-abi-note.o` (assembled by Rust's
bootstrap from `library/rtstartup/kellos-abi-note.S`), in the same COMDAT group, so a
program ends up with one note either way. Dynamically linked programs
(`-C target-feature=-crt-static`) get the interpreter `/lib/ld-kellos-x86_64.so.1`;
static ones (static PIE by default, or `-C relocation-model=static`) get none. Shared
libraries, `cdylib`s and proc macros are not branded: only the main executable decides
a process's ABI.

The toolchain itself is built with a copy of the musl-cross-make GCC whose sysroot holds
the Kellos libc instead of musl (`cross-kellos`, see tools/build-kellos-toolchain.sh), so
`rustc`, `cargo`, `rustdoc`, `rustfmt` and `rust-lld` are Kellos programs using
`/lib/ld-kellos-x86_64.so.1`.

So Rust programs built with the native toolchain (on Kellos, or with it as a cross
compiler on Linux) run as Kellos programs, and so do the toolchain's own `rustc`,
`cargo`, `rustdoc`, `rustfmt` and `rust-lld`. Programs built for `x86_64-unknown-linux-musl` or
`-gnu` stay Linux binaries. The change lives in
[tools/kellos-toolchain/rust-1.95.0-kellos.patch](../tools/kellos-toolchain/rust-1.95.0-kellos.patch)
(`compiler/rustc_target/src/spec/base/kellos.rs`, `src/bootstrap/.../compile.rs`).

```
$ readelf -n hello
Displaying notes found in: .note.kellos.abi
  Owner                Data size        Description
  Kellos               0x00000004       NT_VERSION (version)
   description data: 01 00 00 00
```

### The `libc` crate

The vendored `libc` crates the toolchain builds for Kellos (0.2.177 for the compiler,
0.2.178 for std, 0.2.180 for cargo) have their own `src/unix/kellos/` module, which
`target_os = "kellos"` dispatches to. It compiles `linux_like` (Linux's definitions,
musl's userland ABI) inside itself and re-exports it, and defines what is Kellos's own,
which takes precedence over that re-export: every `SYS_*` number, generated from
`src/abi/kellos.tbl` (so they follow the Kellos table, not Linux's), and the Kellos-only
`kellos_abi_info` (structure, `KELLOS_FEATURE_*`, `KELLOS_PERSONALITY_*`, the function).
Elsewhere in the crate `target_os = "kellos"` is listed explicitly where Kellos shares
Linux's definitions (not glibc/uClibc-only ones). The port is in rust-1.95.0-kellos.patch,
made by tools/kellos-toolchain/port-libc.py.

### The standard library

`library/` (std, core, alloc, unwind, backtrace, std_detect, stdarch, compiler-builtins)
is ported with explicit cfgs by tools/kellos-toolchain/port-std.py: each
`target_os = "linux"` gets `target_os = "kellos"` beside it only where the Linux code
depends on what Kellos shares (the Linux syscall ABI, musl, ELF), and the script refuses
to run on a file it has no written reason for. glibc-only code, other architectures,
documentation examples, `std::os::linux` and `std::env::consts::OS` stay Linux's.
[tools/kellos-toolchain/std-kellos-cfgs.md](../tools/kellos-toolchain/std-kellos-cfgs.md),
generated with it, lists every site, shared or not, with the reason.

`std::os::kellos` (`#[cfg(target_os = "kellos")]`):

| Module | What | Stability |
|--------|------|-----------|
| `fs` | `MetadataExt`, Linux's (Kellos has the Linux `stat`) | stable (`metadata_ext`) |
| `raw` | Linux's x86_64 raw types | stable, deprecated like Linux's |
| `net` | `SocketAddrExt`, `UnixSocketExt`, `TcpStreamExt`, Linux's | as Linux's |
| `process` | `PidFd`, `ChildExt`, `CommandExt`, Linux's | unstable (`linux_pidfd`) |
| `abi` | `abi_info()`: `kellos_abi_info` (Kellos-only) | unstable (`kellos_abi`) |

The shared modules re-export Linux's items rather than copying them. On Kellos,
`std::os::linux` is compiled but private (std's own code uses it), and `std::os::unix`
takes its platform types from `std::os::kellos`.

### Raw system calls

Kellos programs make system calls through the Kellos libc only, so they get Kellos
numbers. Crates that issue `syscall` themselves for `target_os = "linux"` are kept off
that path for Kellos: rustix uses its libc backend (not `linux_raw`, which inlines
`syscall` with linux-raw-sys's `__NR_*`); linux-raw-sys stays only as the source of the
Linux kernel's structure layouts and constants that rustix's libc backend uses on
Linux-kernel targets. tools/kellos-toolchain/audit-syscalls.sh lists any `syscall`
instruction left in the dist binaries outside libc.

### What still gets the blanket rewrite

The compiler (`compiler/`), the tools (cargo, rustdoc, rustfmt, bootstrap, ...) and the
other vendored crates still get `target_os = "kellos"` wherever they have
`target_os = "linux"`, from tools/kellos-toolchain/rewrite-cfgs.py, with explicit
per-crate exceptions there (rustix's backend choice, gix-discover's use of
`std::os::linux`, OpenSSL's target name).

## The syscall table: `src/abi/kellos.tbl`

Kellos system call numbers are defined in one place, [src/abi/kellos.tbl](../src/abi/kellos.tbl),
one line per call: `<kellos number> <name> <handler>`, where `<handler>` is the number
of the kernel handler that implements it (for calls shared with Linux, the Linux
number). Every side is generated from it:

- the kernel's Kellos dispatch table (`abi::kellos::TABLE`, by `build.rs`); numbers not
  in the file are `ENOSYS` for Kellos processes;
- the Kellos C library's `<bits/syscall.h>` (`__NR_*`, `SYS_*`), by
  [tools/kellos-libc/gen-syscalls.py](../tools/kellos-libc/gen-syscalls.py), which also
  checks that every call musl knows is in the table;
- the Rust `libc` crate's `SYS_*` constants for `target_os = "kellos"`
  (`src/unix/kellos/mod.rs`, by tools/kellos-toolchain/port-libc.py).

### Numbers

| Range | What | Handler |
|-------|------|---------|
| 0 – 1023 | Calls Kellos shares with Linux, at their Linux x86_64 numbers. Kellos never gives a number in this range to a different call, so a Linux number Kellos lacks is plain `ENOSYS`, never something else. | the Linux handler of that number |
| 1024 – 2047 | Kellos-only calls. They exist only in the Kellos table: a Linux-personality process calling one gets `ENOSYS` (the Linux table has no entry, and the kernel's Linux dispatch has no path to these handlers). | its own number |

`build.rs` enforces the handler rule. Linux's own numbers stop below 512 (x32's
compatibility numbers are 512–547 with bit 30 set), so 1024 leaves room for Linux to
grow without ever meeting a Kellos call.

### Kellos-only calls

| # | Name | Since ABI | |
|---|------|-----------|-|
| 1024 | `kellos_abi_info` | 1 | the ABI and kernel a program runs on |

#### `kellos_abi_info(struct kellos_abi_info *buf, size_t len)` (1024)

Tells a program it runs on Kellos with the Kellos personality, and what the kernel
offers, without parsing `/proc`. The kernel copies `min(len, sizeof)` bytes of this
structure to `buf` and returns how many it copied:

```c
struct kellos_abi_info {        /* <kellos/abi.h>; 128 bytes, no padding */
    uint32_t size;              /* the kernel's sizeof(struct kellos_abi_info) */
    uint32_t abi_version;       /* Kellos ABI version of this process (its ELF note's) */
    uint32_t abi_min, abi_max;  /* Kellos ABI versions the kernel runs */
    uint32_t personality;       /* KELLOS_PERSONALITY_KELLOS (1) */
    uint32_t cpus;              /* CPUs online */
    uint64_t features;          /* KELLOS_FEATURE_* */
    char release[32];           /* kernel release, as uname tells Kellos programs ("0.2.0") */
    char build_id[64];          /* "<git commit>[-dirty] <profile>" */
};
```

| Feature bit | Meaning |
|-------------|---------|
| `KELLOS_FEATURE_LINUX_ABI` (1 << 0) | the kernel runs unmodified Linux x86_64 programs |
| `KELLOS_FEATURE_FRAMEBUFFER` (1 << 1) | a framebuffer console |
| `KELLOS_FEATURE_NVIDIA_GPU` (1 << 2) | the NVIDIA driver is built in and bound to a GPU |
| `KELLOS_FEATURE_IOMMU` (1 << 3) | DMA goes through an IOMMU (AMD-Vi) |
| `KELLOS_FEATURE_SOUND` (1 << 4) | a sound card (HDA) |
| `KELLOS_FEATURE_SWAP` (1 << 5) | swap space is active |
| `KELLOS_FEATURE_COMPAT32` (1 << 6) | the kernel runs 32-bit programs, Kellos and Linux ones ([abi32.md](abi32.md)) |

Errors: `EINVAL` if `len` < 8 (not even `size` and `abi_version` fit), `EFAULT` for a
bad `buf`, `ENOSYS` for Linux-personality processes. The structure only ever grows at
its end: a program asking for fewer bytes gets the fields it knows, and one built for a
newer kernel sees from `size` (and the return value) what this kernel filled. Whether
a compositor runs is a user-space fact (its socket), not a kernel feature, so it is not
a bit here.

Where to call it from:

- C, with the Kellos libc: `#include <kellos/abi.h>`, `kellos_abi_info(&info, sizeof info)`
  (returns -1 and sets `errno` on errors).
- Rust, target `x86_64-unknown-kellos`: `std::os::kellos::abi::abi_info()` (unstable,
  `#![feature(kellos_abi)]`), or `libc::kellos_abi_info` / `libc::SYS_kellos_abi_info`.

## The Kellos C library

Kellos-native C programs use the Kellos libc: musl 1.2.5 plus
[tools/kellos-libc/musl-1.2.5-kellos.patch](../tools/kellos-libc/musl-1.2.5-kellos.patch),
built by [tools/build-kellos-libc.sh](../tools/build-kellos-libc.sh) (into
`third_party/kellos-libc`; `tools/build-dynamic.sh` runs it and puts its `libc.so` in the
kernel image as `/lib/ld-kellos-x86_64.so.1`). Its differences from musl:

| What | Kellos libc | musl |
|------|-------------|------|
| Start files `crt1.o`, `Scrt1.o`, `rcrt1.o` | carry the Kellos ABI note | no note |
| `libc.so` (the dynamic linker) | carries the note too (it is a program when run as a command) | no note |
| System call numbers | from `src/abi/kellos.tbl`, in C and in the assembly that had literal numbers (`clone`, `vfork`, `__restore_rt`, `__unmapself`, `__set_thread_area`) | Linux's |
| Dynamic linker | `/lib/ld-kellos-x86_64.so.1` | `/lib/ld-musl-x86_64.so.1` |
| Library path file | `/etc/ld-kellos-x86_64.path`, then every `/etc/ld-kellos-x86_64.path.d/*.path` in name order (packages add their library directories there: [packages.md](packages.md)) | `/etc/ld-musl-x86_64.path` |
| gcc wrapper | `kellos-gcc` | `musl-gcc` |

So a program linked against it is a Kellos program with nothing added to it:

```
$ third_party/kellos-libc/bin/kellos-gcc -o hello hello.c
$ readelf -n hello | grep -A1 Kellos
  Kellos               0x00000004	NT_VERSION (version)	   description data: 01 00 00 00
$ readelf -l hello | grep interpreter
      [Requesting program interpreter: /lib/ld-kellos-x86_64.so.1]
```

The library makes Kellos system calls, so it is meant to run only in Kellos processes;
the note in its start files and in `libc.so` sees to that. musl's own dynamic linker
stays, and the programs that use it (BusyBox, bash, any Linux musl program) and glibc
programs are Linux programs as before.

The note in the start files is in a COMDAT group (`kellos.abi.note`) and has
`SHF_GNU_RETAIN`: `--gc-sections` keeps it, and other objects carrying the same group
(the Rust toolchain's `kellos-abi-note.o`) do not add a second copy. A duplicate note
would be harmless anyway: the kernel uses the first Kellos note it finds.

## ABI versions

The ABI version is the `u32` in a program's Kellos note: the contract the program was
built for. The kernel lists the versions it runs (`abi_min..=abi_max` in
`kellos_abi_info`) and refuses others at `execve` with `ENOEXEC`.

- **1**: the calls shared with Linux have Linux x86_64's numbers, arguments and
  semantics; Kellos-only calls are numbered from 1024 (`kellos_abi_info`). Kellos
  processes are dispatched through their own syscall table.

Policy:

- **Additive changes keep the version**: a new Kellos-only call, a new feature bit, a
  field appended to a structure whose size is passed in (like `kellos_abi_info`), a
  Linux call Kellos gains at its Linux number. Programs check for these at run time
  (`ENOSYS`, `size`, feature bits), as on any kernel.
- **Anything that changes what an existing program sees bumps the version**:
  renumbering a call, changing a call's arguments, structure layout or meaning,
  removing a call. The kernel then runs both: it keeps a syscall table (and, where
  semantics differ, handlers) per supported version and picks it from the process's
  note at `execve`, so programs built for an older version keep working unchanged,
  as Linux programs do through the Linux personality. A version is dropped only
  deliberately, with `abi_min` raised.
- The toolchain (Kellos libc start files, the Rust target's `kellos-abi-note.o`)
  stamps the version it was built for; `src/abi/kellos.tbl` is the table of the
  current version.
