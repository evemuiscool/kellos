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

## Crashes

syzkaller's `kellos` VM type recognises `KERNEL PANIC:`, symbolizes the `[bt]` lines and
names the crash after the function. A hang gets an NMI, on which the kernel prints its
CPUs and tasks.

A fixed bug gets a minimal C reproducer, `user/c/repro_*.c`, run by `tests/trinity.rs`.
