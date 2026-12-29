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

Each executor process has PID and network namespaces of its own: fuzzed programs don't see
the VM's real interfaces, and all that a test leaves behind goes with it. A kcov kernel
also refuses to take eth0 down (EPERM): it carries syzkaller's own connection.

## WiFi emulation

syzkaller's `WifiEmulation` needs what Linux's mac80211_hwsim gives it, and Kellos has
its own version: generic netlink (`src/net/genetlink.rs`) with the `MAC80211_HWSIM`
family (`src/net/wifi/hwsim.rs`: simulated radios that hear each other, frame injection)
and part of `nl80211` (`src/net/wifi/nl80211.rs`), ad-hoc networks for our 802.11 stack
(`src/net/wifi/ibss.rs`), and `/dev/rfkill` (`src/net/wifi/rfkill.rs`). Each executor
process makes two radios (wlan0, wlan1, addresses 08:02:11:00:00:0N) and joins them to an
ad-hoc network, in its own network namespace; they go when that does. A kcov kernel has an empty `/sys/class/mac80211_hwsim`,
which is what syzkaller checks before it enables `syz_80211_inject_frame` and
`syz_80211_join_ibss`. `tests/wifisim.rs` runs the executor's setup sequence
(`user/c/wifisim.c`).

## Crashes

syzkaller's `kellos` VM type recognises `KERNEL PANIC:`, symbolizes the `[bt]` lines and
names the crash after the function. A hang gets an NMI, on which the kernel prints its
CPUs and tasks.

A CPU that loops with interrupts off would show up as whatever breaks first, such as
syzkaller's lost connection. So a kcov kernel has a lockup detector (`src/lockup.rs`): after
about 20 seconds the stuck CPU panics with the backtrace of its loop (`LOCKUP:`), and the
crash is "lockup in <function>". It can't help when every CPU loops.

A fixed bug gets a minimal C reproducer, `user/c/repro_*.c`, run by `tests/trinity.rs`.
