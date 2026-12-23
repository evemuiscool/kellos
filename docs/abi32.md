# 32-bit programs

Kellos runs 32-bit x86 programs with two ABIs, side by side, as it does 64-bit ones
([abi.md](abi.md)):

- **linux**: Linux's i386 ABI. Any ELF32 `EM_386` executable without a Kellos note gets
  it: static, or dynamic with its own linker (`/lib/ld-linux.so.2`). Unmodified programs
  run, both those with 32-bit `off_t` and `time_t` and those with 64-bit ones.
- **kellos**: the native Kellos 32-bit ABI, for an ELF32 executable with the same
  [Kellos ABI note](abi.md#the-kellos-abi-note) as 64-bit Kellos programs, and the same
  ABI versions.

The kernel stays 64-bit: this is a layer (`src/compat/`) that turns a 32-bit call into
the 64-bit one. A 32-bit program can `execve` a 64-bit one and the other way round. A
Kellos program can ask for `KELLOS_FEATURE_COMPAT32` in `kellos_abi_info`.

## What both share

| | |
|--|--|
| System call | `int 0x80`: number in `eax`, arguments in `ebx ecx edx esi edi ebp`, result in `eax` (negative: `-errno`). All other registers are kept. `sysenter` is not supported, and `syscall` from 32-bit code is `ENOSYS`; there is no vDSO, so libraries use `int 0x80` |
| Segments | Linux's: `cs` 0x23, `ds es ss` 0x2b, TLS descriptors 0x63, 0x6b, 0x73; 64-bit code 0x33 |
| Address space | all of the low 4 GiB but the last page or so |
| Start | the i386 process stack: `argc`, `argv`, `envp`, then 32-bit auxiliary vector pairs; `AT_PLATFORM` is `i686` |

## The native Kellos 32-bit ABI

It has no older programs to stay compatible with, so it is the 64-bit Kellos ABI with
32-bit pointers:

- Calls have the **same numbers** as in 64-bit Kellos, Kellos-only ones (from 1024) included
  ([src/abi/kellos32.tbl](../src/abi/kellos32.tbl)).
- Structures without pointers or `size_t` in them are the **64-bit ones**: `stat`,
  `timespec`, `timeval`, `rusage`, `statfs`, `kellos_abi_info`. Times are 64-bit (no 2038
  problem), and so are file offsets and sizes.
- Structures with pointers (`iovec`, `msghdr`, `sigaction`, `stack_t`, the robust list,
  `sock_fprog`) have 32-bit pointers and sizes in their place.
- A **64-bit argument** takes two registers, low half first. `mmap`'s offset is in
  4096-byte pages instead.
- `lseek` returns its 64-bit result in **`edx:eax`**, errors included.
- **Thread pointers** are plain addresses: `arch_prctl` (`ARCH_SET_GS`, `ARCH_SET_FS`) and
  `clone`'s `tls`, which sets `gs`. Programs never handle descriptors; `set_thread_area`
  does not exist here.
- `clone`'s arguments are in the order of 64-bit Kellos: flags, stack, parent_tid,
  child_tid, tls.

There is no 32-bit Kellos libc yet. [user/c32/kel32test.c](../user/c32/kel32test.c) shows
how to make the calls.

## Linux's i386 ABI

The table is [src/abi/linux32.tbl](../src/abi/linux32.tbl), with Linux's i386 numbers.
Most calls differ from the 64-bit ones only in the width of their registers, and the table
says how each argument is widened; `src/compat/linux32.rs` does the rest: the three
generations of `stat`, 16- and 32-bit ids, 32- and 64-bit times, `socketcall`, and signal
frames of both kinds. ioctls whose structures hold longs, pointers or times (ALSA, frame
buffers, block devices, network interfaces) are converted in `src/compat/ioctl.rs`, and
`/dev/input/event*` uses 16-byte events.

Known differences from Linux:

- `lseek` past 2 GiB fails with `EOVERFLOW`, as on an i386 kernel; a 64-bit Linux kernel
  returns the low half.
- `modify_ldt` is missing, and so are message queues (`ipc` has the semaphore and shared
  memory calls).
- `semctl` and `shmctl` through `ipc` know only the `IPC_64` structures (glibc since 2.2,
  musl): `IPC_STAT` and `IPC_SET` without that flag are `EINVAL`.
- What 64-bit programs lack on Kellos, 32-bit ones lack too: see [SYSCALLS.md](../SYSCALLS.md).

### `int 0x80` in a 64-bit program

It makes i386 calls, as on Linux: i386 numbers (Kellos 32-bit ones in a Kellos program),
arguments cut to 32 bits, and memory from `mmap` in the low 2 GiB. A Linux program's
seccomp filter sees it as `AUDIT_ARCH_I386`.

## glibc programs

`tools/install-glibc32.sh [image] [host-program...]` copies the host's i386 glibc (Debian's
`libc6:i386`, `libstdc++6:i386`) and 32-bit programs to a data disk, as `install-glibc.sh`
does for 64-bit ones. Kellos finds them through the links `/lib/ld-linux.so.2` and
`/lib/i386-linux-gnu`. `tools/mkusb.sh` puts the libraries (`--runtime`) in every boot image.

## Tests

`cargo test --test compat32` runs `lin32test` (raw i386 calls; it also passes on a Linux
host, the reference), `kel32test` (the native ABI), `int80test`, and, if the host has the
i386 libraries, unmodified glibc programs in C and C++. `sound` and `mouse` run 32-bit
builds of their programs too. The host's gcc must accept `-m32`; nothing else is needed.
