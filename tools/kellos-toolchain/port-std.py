#!/usr/bin/env python3
"""Port Rust's standard library (library/) to Kellos with explicit cfgs.

    port-std.py <rustc-src-dir> [report.md]

Used once per Rust version to make the library/ part of rust-<version>-kellos.patch
(rewrite-cfgs.py no longer touches library/); kept so the port can be redone on a newer
Rust, and so reviewers can see every place the standard library treats Kellos like
Linux, and why. It writes that list (report.md, default
tools/kellos-toolchain/std-kellos-cfgs.md next to this script).

What it does, on a pristine library/:

- Every cfg predicate `target_os = "linux"` in library/**/*.rs and Cargo.toml is a
  *site*. A site gets `target_os = "kellos"` next to it (a sibling in an any(...) list,
  else `any(target_os = "linux", target_os = "kellos")`) when it is SHARED, and is left
  Linux-only when it is one of:
    - glibc/uClibc-only: in an all(...) with target_env = "gnu"/"uclibc" or
      not(target_env = "musl"). Kellos's C library is musl's (the Kellos libc).
    - another architecture: in an all(...) with a target_arch other than x86_64. There
      is no Kellos target for it.
    - documentation: in a doc comment (examples of Linux-only items, e.g.
      std::os::linux's, which Kellos programs reach through std::os::kellos).
    - listed in LINUX_ONLY below (with the reason).
- Every file with a site must be in FILES with the reason its Linux code is Kellos's
  too, or the port fails: a newer Rust with new Linux code needs a decision.
- Build scripts that compare the target OS with "linux" get explicit edits (BUILD).
- std::os gets its Kellos module (std/src/os/kellos, see OS_MODULE), std::os::linux
  becomes Linux-only in public (Kellos compiles it privately and re-exports what
  matches), and std::os::unix's platform module is std::os::kellos on Kellos.

Idempotent: sites already carrying kellos are left alone.
"""
import fnmatch, os, re, sys

root = os.path.abspath(sys.argv[1])
here = os.path.dirname(os.path.abspath(__file__))
report_path = sys.argv[2] if len(sys.argv) > 2 else os.path.join(here, "std-kellos-cfgs.md")
lib = os.path.join(root, "library")
LINUX = re.compile(r'(?<![\w"])target_os\s*=\s*"linux"')

# Why Kellos shares the Linux code of each file (glob patterns, relative to library/).
# Kellos ABI version 1 is Linux's x86_64 system call ABI (numbers, arguments, structure
# layouts, errno values, /proc), and the Kellos libc is musl with Kellos's numbers; so
# code that is Linux-specific because of the kernel interface or musl is Kellos's too.
FILES = {
    # std: the system interface
    "std/src/sys/fs/*": "Files: statx, copy_file_range, O_PATH/O_TMPFILE, fallocate, renameat2, utimensat, /proc/self/fd, the Linux stat/dirent layouts: the Linux syscall ABI.",
    "std/src/sys/fd/*": "File descriptors: preadv2/pwritev2, F_DUPFD_CLOEXEC, the Linux max read size: the Linux syscall ABI.",
    "std/src/sys/io/*": "Kernel copy (copy_file_range, splice, sendfile) and its fallbacks, errno names: the Linux syscall ABI.",
    "std/src/sys/net/*": "Sockets: SOCK_CLOEXEC, MSG_NOSIGNAL, accept4, SO_* and TCP_* options, IPv6 constants: the Linux socket ABI.",
    "std/src/sys/pal/unix/futex.rs": "futex(2) with FUTEX_WAIT_BITSET/FUTEX_PRIVATE_FLAG: the Linux futex ABI (Kellos implements it, PI futexes included).",
    "std/src/sys/pal/unix/mod.rs": "Startup: poll-based fd sanitising, SIGPIPE handling, the Linux errno table: the Linux syscall ABI.",
    "std/src/sys/pal/unix/os*": "current_exe via /proc/self/exe, errno location (musl's __errno_location): Linux /proc and musl.",
    "std/src/sys/pal/unix/stack_overflow.rs": "Guard pages and sigaltstack, the main thread's stack from /proc and pthread_getattr_np (musl): the Linux signal ABI and musl.",
    "std/src/sys/pal/unix/sync/*": "pthread primitives with CLOCK_MONOTONIC condvars: musl.",
    "std/src/sys/pal/unix/time.rs": "clock_gettime with the Linux clock IDs (CLOCK_BOOTTIME), the Linux timespec: the Linux syscall ABI.",
    "std/src/sys/pal/unix/weak/*": "Weak symbols via dlsym and raw syscall! fallbacks through libc::syscall (the Kellos libc's numbers): musl.",
    "std/src/sys/pal/unix/linux/*": "pidfd: the Linux pidfd ABI (clone3 CLONE_PIDFD, pidfd_open, waitid P_PIDFD); std falls back when ENOSYS.",
    "std/src/sys/process/*": "Processes: posix_spawn (musl), pidfds, the Linux wait status encoding, CLOEXEC handling: the Linux syscall ABI and musl.",
    "std/src/sys/thread/*": "Threads: sched_getaffinity, cgroup CPU quotas in /proc and /sys, prctl(PR_SET_NAME), the musl minimum stack size: the Linux syscall ABI and musl.",
    "std/src/sys/thread_local/*": "Native TLS with __cxa_thread_atexit_impl/registered destructors: musl/ELF TLS.",
    "std/src/sys/sync/*": "Futex-based Mutex/Condvar/RwLock/Once/thread parking on the Linux futex ABI.",
    "std/src/sys/random/*": "getrandom(2) (and /dev/urandom): the Linux syscall ABI.",
    "std/src/sys/args/*": "Arguments from the ELF auxiliary vector / static init array: the Linux process ABI.",
    "std/src/sys/exit.rs": "Process exit (exit_group race guard): the Linux syscall ABI with musl.",
    "std/src/sys/helpers/*": "Shared helpers for the Linux syscall ABI.",
    "std/src/sys/mod.rs": "Module selection for the Linux system interface (kernel copy, pidfd).",
    "std/src/sys/time/*": "Time from clock_gettime with the Linux clock IDs.",
    "std/src/sys/pipe/*": "pipe2(O_CLOEXEC): the Linux syscall ABI.",
    "std/src/sys/env_consts.rs": "std::env::consts: Kellos has its own `os` module (OS = \"kellos\"); the wasm case excludes Kellos as it does Linux.",
    "std/src/time.rs": "Instant uses CLOCK_MONOTONIC like on Linux (docs of the platform clock).",
    "std/src/io/stdio.rs": "Std streams: the Linux pipe/tty ABI (kernel copy specialisation).",
    "std/src/io/error.rs": "errno values (raw_os_error examples): the Linux errno ABI.",
    "std/src/os/net/*": "Linux socket extensions (abstract Unix addresses, SO_PASSCRED, TCP_QUICKACK, TCP_DEFER_ACCEPT): the Linux socket ABI; Kellos programs reach them through std::os::kellos::net.",
    "std/src/os/unix/net/*": "Unix sockets: SOCK_CLOEXEC, abstract addresses, SCM_CREDENTIALS, peer credentials (SO_PEERCRED), MSG_NOSIGNAL: the Linux socket ABI.",
    "std/src/os/unix/mod.rs": "std::os::unix's platform module (edited by OS_MODULE: on Kellos it is std::os::kellos).",
    "std/src/os/mod.rs": "std::os itself (edited by OS_MODULE).",
    "std/src/os/linux/*": "std::os::linux (edited by OS_MODULE: Linux-only in public).",
    "std/src/os/fd/*": "File descriptor traits: the Linux fd ABI.",
    "std/src/fs/*": "std::fs tests: the Linux file system ABI.",
    "std/src/process/*": "std::process tests: the Linux process ABI.",
    "std/src/thread/*": "std::thread tests.",
    "std/tests/*": "std integration tests (CPU feature detection through std_detect).",
    "std/build.rs": "std's build script (see BUILD).",
    # core, alloc
    "core/src/ffi/primitives.rs": "C type sizes: only a wasm32-linux case (inert for Kellos).",
    "core/src/*": "Documentation examples only.",
    "coretests/*": "core tests (atomic width expectations): x86_64 like Linux.",
    "alloctests/*": "alloc tests.",
    # runtime support
    "unwind/*": "Unwinding: libunwind/libgcc_s linkage and the unwinder ABI for musl targets.",
    "panic_unwind/*": "Unwinding: the Itanium ABI on ELF.",
    "backtrace/*": "Backtraces: ELF, dl_iterate_phdr, /proc/self/maps (musl and the Linux /proc).",
    "std_detect/*": "CPU features: auxv (getauxval, /proc/self/auxv) as on Linux; on x86_64, cpuid.",
    "stdarch/*": "Architecture intrinsics: AMX needs the Linux arch_prctl(ARCH_REQ_XCOMP_PERM) permission call.",
    "compiler-builtins/*": "compiler-builtins: the Linux atomics helpers (kuser_cmpxchg on ARM, futex) and test gating.",
    "profiler_builtins/*": "profiler runtime: built as for Linux.",
    "rtstartup/*": "Start-up objects.",
}

# Sites left Linux-only although their file is shared: (file glob, text of the line).
LINUX_ONLY = [
    ("std/src/os/mod.rs", "pub mod linux", "std::os::linux is Linux's; Kellos has std::os::kellos (OS_MODULE)."),
    ("std/src/os/linux/mod.rs", "doc(cfg(", "std::os::linux is Linux's (OS_MODULE)."),
    ("std/src/os/unix/mod.rs", "pub use crate::os::linux::*", "std::os::unix's platform on Kellos is std::os::kellos (OS_MODULE)."),
    ("std/src/sys/env_consts.rs", "pub mod os", "std::env::consts::OS is \"kellos\" (own `os` module)."),
]

# Build scripts: (file, old, new). They see "kellos" as the target OS (rewrite-cfgs.py
# no longer maps it to "linux" in library/).
BUILD = [
    ("std/build.rs", '    if target_os == "linux"\n',
     '    if target_os == "linux"\n        || target_os == "kellos"\n'),
]

KELLOS_OS = '''//! Kellos-specific definitions.
//!
//! Kellos (`target_os = "kellos"`) runs Linux programs unchanged through a Linux
//! personality, and its own programs (built for `x86_64-unknown-kellos`) through the
//! Kellos ABI, whose version 1 has the Linux x86_64 system calls, numbered by the
//! Kellos syscall table, plus Kellos-only calls. So the extension traits and types of
//! [`std::os::linux`] that describe the Linux kernel ABI are Kellos's too, and are
//! re-exported here as they are (same items, same stability); Kellos-only interfaces
//! such as [`abi`] are here alone.
//!
//! [`std::os::linux`]: https://doc.rust-lang.org/std/os/linux/index.html

#![stable(feature = "raw_ext", since = "1.1.0")]
#![doc(cfg(target_os = "kellos"))]

pub mod abi;
pub mod fs;
pub mod net;
pub mod process;
pub mod raw;
'''

KELLOS_FS = '''//! Kellos-specific extensions to primitives in the [`std::fs`] module.
//!
//! The same as Linux's (`std::os::linux::fs`): Kellos has the Linux `stat`.
//!
//! [`std::fs`]: crate::fs

#![stable(feature = "metadata_ext", since = "1.1.0")]

#[stable(feature = "metadata_ext", since = "1.1.0")]
pub use crate::os::linux::fs::MetadataExt;
'''

KELLOS_RAW = '''//! Kellos-specific raw type definitions: Linux's x86_64 ones.

#![stable(feature = "raw_ext", since = "1.1.0")]
#![deprecated(
    since = "1.8.0",
    note = "these type aliases are no longer supported by \\
            the standard library, the `libc` crate on \\
            crates.io should be used instead for the correct \\
            definitions"
)]
#![allow(deprecated)]

#[stable(feature = "raw_ext", since = "1.1.0")]
pub use crate::os::linux::raw::*;
'''

KELLOS_NET = '''//! Kellos-specific networking functionality: Linux's (abstract Unix socket addresses,
//! socket options), as the Kellos socket ABI is Linux's.

#![stable(feature = "unix_socket_abstract", since = "1.70.0")]

#[stable(feature = "unix_socket_abstract", since = "1.70.0")]
pub use crate::os::linux::net::SocketAddrExt;
#[unstable(feature = "unix_socket_ancillary_data", issue = "76915")]
pub use crate::os::linux::net::UnixSocketExt;
#[stable(feature = "tcp_quickack", since = "1.89.0")]
pub use crate::os::linux::net::TcpStreamExt;
'''

KELLOS_PROCESS = '''//! Kellos-specific extensions to primitives in the [`std::process`] module: Linux's
//! pidfds (`clone3` with `CLONE_PIDFD`, `pidfd_open`), which Kellos's process ABI has.
//!
//! [`std::process`]: crate::process

#![unstable(feature = "linux_pidfd", issue = "82971")]

pub use crate::os::linux::process::{ChildExt, CommandExt, PidFd};
'''

KELLOS_ABI = '''//! The Kellos ABI: what the kernel a program runs on says about itself.
//!
//! [`abi_info`] wraps the Kellos-only system call `kellos_abi_info` (number 1024, see
//! Kellos's docs/abi.md), through the Kellos libc's `kellos_abi_info()`.

#![unstable(feature = "kellos_abi", issue = "none")]

use crate::ffi::CStr;
use crate::{fmt, io};

/// What [`abi_info`] reports: the Kellos ABI the calling program runs, the versions the
/// kernel supports, and what the system has.
#[derive(Clone)]
pub struct AbiInfo {
    raw: libc::kellos_abi_info,
}

/// System features, bits of [`AbiInfo::features`].
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Features(u64);

impl Features {
    /// The kernel runs unmodified Linux x86_64 programs (its Linux personality).
    pub const LINUX_ABI: Features = Features(libc::KELLOS_FEATURE_LINUX_ABI);
    /// A framebuffer console.
    pub const FRAMEBUFFER: Features = Features(libc::KELLOS_FEATURE_FRAMEBUFFER);
    /// The NVIDIA GPU driver, bound to a GPU.
    pub const NVIDIA_GPU: Features = Features(libc::KELLOS_FEATURE_NVIDIA_GPU);
    /// DMA remapping by an IOMMU.
    pub const IOMMU: Features = Features(libc::KELLOS_FEATURE_IOMMU);
    /// A sound card.
    pub const SOUND: Features = Features(libc::KELLOS_FEATURE_SOUND);
    /// Active swap space.
    pub const SWAP: Features = Features(libc::KELLOS_FEATURE_SWAP);
    /// 32-bit programs, Kellos and Linux ones.
    pub const COMPAT32: Features = Features(libc::KELLOS_FEATURE_COMPAT32);

    /// The raw bits (`KELLOS_FEATURE_*`).
    pub fn bits(self) -> u64 {
        self.0
    }
    /// Whether all of `other`'s features are present.
    pub fn contains(self, other: Features) -> bool {
        self.0 & other.0 == other.0
    }
}

impl fmt::Debug for Features {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NAMES: [(Features, &str); 6] = [
            (Features::LINUX_ABI, "LINUX_ABI"),
            (Features::FRAMEBUFFER, "FRAMEBUFFER"),
            (Features::NVIDIA_GPU, "NVIDIA_GPU"),
            (Features::IOMMU, "IOMMU"),
            (Features::SOUND, "SOUND"),
            (Features::SWAP, "SWAP"),
        ];
        let mut rest = self.0;
        let mut first = true;
        for (feat, name) in NAMES {
            if self.contains(feat) {
                f.write_str(if first { "" } else { " | " })?;
                f.write_str(name)?;
                rest &= !feat.0;
                first = false;
            }
        }
        if rest != 0 || first {
            if !first {
                f.write_str(" | ")?;
            }
            write!(f, "{rest:#x}")?;
        }
        Ok(())
    }
}

/// A process's system call personality.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Personality {
    /// The Linux x86_64 ABI (programs without the Kellos ELF note).
    Linux,
    /// The Kellos ABI (programs carrying the Kellos ELF note, such as everything built
    /// for `x86_64-unknown-kellos`).
    Kellos,
}

fn c_field(b: &[libc::c_char]) -> &str {
    // SAFETY: c_char and u8 have the same size and alignment.
    let b = unsafe { crate::slice::from_raw_parts(b.as_ptr().cast::<u8>(), b.len()) };
    CStr::from_bytes_until_nul(b).ok().and_then(|s| s.to_str().ok()).unwrap_or("")
}

impl AbiInfo {
    /// The Kellos ABI version this program runs (the version in its ELF note).
    pub fn abi_version(&self) -> u32 {
        self.raw.abi_version
    }
    /// The oldest and newest Kellos ABI versions the kernel runs.
    pub fn supported_versions(&self) -> crate::ops::RangeInclusive<u32> {
        self.raw.abi_min..=self.raw.abi_max
    }
    /// This process's system call personality (always [`Personality::Kellos`]: Linux
    /// processes cannot make the call).
    pub fn personality(&self) -> Personality {
        if self.raw.personality == libc::KELLOS_PERSONALITY_KELLOS {
            Personality::Kellos
        } else {
            Personality::Linux
        }
    }
    /// The number of CPUs online.
    pub fn cpus(&self) -> u32 {
        self.raw.cpus
    }
    /// What the system has.
    pub fn features(&self) -> Features {
        Features(self.raw.features)
    }
    /// The kernel's release (what `uname -r` says).
    pub fn release(&self) -> &str {
        c_field(&self.raw.release)
    }
    /// The kernel's build: its source revision and build profile.
    pub fn build_id(&self) -> &str {
        c_field(&self.raw.build_id)
    }
}

impl fmt::Debug for AbiInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AbiInfo")
            .field("abi_version", &self.abi_version())
            .field("supported_versions", &self.supported_versions())
            .field("personality", &self.personality())
            .field("cpus", &self.cpus())
            .field("features", &self.features())
            .field("release", &self.release())
            .field("build_id", &self.build_id())
            .finish()
    }
}

/// Asks the kernel about the Kellos ABI (the `kellos_abi_info` system call).
///
/// # Errors
///
/// `ENOSYS` (an [`io::Error`] of kind [`io::ErrorKind::Unsupported`]) when the
/// process does not run with the Kellos personality, or on a kernel without the call.
///
/// # Examples
///
/// ```no_run
/// #![feature(kellos_abi)]
/// use std::os::kellos::abi::{abi_info, Features};
///
/// let info = abi_info()?;
/// println!("Kellos ABI {} on kernel {} ({})", info.abi_version(), info.release(), info.build_id());
/// if info.features().contains(Features::NVIDIA_GPU) {
///     println!("a GPU is available");
/// }
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn abi_info() -> io::Result<AbiInfo> {
    let mut raw: libc::kellos_abi_info = unsafe { crate::mem::zeroed() };
    let len = crate::mem::size_of::<libc::kellos_abi_info>();
    // SAFETY: `raw` is a writable kellos_abi_info of `len` bytes.
    let n = unsafe { libc::kellos_abi_info(&mut raw, len) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(AbiInfo { raw })
}
'''

def enclosing(text, pos):
    """(name, index of '(') of the innermost call around pos, or (None, None)."""
    depth, i = 0, pos - 1
    while i >= 0:
        c = text[i]
        if c == ")": depth += 1
        elif c == "(":
            if depth == 0:
                j = i
                while j > 0 and (text[j - 1].isalnum() or text[j - 1] == "_"): j -= 1
                return text[j:i], i
            depth -= 1
        i -= 1
    return None, None

def close_of(text, open_idx):
    depth = 0
    for k in range(open_idx, len(text)):
        if text[k] == "(": depth += 1
        elif text[k] == ")":
            depth -= 1
            if depth == 0: return k
    return len(text) - 1

def all_groups(text, pos):
    """The texts of every all(...) group enclosing pos."""
    out, p = [], pos
    while True:
        name, op = enclosing(text, p)
        if name is None: return out
        if name == "all": out.append(text[op:close_of(text, op) + 1])
        p = op - len(name) if name else op

OTHER_ARCH = re.compile(r'target_arch\s*=\s*"(?!x86_64")')

def classify(rel, text, m):
    """(decision, reason): decision is 'shared' or 'linux-only'."""
    ls = text.rfind("\n", 0, m.start()) + 1
    le = text.find("\n", m.end())
    line = text[ls:le if le >= 0 else len(text)]
    nxt = text[le + 1:text.find("\n", le + 1)] if le >= 0 else ""
    for pat, needle, why in LINUX_ONLY:
        # The cfg's line or the item it is on (the next line).
        if fnmatch.fnmatch(rel, pat) and (needle in line or needle in nxt):
            return "linux-only", why
    if line.lstrip().startswith(("///", "//!")):
        return "linux-only", "documentation example"
    for g in all_groups(text, m.start()):
        if ('target_env = "gnu"' in g or 'target_env = "uclibc"' in g or 'not(target_env = "musl")' in g) \
                and 'target_env = "musl")' not in g.replace('not(target_env = "musl")', ""):
            return "linux-only", "glibc/uClibc-only (Kellos's libc is musl's)"
        if OTHER_ARCH.search(g):
            return "linux-only", "another architecture (Kellos is x86_64)"
    return "shared", None

def port_text(rel, text, sites):
    out, last = [], 0
    for m in LINUX.finditer(text):
        lineno = text.count("\n", 0, m.start()) + 1
        line = text[text.rfind("\n", 0, m.start()) + 1:text.find("\n", m.end()) if text.find("\n", m.end()) >= 0 else len(text)].strip()
        if 'target_os = "kellos"' in text[m.end():m.end() + 80].split(")")[0]:
            sites.append((rel, lineno, "shared", None, line)); continue      # already ported
        decision, why = classify(rel, text, m)
        sites.append((rel, lineno, decision, why, line))
        if decision != "shared": continue
        name, _ = enclosing(text, m.start())
        out.append(text[last:m.start()])
        if name == "any":
            ls = text.rfind("\n", 0, m.start()) + 1
            indent = text[ls:m.start()]
            if indent.strip() == "" and text[m.end():m.end() + 1] in (",", "\n"):
                out.append(m.group(0) + ",\n" + indent + 'target_os = "kellos"')
            else:
                out.append(m.group(0) + ', target_os = "kellos"')
        else:
            out.append('any(' + m.group(0) + ', target_os = "kellos")')
        last = m.end()
    out.append(text[last:])
    return "".join(out)

def reason_for(rel):
    for pat, why in FILES.items():
        if fnmatch.fnmatch(rel, pat): return pat, why
    return None, None

def write(p, text):
    os.makedirs(os.path.dirname(p), exist_ok=True)
    open(p, "w", encoding="utf-8").write(text)

def replace_once(rel, old, new):
    p = os.path.join(lib, rel)
    t = open(p, encoding="utf-8").read()
    if new in t: return
    if t.count(old) != 1: sys.exit(f"port-std: {rel}: expected exactly one {old!r}")
    write(p, t.replace(old, new))

# 1. cfg sites (every file must have a decision before anything is written)
files = []
for dirpath, dirnames, filenames in os.walk(lib):
    dirnames[:] = sorted(d for d in dirnames if d not in (".git", "target"))
    for f in sorted(filenames):
        if not (f.endswith(".rs") or f == "Cargo.toml"): continue
        p = os.path.join(dirpath, f)
        try: text = open(p, encoding="utf-8").read()
        except UnicodeDecodeError: continue
        if LINUX.search(text): files.append((os.path.relpath(p, lib), p, text))
missing = [rel for rel, _, _ in files if reason_for(rel)[0] is None]
if missing:
    sys.exit("port-std: no decision for these files (add them to FILES):\n  " + "\n  ".join(missing))
sites = []
for rel, p, text in files:
    new = port_text(rel, text, sites)
    if new != text: write(p, new)

# 2. build scripts
for rel, old, new in BUILD:
    replace_once(rel, old, new)

replace_once("std/src/sys/env_consts.rs",
    '#[cfg(target_os = "macos")]\npub mod os {',
    '#[cfg(target_os = "kellos")]\npub mod os {\n    pub const FAMILY: &str = "unix";\n    pub const OS: &str = "kellos";\n'
    '    pub const DLL_PREFIX: &str = "lib";\n    pub const DLL_SUFFIX: &str = ".so";\n    pub const DLL_EXTENSION: &str = "so";\n'
    '    pub const EXE_SUFFIX: &str = "";\n    pub const EXE_EXTENSION: &str = "";\n}\n\n#[cfg(target_os = "macos")]\npub mod os {')

# 3. std::os
osd = os.path.join(lib, "std/src/os")
replace_once("std/src/os/mod.rs",
    '#[cfg(any(target_os = "linux", doc))]\npub mod linux;\n',
    '#[cfg(any(target_os = "linux", doc))]\npub mod linux;\n'
    '// Kellos re-exports the parts of std::os::linux that describe its ABI too (std::os::kellos).\n'
    '#[cfg(all(target_os = "kellos", not(doc)))]\npub(crate) mod linux;\n')
replace_once("std/src/os/mod.rs",
    '#[cfg(target_os = "hurd")]\npub mod hurd;\n',
    '#[cfg(target_os = "hurd")]\npub mod hurd;\n#[cfg(target_os = "kellos")]\npub mod kellos;\n')
replace_once("std/src/os/unix/mod.rs",
    '    #[cfg(target_os = "illumos")]\n    pub use crate::os::illumos::*;\n',
    '    #[cfg(target_os = "illumos")]\n    pub use crate::os::illumos::*;\n'
    '    #[cfg(target_os = "kellos")]\n    pub use crate::os::kellos::*;\n')
for name, body in [("mod.rs", KELLOS_OS), ("fs.rs", KELLOS_FS), ("raw.rs", KELLOS_RAW),
                   ("net.rs", KELLOS_NET), ("process.rs", KELLOS_PROCESS), ("abi.rs", KELLOS_ABI)]:
    write(os.path.join(osd, "kellos", name), body)

# 4. report
shared = [s for s in sites if s[2] == "shared"]
lonly = [s for s in sites if s[2] != "shared"]
r = ["# Where Rust's standard library treats Kellos like Linux",
     "",
     "GENERATED by tools/kellos-toolchain/port-std.py (do not edit): every `target_os = \"linux\"`",
     "cfg in `library/` of Rust " + open(os.path.join(root, "version")).read().split()[0] + ", and whether `target_os = \"kellos\"` shares it.",
     "",
     f"{len(sites)} sites: {len(shared)} shared with Kellos, {len(lonly)} left Linux-only. Line numbers are",
     "those of the unmodified source.",
     "",
     "Kellos ABI version 1 is Linux's x86_64 system call ABI (numbers, arguments, structure",
     "layouts, errno, /proc), numbered by Kellos's own syscall table, and the Kellos libc is",
     "musl with Kellos's numbers; Linux code that depends only on those is shared. Linux-only",
     "are: glibc/uClibc-only code, other architectures, documentation examples, and",
     "`std::os::linux` / `std::env::consts::OS` (Kellos has `std::os::kellos` and `\"kellos\"`).",
     "",
     "Explicit edits besides the cfgs: `std/build.rs` lists kellos among the OSes with a full std;",
     "`std::os::kellos` (fs, raw, net, process re-exported from Linux's; `abi` Kellos-only);",
     "`std::os::linux` compiled privately on Kellos; `std::os::unix`'s platform is `std::os::kellos`.",
     ""]
by_file = {}
for s in sites: by_file.setdefault(s[0], []).append(s)
for rel in sorted(by_file):
    pat, why = reason_for(rel)
    r.append(f"## library/{rel}")
    r.append("")
    r.append(f"Shared because: {why}")
    r.append("")
    for _, ln, d, w, line in by_file[rel]:
        line = line if len(line) <= 110 else line[:107] + "..."
        r.append(f"- line {ln} {'**shared**' if d == 'shared' else 'linux-only (' + w + ')'}: `{line}`")
    r.append("")
write(report_path, "\n".join(r))
print(f"port-std: {len(sites)} sites, {len(shared)} shared, {len(lonly)} Linux-only; report {report_path}")
