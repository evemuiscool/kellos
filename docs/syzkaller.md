# Fuzzing Kellos with syzkaller

The harness is in [kellos-fuzz](https://github.com/evemuiscool/kellos-fuzz): its
`syzkaller/setup.sh` gets syzkaller ready and `syzkaller/run.sh` builds and fuzzes.

## The kernel side

`tools/build-kcov.sh` builds a kernel with `--cfg kellos_kcov`, in `target/kcov`. An
ordinary build has none of this.

- rustc (`sancov-module`) and the C compiler (`-fsanitize-coverage`) put a call in every
  basic block and before every comparison. The hooks are in `csrc/lib/kcov.c`: in C,
  because rustc can't leave a single function uninstrumented.
- `/sys/kernel/debug/kcov` (`src/kcov.rs`) has Linux's ABI: `KCOV_INIT_TRACE`, mmap,
  `KCOV_ENABLE` (program counters or comparison operands) and `KCOV_DISABLE`, per thread.
  Interrupts and softirqs aren't recorded. `KCOV_REMOTE_ENABLE` isn't supported.

## Packet injection

syzkaller's net injection (`NetInjection`) writes frames to a TAP device, `syz_tun`, which
it makes through `/dev/net/tun` (`src/drivers/net/tun.rs`) and sets up with rtnetlink.
Only TAP mode: IFF_TUN, IFF_VNET_HDR and multiqueue are refused, IFF_NAPI is accepted and
does nothing, and IFF_NAPI_FRAGS is refused, so syzkaller goes on without it.

There are no network namespaces, so fuzzed programs see the VM's real interfaces. A kcov
kernel refuses to take eth0 down (EPERM): it carries syzkaller's own connection.

## Crashes

syzkaller's `kellos` VM type recognises `KERNEL PANIC:`, symbolizes the `[bt]` lines and
names the crash after the function. A hang gets an NMI, on which the kernel prints its
CPUs and tasks.

A CPU that loops with interrupts off would show up as whatever breaks first, such as
syzkaller's lost connection. So a kcov kernel has a lockup detector (`src/lockup.rs`): after
about 20 seconds the stuck CPU panics with the backtrace of its loop (`LOCKUP:`), and the
crash is "lockup in <function>". It can't help when every CPU loops.

A fixed bug gets a minimal C reproducer, `user/c/repro_*.c`, run by `tests/trinity.rs`.
