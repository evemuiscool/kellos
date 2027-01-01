# System calls

kellos implements a subset of the **Linux x86_64 syscall ABI**: same numbers, same
registers, same struct layouts (`stat`, `linux_dirent64`, `utsname`, `timespec`,
`winsize`), same `-errno` returns and wait-status encoding. The programs in `user/` are
ordinary static Linux executables and also run on real Linux; dynamically linked
programs (musl or glibc) run through their own dynamic linker.

ABI: `syscall` instruction, number in `rax`, args in `rdi rsi rdx r10 r8 r9`,
result in `rax` (negative = `-errno`). `rcx`/`r11` are clobbered.

Every process has an ABI personality, `linux` or `kellos`, chosen at `execve` from
the program's ELF branding (a `Kellos` note, see [docs/abi.md](docs/abi.md)) and
shown as `Abi:` in `/proc/<pid>/status`. Unbranded programs are `linux`. Kellos ABI
version 1 has its own dispatch table, with Linux's numbers and handlers for the calls
it shares with Linux, and Kellos-only calls from 1024 (ENOSYS for Linux processes):

| # | Name | Notes |
|---|------|-------|
| 1024 | kellos_abi_info | Kellos processes only: ABI version, supported versions, CPUs, feature bits (framebuffer, NVIDIA GPU, IOMMU, sound, swap), kernel release and build ([docs/abi.md](docs/abi.md)) |

32-bit programs use `int 0x80`, with Linux's i386 ABI or the native Kellos 32-bit one, and
reach the same calls: [docs/abi32.md](docs/abi32.md).

## Processes
| # | Name | Notes |
|---|------|-------|
| 57, 58 | fork, vfork | fork: copy-on-write (writable pages are shared read-only until either side writes, `Shared:` in /proc/meminfo); vfork: the child runs in the parent's memory and the parent sleeps until it execs or exits |
| 56, 435 | clone, clone3 | threads (`CLONE_THREAD`, which needs `CLONE_SIGHAND` and `CLONE_VM`) and processes; `CLONE_VM`, `CLONE_FILES`, `CLONE_FS` share instead of copying; `CLONE_SETTLS`, `CLONE_PARENT_SETTID`, `CLONE_CHILD_SETTID`, `CLONE_CHILD_CLEARTID`, `CLONE_VFORK` (parent sleeps until the child execs or exits), `CLONE_PARENT`. `CLONE_NEWUSER`, `CLONE_NEWNS`, `CLONE_NEWPID` and `CLONE_NEWNET` (see Namespaces); the other namespaces and `CLONE_PIDFD` → `-EINVAL`. `CLONE_SIGHAND` without `CLONE_THREAD` copies the handlers |
| 59 | execve | From a multi-threaded process: the other threads exit first, and a non-main thread takes over the process's pid. ELF from the filesystem: static (`ET_EXEC`), PIE (`ET_DYN`, loaded at 0x5_5555_4000) or dynamically linked (its `PT_INTERP` dynamic linker loaded in the mmap area and started first; `AT_BASE`, `AT_ENTRY`, `AT_PHDR`, `AT_EXECFN`, `AT_HWCAP`... in the aux vector). Missing interpreter → `-ENOENT`, unusable one → `-ELIBBAD`. Sets the ABI personality from the program's branding (a Kellos note with an unknown ABI version → `-ENOEXEC`). Closes `O_CLOEXEC` fds |
| 60, 231 | exit, exit_group | `exit` ends one thread, `exit_group` all of them. The process ends (SIGCHLD, wait4) with its last thread; the main thread may exit first |
| 61 | wait4 | pid -1/0/>0/<-1, `WNOHANG`, `WUNTRACED`, `WCONTINUED`; Linux wait-status encoding; `rusage` gets the child's CPU time |
| 247 | waitid | `P_ALL P_PID P_PGID` (`P_PIDFD` is `EBADF`: no pidfds); `WEXITED WSTOPPED WCONTINUED WNOHANG WNOWAIT`; siginfo and `rusage` as on Linux |
| 62 | kill | pid >0, 0, -1, -pgid; `EPERM` unless root or the sender's real/effective uid matches the target's real/saved uid (Linux's rule; `kill(-1)` skips such targets and returns 0) |
| 13 | rt_sigaction | handlers run on a Linux `rt_sigframe`; `SA_RESTORER` required (libc sets it) |
| 14 | rt_sigprocmask | per-thread mask; `SIG_BLOCK`/`UNBLOCK`/`SETMASK`; SIGKILL/SIGSTOP can't be blocked |
| 39, 186, 218 | getpid, gettid, set_tid_address | getpid = thread group id, gettid = thread id. At thread exit the `set_tid_address` word is zeroed and futex-woken (pthread_join) |
| 202 | futex | `WAIT`, `WAKE`, `WAIT_BITSET`, `WAKE_BITSET`, `REQUEUE`, `CMP_REQUEUE`, `WAKE_OP`; private and shared; PI futexes (`LOCK_PI`, `LOCK_PI2`, `TRYLOCK_PI`, `UNLOCK_PI`): the ownership protocol, no priority boosting |
| 273, 274 | set_robust_list, get_robust_list | robust mutexes held by an exiting thread get `FUTEX_OWNER_DIED` |
| 203 | sched_setaffinity | accepted, not enforced |
| 317 | seccomp | `SET_MODE_STRICT`, `SET_MODE_FILTER` (`TSYNC`, `TSYNC_ESRCH`; `LOG` and `SPEC_ALLOW` accepted), `GET_ACTION_AVAIL`. Classic BPF filters with Linux's checks and limits; verdicts `KILL_PROCESS`, `KILL_THREAD`, `TRAP` (SIGSYS with `SYS_SECCOMP` siginfo), `ERRNO`, `LOG`, `ALLOW`; `TRACE` and `USER_NOTIF` act as without a tracer or listener (`ENOSYS`). Kept by fork, clone and execve (`src/seccomp.rs`) |
| 157 | prctl | `PR_SET_SECCOMP`, `PR_GET_SECCOMP`, `PR_SET_NO_NEW_PRIVS`, `PR_GET_NO_NEW_PRIVS`, `PR_SET_KEEPCAPS`, `PR_GET_KEEPCAPS`; other options return 0 without effect |
| 187 | readahead | a hint: accepted (pages are read when used) |
| 251, 252 | ioprio_set, ioprio_get | one I/O class: setting is accepted, getting returns 0 (none set) |
| 142-145 | sched_setparam, sched_getparam, sched_setscheduler, sched_getscheduler | everything is `SCHED_OTHER` priority 0; setting a policy is accepted, not enforced |
| 146, 147 | sched_get_priority_max, sched_get_priority_min | 0 for `SCHED_OTHER`/`BATCH`/`IDLE`, 99/1 for `SCHED_FIFO`/`RR` |
| 110 | getppid | |
| 109, 111, 121 | setpgid, getpgrp, getpgid | process groups (used for Ctrl+C job control) |
| 24 | sched_yield | |
| 102/104/107/108 | getuid/getgid/geteuid/getegid | the process's ids (`src/cred.rs`); processes start as root |
| 103 | syslog | kernel log ring (actions 0-10: read, read-all, read-clear, clear, console level, size); used by `dmesg` |

## Files

All of these go through the VFS (`src/vfs/`, see `src/vfs/syscalls.rs`): every `*at`
call takes a real `dirfd` (or `AT_FDCWD`), relative paths start at it, absolute ones
at the process root. Paths resolve `.`/`..` (across mount points both ways), symlinks
(40 at most: `ELOOP`), trailing slashes. Up to 1024 descriptors per process; `dup*`,
`F_DUPFD` and fork share the open file description (offset, status flags), `open`
makes a new one. Permissions are Linux's (`vfs::permission`, `src/vfs/namei.rs`): mode
bits against the filesystem uid, gid and groups; `CAP_DAC_OVERRIDE` and
`CAP_DAC_READ_SEARCH`; search permission on every directory of a path; w+x on the
directory to create or remove names; sticky directories; set-group-ID directories; new
files owned by the filesystem uid/gid. chmod and utimes need ownership or `CAP_FOWNER`,
chown `CAP_CHOWN`; writes, truncation and chown clear set-user-ID. execve honours
set-user-ID and set-group-ID bits (not on `nosuid` mounts or after `no_new_privs`) and
sets `AT_SECURE`. Capabilities follow Linux's rules without file capabilities: leaving
uid 0 drops them, execve gives root all of them and others none. mount, umount, swapon,
chroot and device mknod need their capabilities.

| # | Name | Notes |
|---|------|-------|
| 0, 1, 19, 20 | read, write, readv, writev | files, directories (`EISDIR`), ttys, pipes, FIFOs, sockets, devices |
| 17, 18, 295, 296 | pread64, pwrite64, preadv, pwritev | |
| 2, 85, 257 | open, creat, openat | `O_CREAT O_EXCL O_TRUNC O_APPEND O_DIRECTORY O_NOFOLLOW O_CLOEXEC O_NONBLOCK O_PATH`; `O_APPEND` writes are atomic |
| 3 | close | an unlinked file lives until its last descriptor closes |
| 4, 5, 6, 262, 332 | stat, fstat, lstat, newfstatat, statx | `AT_SYMLINK_NOFOLLOW`, `AT_EMPTY_PATH`; real `st_dev`, `st_ino`, `st_nlink`, `st_blocks`, times |
| 8 | lseek | `SEEK_SET/CUR/END/DATA/HOLE` |
| 217 | getdents64 | offsets stay valid while the directory changes |
| 21, 269, 439 | access, faccessat, faccessat2 | `R_OK W_OK X_OK`, with the real uid and gid unless `AT_EACCESS`; `EROFS` for `W_OK` on a read-only filesystem |
| 32, 33, 292 | dup, dup2, dup3 | |
| 72 | fcntl | `F_DUPFD(_CLOEXEC) F_GETFD F_SETFD F_GETFL F_SETFL F_GETPIPE_SZ`; `F_ADD_SEALS`/`F_GET_SEALS` on memfds (shrink, grow, write, future-write, seal; enforced on write, truncate and shared writable mmap); record locks (`F_GETLK/F_SETLK(W)`, OFD variants) succeed but are **not enforced** |
| 73 | flock | succeeds, **not enforced** |
| 79, 80, 81, 161 | getcwd, chdir, fchdir, chroot | the cwd and root are (mount, dentry) references: getcwd follows renames |
| 83, 258, 84 | mkdir, mkdirat, rmdir | |
| 87, 263 | unlink, unlinkat | `AT_REMOVEDIR` |
| 82, 264, 316 | rename, renameat, renameat2 | atomic within a filesystem, `EXDEV` across; `RENAME_NOREPLACE`, `RENAME_EXCHANGE` |
| 86, 265 | link, linkat | `AT_SYMLINK_FOLLOW`, `AT_EMPTY_PATH`; `EXDEV` across filesystems |
| 88, 266, 89, 267 | symlink, symlinkat, readlink, readlinkat | |
| 133, 259 | mknod, mknodat | FIFOs, character and block device nodes, sockets, regular files |
| 90, 91, 268 | chmod, fchmod, fchmodat | stored |
| 92, 93, 94, 260 | chown, fchown, lchown, fchownat | stored |
| 132, 235, 261, 280 | utime, utimes, futimesat, utimensat | `UTIME_NOW`, `UTIME_OMIT` |
| 76, 77, 285 | truncate, ftruncate, fallocate | fallocate: mode 0 only (extends the file) |
| 74, 75, 162, 306 | fsync, fdatasync, sync, syncfs | write back the page cache and filesystem metadata |
| 188-199 | *xattr | no extended attributes: get → `-ENODATA`, list → empty, set/remove → `-EOPNOTSUPP` |
| 221 | fadvise64 | accepted (checks the fd), no effect |
| 137, 138 | statfs, fstatfs | |
| 165, 166 | mount, umount2 | types `ext2`, `ext3`/`ext4` (read-only: a read-write mount fails with `EROFS`, which BusyBox `mount` retries read-only), `tmpfs`/`ramfs`, `proc`; `MS_RDONLY`, `MS_NOSUID`, `MS_NODEV`, `MS_NOEXEC` per mount, `MS_REMOUNT` (with `MS_BIND`: this mount only), `MS_BIND` (files too) and `MS_REC`, `MS_MOVE`, `MS_PRIVATE`/`MS_SLAVE` (nothing to do: every mount is private), `MS_UNBINDABLE`; `MS_SHARED` → `-EINVAL`; `MNT_DETACH` (the whole tree), `MNT_FORCE`; 2048 mounts per namespace; a device mounted twice is one filesystem (`-EBUSY` read-only beside read-write, `-EROFS` the other way round) |
| 155 | pivot_root | not in the initial mount namespace (`-EINVAL`) |
| 436 | close_range | `CLOSE_RANGE_UNSHARE`, `CLOSE_RANGE_CLOEXEC` |
| 22, 293 | pipe, pipe2 | `O_CLOEXEC`, `O_NONBLOCK`, `O_DIRECT` (packet mode) |
| 284, 290 | eventfd, eventfd2 | `EFD_SEMAPHORE`, `EFD_NONBLOCK`, `EFD_CLOEXEC`; blocking read/write, poll |
| 283, 286, 287 | timerfd_create, timerfd_settime, timerfd_gettime | `CLOCK_MONOTONIC`/`BOOTTIME`/`REALTIME`; one-shot and periodic, `TFD_TIMER_ABSTIME`; read returns the expiry count (missed periods counted), blocking, poll, epoll |
| 282, 289 | signalfd, signalfd4 | reads the caller's pending signals in the mask (block them first) as `signalfd_siginfo` (signal number only, `SI_USER`); blocking, poll, epoll; a new mask for an existing fd |
| 253, 294, 254, 255 | inotify_init, inotify_init1, inotify_add_watch, inotify_rm_watch | a stub: watches are checked and numbered, but no event is ever reported |
| 40 | sendfile | |
| 16 | ioctl | tty: `TCGETS TCSETS[WF] TIOCGWINSZ TIOCSWINSZ TIOCGPGRP TIOCSPGRP FIONREAD TCFLSH ...`; any fd: `FIONBIO FIOCLEX FIONCLEX` |
| 167, 168 | swapon, swapoff | block devices and regular files (ext2) made by `mkswap`; `SWAP_FLAG_PREFER` priorities; an active swap file refuses writes/truncate (`ETXTBSY`); swapoff reads every page back; `/proc/swaps` |
| 169 | reboot | `RESTART`, `POWER_OFF` (exits QEMU), `HALT`: all sync and unmount first |

## Memory
Address spaces are a sorted map of VMAs (`src/mm`); pages are faulted in on first touch
(anonymous zero-fill, file pages straight from the page cache, private copy-on-write).
A bad access kills the process with `SIGSEGV` (`SEGV_MAPERR`/`SEGV_ACCERR`), a file page
past EOF with `SIGBUS`; signal handlers are not run for faults.

| # | Name | Notes |
|---|------|-------|
| 9 | mmap | anonymous and file, `MAP_PRIVATE`/`MAP_SHARED`/`MAP_SHARED_VALIDATE`, `MAP_FIXED`, `MAP_FIXED_NOREPLACE`, `MAP_POPULATE`, `MAP_NORESERVE`, `MAP_GROWSDOWN`, `MAP_STACK`, `MAP_32BIT` (ignored), hint addresses. Files: regular files (ext2, ext3/ext4, tmpfs), `/dev/zero`, `/dev/mem` (non-RAM, read-only on real hardware), `/dev/fb0` (write-combining). Shared dirty pages are written back by `msync`, `fsync`, `munmap`, exit and the flusher |
| 10 | mprotect | enforced; `PROT_NONE`, `PROT_GROWSDOWN`; `EACCES` past the file's open mode |
| 11 | munmap | splits VMAs |
| 12 | brk | the heap is a VMA (`[heap]`) |
| 25 | mremap | shrink, grow in place, `MREMAP_MAYMOVE`, `MREMAP_FIXED` |
| 26 | msync | `MS_SYNC`, `MS_ASYNC`, `MS_INVALIDATE` (no-op) |
| 27 | mincore | |
| 28 | madvise | `DONTNEED`, `FREE`, `REMOVE`, `WILLNEED`, `DONTFORK`, `DOFORK`, `POPULATE_READ/WRITE`; hints accepted as no-ops |
| 149, 150, 151, 152, 325 | mlock, munlock, mlockall, munlockall, mlock2 | `VM_LOCKED`: never swapped out; populated unless `MLOCK_ONFAULT`/`MCL_ONFAULT`; `MCL_FUTURE` accepted but later mappings aren't locked; not inherited by fork |

`/proc/<pid>/maps`, `smaps` and `statm` describe the address space; `/proc/meminfo` has `Mapped:`.

## Namespaces
| # | Name | Notes |
|---|------|-------|
| 272 | unshare | `CLONE_NEWUSER`, `CLONE_NEWNS`, `CLONE_NEWPID` (for new children), `CLONE_NEWNET`, `CLONE_FS`, `CLONE_FILES`, `CLONE_SYSVSEM`; `CLONE_THREAD`, `CLONE_SIGHAND`, `CLONE_VM` only in a process with one thread |
| 308 | setns | `/proc/<pid>/ns/{user,mnt,pid,net}`; pidfds don't exist |

User, mount, PID and network namespaces, enough for bubblewrap, Steam's container runtime and
Chromium's sandbox, for any user. In a user namespace a process has every capability over what that namespace owns
(its mounts, files whose owner and group it maps) and none elsewhere; it can mount tmpfs
and bind mounts. Mounts copied into a less privileged namespace are locked, as on Linux.
A PID namespace numbers its processes from 1; they see no others, and all end with its
first one. proc can be mounted in one, and shows only its processes.
A network namespace has interfaces, addresses, routes, ports, abstract AF_UNIX names and
`/proc/net` of its own; a socket stays in the one it was made in. A new one has only `lo`,
down. rtnetlink makes veth pairs (`ip link add type veth`) and moves interfaces
(`IFLA_NET_NS_PID`, `IFLA_NET_NS_FD`), network cards too, but not WiFi ones. There is no
packet forwarding, bridge or NAT, so a namespace reaches the outside only through a card
moved into it. Simulated WiFi radios belong to the namespace they were made in.
A `/proc/<pid>/ns` file can be bind-mounted to keep a namespace (not a mount namespace's).
Missing: the other namespaces (ipc, uts, cgroup, time; `/proc/<pid>/ns` doesn't list
them, so programs can tell), shared mounts, `devpts`
(so `bwrap --dev` fails; `--dev-bind /dev /dev` works), and the new mount API (`mount_setattr`, `fsopen`, ...).
The code is in `src/userns.rs`, `src/pidns.rs` and `src/vfs/mount.rs`, the test `user/c/nstest.c`.

## System V IPC
| # | Name | Notes |
|---|------|-------|
| 64, 65, 220 | semget, semop, semtimedop | all or nothing; waiters are served in order, by whoever changes the set; `IPC_NOWAIT`, `SEM_UNDO` (shared by threads, `CLONE_SYSVSEM`); limits: 32000 sets of up to 32000, 256000 semaphores in all, 500 operations |
| 66 | semctl | `GETVAL SETVAL GETALL SETALL GETPID GETNCNT GETZCNT`, `IPC_STAT IPC_SET IPC_RMID IPC_INFO`, `SEM_STAT SEM_STAT_ANY SEM_INFO` |
| 29, 30, 67 | shmget, shmat, shmdt | zero-filled when touched, never swapped out; `SHM_RDONLY SHM_RND SHM_REMAP SHM_EXEC`; `SHM_HUGETLB` is `ENOMEM`; 4096 segments |
| 31 | shmctl | `IPC_STAT IPC_SET IPC_RMID IPC_INFO`, `SHM_STAT SHM_STAT_ANY SHM_INFO`, `SHM_LOCK SHM_UNLOCK` (only the mode bit: nothing to do); a removed segment lives until its last detach |

Permissions are checked as on Linux. `/proc/sysvipc/{sem,shm}`, `/proc/sys/kernel/{sem,shmmax,shmall,shmmni}`.
Message queues (68-71) are not implemented. The code is in `src/ipc/`, the test `user/c/sysvtest.c`.

## Misc
| # | Name | Notes |
|---|------|-------|
| 35 | nanosleep | 10 ms resolution (100 Hz PIT) |
| 228 | clock_gettime | every clock = time since boot (no RTC driver) |
| 63 | uname | sysname `kellos`; release `6.12.0-kellos` for Linux programs (old glibc refuses to run below 3.2), Kellos's own (`0.4.0`) for native ones; `/proc/version` and `/proc/sys/kernel/osrelease` say the same |
| 158 | arch_prctl | `ARCH_SET_FS` / `ARCH_GET_FS` (TLS), `ARCH_SET_GS` / `ARCH_GET_GS` (per thread, kept across switches and fork; reset by execve) |
| 318 | getrandom | xorshift seeded from TSC: *not* cryptographic |

Anything else returns `-ENOSYS` and logs `[syscall] unimplemented syscall N` on serial —
that's the to-do list when porting a new program.

## Adding a syscall
1. Add the number to `mod nr` in `src/syscall.rs` (from Linux's `syscall_64.tbl`).
2. Add a `nr::FOO => sys_foo(a0, a1, ...)` arm in `dispatch`.
3. Write `fn sys_foo(...) -> SysResult`. Validate every user pointer with
   `user_slice` / `user_slice_mut` / `read_user` / `write_user` / `read_cstr`;
   never dereference a raw user address directly.
4. To block, loop on `process::block(Wait::...)` + `process::check_signals()`, and teach
   `Scheduler::can_run` when that wait is over.
5. Add a program in `user/c/` and a test in `tests/userspace.rs`.

## Filesystem
In-memory (lost on reboot): `/bin` (embedded programs), `/etc/motd`, `/tmp`, `/home`,
and `/proc/{ps,uptime,meminfo}` generated on open.

## Sockets (AF_INET, AF_INET6, AF_PACKET, AF_NETLINK; src/net/)
As on Linux, raw and packet sockets need `CAP_NET_RAW` (`-EPERM`), binding a TCP or UDP port
below 1024 `CAP_NET_BIND_SERVICE` (`-EACCES`), and changing the network (interface and
routing ioctls, rtnetlink, TAP devices) `CAP_NET_ADMIN`, each in the user namespace that
owns the network namespace.


| nr | name | notes |
|----|------|-------|
| 41 | socket | `AF_INET`/`AF_INET6`: `SOCK_STREAM` (TCP), `SOCK_DGRAM` (UDP), `SOCK_DGRAM`+`IPPROTO_ICMP`/`IPPROTO_ICMPV6` (Linux "ping socket": the kernel sets the echo identifier), `SOCK_RAW` with any protocol; `AF_PACKET` `SOCK_RAW`/`SOCK_DGRAM`; `AF_NETLINK` `NETLINK_ROUTE`. `SOCK_NONBLOCK`, `SOCK_CLOEXEC` |
| 42 | connect | TCP blocks until the handshake finishes (`ECONNREFUSED`, `ETIMEDOUT`, `EHOSTUNREACH`), or `EINPROGRESS` when non-blocking (then `poll` for writable and read `SO_ERROR`); UDP records the peer (`AF_UNSPEC` dissolves it) |
| 44, 46, 307 | sendto, sendmsg, sendmmsg | dest address optional once connected; `MSG_DONTWAIT`, `MSG_NOSIGNAL` (else `SIGPIPE` with `EPIPE`), `MSG_DONTROUTE`; `IP_PKTINFO`/`IPV6_PKTINFO` choose the source |
| 45, 47, 299 | recvfrom, recvmsg, recvmmsg | honour `SO_RCVTIMEO` (`EAGAIN` on timeout); `MSG_DONTWAIT`, `MSG_PEEK`, `MSG_TRUNC`, `MSG_WAITALL`; control messages `IP_PKTINFO`, `IP_TTL`, `IP_TOS`, `IPV6_PKTINFO`, `IPV6_HOPLIMIT` (RFC 3542 and 2292 numbering), `IPV6_TCLASS`, `SO_TIMESTAMP`, `PACKET_AUXDATA` |
| 48 | shutdown | `SHUT_RD` (reads return EOF), `SHUT_WR` (TCP sends its FIN, later writes `EPIPE`), `SHUT_RDWR`; `ENOTCONN` if not connected |
| 50 | listen | TCP; backlog clamped to 1..4096, SYNs beyond it are dropped (client retries) |
| 43, 288 | accept, accept4 | blocks (honours `SO_RCVTIMEO` and `O_NONBLOCK`); `SOCK_CLOEXEC`, `SOCK_NONBLOCK` |
| 49 | bind | local address (must be ours, or any/broadcast/multicast) and port; port 0 picks one from 32768..60999; packet sockets: interface and protocol; netlink: port id |
| 51/52 | getsockname / getpeername | `sockaddr_in`, `sockaddr_in6` (scope id for link-local), `sockaddr_ll` (with the interface's MAC), `sockaddr_nl` |
| 54, 55 | setsockopt, getsockopt | `SOL_SOCKET`: `SO_REUSEADDR`, `SO_REUSEPORT`, `SO_BROADCAST`, `SO_KEEPALIVE`, `SO_LINGER`, `SO_RCVBUF`/`SO_SNDBUF`, `SO_RCVTIMEO`/`SO_SNDTIMEO`, `SO_BINDTODEVICE`/`SO_BINDTOIFINDEX`, `SO_TIMESTAMP`, `SO_ERROR`, `SO_TYPE`, `SO_DOMAIN`, `SO_PROTOCOL`, `SO_ACCEPTCONN`; `IPPROTO_IP`: `IP_TTL`, `IP_TOS`, `IP_HDRINCL`, `IP_PKTINFO`, `IP_RECVTTL`, `IP_MTU_DISCOVER`, `IP_MTU`, multicast (`IP_ADD/DROP_MEMBERSHIP`, `IP_MULTICAST_IF/TTL/LOOP`); `IPPROTO_IPV6`: `IPV6_V6ONLY`, `IPV6_UNICAST_HOPS`, `IPV6_RECVPKTINFO`, `IPV6_RECVHOPLIMIT`, `IPV6_CHECKSUM`, multicast; `IPPROTO_TCP`: `TCP_NODELAY`, `TCP_MAXSEG`, `TCP_KEEPIDLE`/`KEEPINTVL`/`KEEPCNT`, `TCP_INFO`, `TCP_CONGESTION` (`reno`); `SOL_RAW`: `ICMP_FILTER`, `IPV6_CHECKSUM`; `IPPROTO_ICMPV6`: `ICMP6_FILTER`; `SOL_PACKET`: `PACKET_ADD/DROP_MEMBERSHIP` (promiscuous), `PACKET_AUXDATA`, `PACKET_IGNORE_OUTGOING`; `SOL_NETLINK`: group membership. Other common options are accepted and ignored; unknown ones `ENOPROTOOPT` |
| 16 | ioctl | `FIONREAD`/`SIOCINQ`, `SIOCOUTQ`, `SIOCATMARK`; `SIOCGIFCONF`, `SIOCGIFNAME`, `SIOCGIFINDEX`, `SIOC[GS]IFFLAGS`, `SIOC[GS]IFADDR` (an `in6_ifreq` on `AF_INET6` sockets), `SIOCDIFADDR`, `SIOC[GS]IFNETMASK`, `SIOC[GS]IFBRDADDR`, `SIOCGIFDSTADDR`, `SIOC[GS]IFMTU`, `SIOCGIFHWADDR`, `SIOC[GS]IFTXQLEN`, `SIOCSIFNAME`, `SIOCGIFMETRIC`, `SIOCGIFMAP`; `SIOCADDRT`/`SIOCDELRT` (`rtentry`, or `in6_rtmsg` on `AF_INET6`); `SIOCSARP`/`SIOCGARP`/`SIOCDARP`. The interface requests work on `AF_UNIX` sockets too (musl's `if_nametoindex`). `SIOCETHTOOL` → `EOPNOTSUPP` |

`read`/`write` work on sockets too. `poll`/`select` report a listening socket readable when a connection is waiting.
Loopback: 127.0.0.0/8 and ::1 are on `lo`; packets to any of our own addresses are delivered locally.
Binding a TCP port only conflicts with another listening or unconnected socket, so servers can restart
immediately with connections still in TIME_WAIT (Linux needs `SO_REUSEADDR` for that).

Netlink (`NETLINK_ROUTE`): `RTM_GETLINK`/`NEWLINK`/`SETLINK` (up/down, MTU, name, promiscuous, `NOARP`),
`RTM_GETADDR`/`NEWADDR`/`DELADDR`, `RTM_GETROUTE` (dump, or a lookup like `ip route get`)/`NEWROUTE`/`DELROUTE`,
`RTM_GETNEIGH`/`NEWNEIGH`/`DELNEIGH`; dumps end with `NLMSG_DONE`, `NLM_F_ACK` gets an `NLMSG_ERROR`
acknowledgement. No multicast change notifications.

`cargo run` forwards host `127.0.0.1:8080` → guest port 80 and `127.0.0.1:2323` → guest port 23:
run `httpd -f -p 80 -h /etc &` in kellos, then `curl localhost:8080/motd` on the host.
Every Ethernet interface starts with the kernel DHCP client (under QEMU slirp: 10.0.2.15/24, gateway
10.0.2.2, DNS 10.0.2.3) and IPv6 autoconfiguration (slirp: fec0::/64, router fe80::2, DNS fec0::3); the DNS
servers are written to `/etc/resolv.conf`. Setting an IPv4 address or route by hand (`ifconfig`, `ip`,
`route`, `udhcpc`) stops the kernel client on that interface.

## Unix domain sockets (src/net/unix.rs)

`socket(AF_VSOCK, SOCK_STREAM, 0)`: connections to and from the host of a virtual machine (virtio-vsock), with the
usual socket calls; `EAFNOSUPPORT` without the device. No `SOCK_SEQPACKET` or `SOCK_DGRAM`.

`socket(AF_UNIX, ...)` and `socketpair` (53) with `SOCK_STREAM`, `SOCK_SEQPACKET`, `SOCK_DGRAM`
(`SOCK_RAW` = datagram, like Linux), `SOCK_NONBLOCK`, `SOCK_CLOEXEC`.

- Addresses: filesystem paths (`bind` makes an `S_IFSOCK` node; `EADDRINUSE` if it exists),
  abstract names (leading NUL), autobind (`bind` with only the family: `"\0XXXXX"`).
- `connect` to a listener queues the server end at once (the client may write before
  `accept`); a full backlog blocks (non-blocking: `EAGAIN`). Missing path `ENOENT`, no
  listener `ECONNREFUSED`, other socket type `EPROTOTYPE`.
- Datagram `connect` sets the default destination (`AF_UNSPEC` clears it); `sendto` a
  socket connected elsewhere: `EPERM`; destination gone: `ECONNREFUSED`.
- `sendmsg`/`recvmsg`: `SCM_RIGHTS` (up to 253 files; no room: `MSG_CTRUNC` and they are
  closed), `SCM_CREDENTIALS` (with `SO_PASSCRED`), `MSG_PEEK`, `MSG_TRUNC`, `MSG_WAITALL`,
  `MSG_DONTWAIT`, `MSG_NOSIGNAL`, `MSG_CMSG_CLOEXEC`. Stream reads join writes but stop at
  a message carrying files.
- `shutdown` (EOF for the peer / `EPIPE` + `SIGPIPE`), close with unread data: peer gets
  `ECONNRESET`. `poll`: readable, writable (room in the peer's buffer), hang-up.
- Options: `SO_PEERCRED`, `SO_PASSCRED`, `SO_TYPE`, `SO_ERROR`, `SO_DOMAIN`, `SO_PROTOCOL`,
  `SO_ACCEPTCONN`, `SO_RCVTIMEO`/`SO_SNDTIMEO`, `SO_RCVBUF`/`SO_SNDBUF` (default 208 KiB);
  `FIONREAD`/`SIOCINQ`, `SIOCOUTQ`.
- Not done: garbage collection of file cycles in flight, `sendmmsg`/`recvmmsg`, `SO_PEEK_OFF`.

## Disk

`/disk` is an ext2 filesystem on the second IDE disk (`disk.img`, created by `tools/mkdisk.sh`
on first build and never overwritten). Check it from the host with `e2fsck -fn disk.img`,
browse with `debugfs -R 'ls -l /' disk.img`.

## Pipes, signals, terminal (added with the BusyBox port)

- **Pipes**: `pipe`, `pipe2` (`O_CLOEXEC`, `O_NONBLOCK`, `O_DIRECT`: packets). 64 KiB buffer, writes up to 4096
  bytes are atomic, EOF when the last writer closes, `SIGPIPE` + `EPIPE` when no readers.
- **Signals**: `rt_sigaction` with real user handlers (Linux `rt_sigframe` layout, FPU state
  saved, `SA_RESTORER` required as on Linux), `rt_sigreturn`, `rt_sigprocmask`,
  `rt_sigpending`, `rt_sigsuspend`, `pause`, `alarm`, `setitimer`/`getitimer` (ITIMER_REAL),
  `kill`, `tkill`, `tgkill`, `sigaltstack` (reports "disabled"). With threads: dispositions
  are per process; `kill` makes a signal pending for the process and the first thread not
  blocking it takes it; `tgkill`/`tkill` and faults target one thread; the mask is per
  thread; a fatal signal ends every thread; a stop signal stops them all. `SIGCHLD` is sent on child
  exit. Handlers run when a system call returns; blocking calls return `EINTR`. A process
  spinning in user mode without syscalls gets *default* actions (termination) immediately,
  but runs a *handler* only at its next system call. Stop signals stop the process (see Job control).
- **Terminal**: termios via `TCGETS`/`TCSETS[WF]` (canonical/raw, `ECHO`, `ISIG`, `ICRNL`,
  `VMIN`/`VTIME`, erase/kill/word-erase), `FIONREAD`, `TCFLSH`, `TIOCGWINSZ` (80x24). The VGA
  console is a VT100/ANSI terminal (cursor addressing, erase, insert/delete, scroll regions,
  16 colors, alternate screen, cursor reports). Keys send Linux console sequences.
- **I/O multiplexing**: `poll`, `ppoll`, `select`, `pselect6` over ttys, pipes, eventfds, sockets, files.
- **Also**: `sendmsg`, `recvmsg`, `sysinfo`, `umask`, `getrlimit`/`prlimit64`, `getrusage`, `times`, `gettimeofday`, `time`,
  `clock_nanosleep`, `clock_getres`, `sched_getaffinity`, `setsid`/`getsid`, `getgroups`,
  `getresuid`/`getresgid`. Credentials (src/cred.rs): `setuid`, `setgid`, `setreuid`,
  `setregid`, `setresuid`, `setresgid`, `setfsuid`, `setfsgid`, `setgroups` with Linux's
  rules (euid 0 may set anything, others only swap between real/effective/saved), kept
  across fork and execve; they are checked by `kill`, not yet by file access. `capget`/`capset`
  (per process, kept across fork; bits can be dropped, not gained), `personality`. `execve` runs `#!` scripts.

## BusyBox

`tools/build-busybox.sh` downloads musl 1.2.5 and BusyBox 1.37.0 into `third_party/`
(gitignored), builds musl, then a static BusyBox linked at 0x40400000 (see
`tools/busybox.config` for the overrides). The binary lands in `user/prebuilt/` and the
kernel embeds it: `/bin/<applet>` for all ~400 applets, `/bin/sh` is ash (the init shell).
kellos's own C/Rust programs are in `/usr/bin` (and in `/bin` where BusyBox has no
equivalent). Without a BusyBox build everything still works with kellos's own shell.

Filesystem extras for BusyBox: `/dev/{null,zero,full,random,urandom,tty,console,kmsg}`
and `/dev/sd*` (devfs, nodes open through a character-device registry by major/minor),
`/proc/<pid>/{stat,status,cmdline,comm,exe,cwd,root,fd/,fdinfo/,task/,ns/}` (`ns/{user,mnt,net,pid,pid_for_children}`: Linux's inode numbers for the initial ones), `/proc/<pid>/{mounts,mountinfo,uid_map,gid_map,setgroups}`, `/proc/self`,
`/proc/{stat,loadavg,mounts,devices,filesystems,meminfo,...}`,
`/etc/{passwd,group,hostname,shells,profile}`.

## Python

CPython 3.13 (static musl, `sqlite3`, `curses`, `zlib`, threads; no `ctypes`/`ssl`) lives on the
disk: `/disk/bin/python3` (on `PATH`), stdlib in `/disk/lib/python313.zip`, your own packages in
`/disk/lib/python3.13/site-packages`. Build with `tools/build-python.sh` (downloads CPython,
zlib, ncurses, SQLite; needs host python3.13), install with `tools/install-python.sh [image]`
(default `disk.img`; safe to re-run). Executables are read through the page cache, so
only the first start pays for reading the 9 MB binary from the disk.
`threading` and `concurrent.futures` thread pools work (tests/python.rs).

## Job control

SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU stop a process (default action), SIGCONT resumes it
(at send time, whatever its disposition); the parent gets SIGCHLD and a `WUNTRACED` /
`WCONTINUED` report. With `ISIG`, ^C/^\\/^Z (keyboard or input bytes) send
SIGINT/SIGQUIT/SIGTSTP to the foreground process group; a background group reading
the terminal gets SIGTTIN (or `EIO` if it ignores it). When a parent exits, its stopped
children get SIGHUP + SIGCONT. `/proc/<pid>/fd/N` are "magic" links: opening one
opens the same file as descriptor N (a pipe too), which bash's `<(cmd)` relies on;
`/dev/fd` -> `/proc/self/fd` and `/dev/std{in,out,err}` -> `/proc/self/fd/{0,1,2}`.

## Shells

`/bin/bash` (GNU bash 5.3, `tools/build-bash.sh`, embedded in the kernel) is the login shell
when built; `/bin/sh` stays BusyBox ash. `/etc/bash.bashrc` sets the prompt, aliases and
keeps history in `/disk/.bash_history`; `~/.bashrc` (in `/root`) is read after it.
