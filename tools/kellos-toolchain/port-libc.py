#!/usr/bin/env python3
"""Port a pristine vendored libc crate to Kellos (src/unix/kellos/).

    port-libc.py <libc-crate-dir> <kellos src/abi/kellos.tbl>

Used once per libc version to make the libc part of rust-1.95.0-kellos.patch (whose
result, not this script, is what the build applies; rewrite-cfgs.py leaves the libc
crates alone). Kept to redo the port on a newer libc, e.g. for the upstream libc PR.

- src/unix/kellos/mod.rs: the Kellos module; it compiles linux_like (Linux's
  definitions, musl's on Kellos) inside itself and re-exports it, and defines what is
  Kellos's own, which takes precedence over that glob: the Kellos-only interfaces
  (kellos_abi_info) and the system call numbers that are not Linux's (SYS_*, generated
  from the Kellos syscall table; numbers Kellos shares with Linux x86_64 come from
  linux_like, so that there is one copy of each and no dead code).
- src/unix/mod.rs: target_os = "kellos" dispatches to it.
- Where Kellos shares Linux items outside that module (src/unix/mod.rs, linux_like's own
  OS gates, src/new/, src/types.rs and src/macros.rs), `target_os = "kellos"` is added next to `target_os = "linux"`:
  as a sibling in any(...) lists, else as any(linux, kellos). Gates that are
  glibc/uclibc-only are left alone (Kellos is musl).
"""
import os, re, sys

crate, tbl = sys.argv[1], sys.argv[2]
LINUX = re.compile(r'target_os\s*=\s*"linux"')

def enclosing(text, pos):
    """(name, start of name, index of '(') of the innermost call enclosing pos."""
    depth = 0
    i = pos - 1
    while i >= 0:
        c = text[i]
        if c == ")": depth += 1
        elif c == "(":
            if depth == 0:
                j = i
                while j > 0 and (text[j - 1].isalnum() or text[j - 1] == "_"): j -= 1
                return text[j:i], j, i
            depth -= 1
        i -= 1
    return None, None, None

def close_of(text, open_idx):
    depth = 0
    for k in range(open_idx, len(text)):
        if text[k] == "(": depth += 1
        elif text[k] == ")":
            depth -= 1
            if depth == 0: return k
    raise ValueError

def strip_not(group):
    """group without its not(...) parts: what it requires, not what it excludes."""
    while (i := group.find("not(")) >= 0:
        group = group[:i] + group[close_of(group, i + 3) + 1:]
    return group

def port(text):
    out, last = [], 0
    for m in LINUX.finditer(text):
        name, nstart, op = enclosing(text, m.start())
        if name == "all":
            group = strip_not(text[op:close_of(text, op) + 1])
            if (('target_env = "gnu"' in group or 'target_env = "uclibc"' in group)
                    and 'target_env = "musl"' not in group):
                continue                      # glibc/uClibc-only: not Kellos
        if 'target_os = "kellos"' in text[m.end():m.end() + 80].split(")")[0]:
            continue                          # already there
        out.append(text[last:m.start()])
        if name == "any":
            # A sibling, on its own line if the list is one item per line.
            line_start = text.rfind("\n", 0, m.start()) + 1
            indent = text[line_start:m.start()]
            if indent.strip() == "" and text[m.end():m.end() + 1] == ",":
                out.append(m.group(0) + ",\n" + indent + 'target_os = "kellos"')
            elif indent.strip() == "" and text[m.end():m.end() + 1] == "\n":
                out.append(m.group(0) + ",\n" + indent + 'target_os = "kellos"')
            else:
                out.append(m.group(0) + ', target_os = "kellos"')
        else:
            out.append('any(' + m.group(0) + ', target_os = "kellos")')
        last = m.end()
    out.append(text[last:])
    return "".join(out)

def edit(rel, fn):
    p = os.path.join(crate, rel)
    t = open(p).read()
    n = fn(t)
    if n != t:
        open(p, "w").write(n)
        print("ported", rel)

KELLOS_MOD = '''//! Kellos (`target_os = "kellos"`, e.g. `x86_64-unknown-kellos`).
//!
//! Kellos is an x86_64 kernel whose native system call ABI is, in its version 1,
//! the Linux x86_64 one, and whose C library is a musl fork (the Kellos libc): the
//! C types, constants and functions programs use are Linux's with musl's userland
//! ABI. So for now this module compiles the `linux_like` definitions inside itself
//! and re-exports them (`target_env = "musl"`). Kellos-specific definitions go here,
//! next to that re-export (local items take precedence over the glob), as the Kellos
//! ABI diverges from Linux's.

use crate::prelude::*;

// The Kellos ABI (Kellos's docs/abi.md): kellos_abi_info(2), a Kellos-only system
// call, and its structure, as the Kellos libc's <kellos/abi.h> declares them.
s! {
    pub struct kellos_abi_info {
        pub size: u32,
        pub abi_version: u32,
        pub abi_min: u32,
        pub abi_max: u32,
        pub personality: u32,
        pub cpus: u32,
        pub features: u64,
        pub release: [c_char; 32],
        pub build_id: [c_char; 64],
    }
}

pub const KELLOS_PERSONALITY_LINUX: u32 = 0;
pub const KELLOS_PERSONALITY_KELLOS: u32 = 1;
pub const KELLOS_FEATURE_LINUX_ABI: u64 = 1 << 0;
pub const KELLOS_FEATURE_FRAMEBUFFER: u64 = 1 << 1;
pub const KELLOS_FEATURE_NVIDIA_GPU: u64 = 1 << 2;
pub const KELLOS_FEATURE_IOMMU: u64 = 1 << 3;
pub const KELLOS_FEATURE_SOUND: u64 = 1 << 4;
pub const KELLOS_FEATURE_SWAP: u64 = 1 << 5;
pub const KELLOS_FEATURE_COMPAT32: u64 = 1 << 6;

// Kellos system call numbers: GENERATED from the Kellos syscall table
// (src/abi/kellos.tbl) by port-libc.py, which emits only the numbers that are not
// Linux's: the Kellos-only calls (1024 and up). Every number below 1024 is the Linux
// x86_64 one for the same call, so those SYS_* come from linux_like; Linux calls Kellos
// lacks give ENOSYS. If Kellos ever gives a shared call another number, it is defined
// here and the linux_like one is gated off for Kellos.
'''

LINUX_SYSCALLS = "src/unix/linux_like/linux/musl/b64/x86_64/mod.rs"

def syscalls(path):
    linux = dict(re.findall(r"pub const (SYS_\w+): c_long = (\d+);",
                            open(os.path.join(crate, LINUX_SYSCALLS)).read()))
    out = []
    for line in open(path):
        f = line.split("#", 1)[0].split()
        if len(f) == 3:
            name = "SYS_" + f[1]
            if linux.get(name) == f[0]:
                continue                      # Linux's number: from linux_like
            assert name not in linux, f"{name} renumbered: gate linux_like's off for Kellos"
            out.append(f"pub const {name}: c_long = {f[0]};")
    return "\n".join(out) + "\n"

KELLOS_MOD += syscalls(tbl) + '''
extern "C" {
    pub fn kellos_abi_info(buf: *mut kellos_abi_info, len: size_t) -> c_int;
}

#[path = "../linux_like/mod.rs"]
mod linux_like;

pub use self::linux_like::*;
'''

os.makedirs(os.path.join(crate, "src/unix/kellos"), exist_ok=True)
open(os.path.join(crate, "src/unix/kellos/mod.rs"), "w").write(KELLOS_MOD)

def unix_mod(t):
    # The OS dispatch: Kellos gets its own module, ahead of linux_like.
    if 'mod kellos;' in t:
        return t                              # already ported
    m = re.search(r'\n(\s*)\} else if #\[cfg\(any\(\s*target_os = "linux",\s*target_os = "l4re",\s*target_os = "android",\s*target_os = "emscripten"\s*\)\)\] \{\n', t)
    assert m, "linux_like dispatch not found"
    ind = m.group(1)
    branch = (f'\n{ind}}} else if #[cfg(target_os = "kellos")] {{\n'
              f'{ind}    mod kellos;\n{ind}    pub use self::kellos::*;')
    head, tail = t[:m.start()], t[m.start():]
    i = tail.index("{\n") + 2                 # the linux_like branch itself stays as it was
    return port(head) + branch + tail[:i] + port(tail[i:])

edit("src/unix/mod.rs", unix_mod)
edit("src/unix/linux_like/mod.rs", port)
for f in ("src/types.rs", "src/macros.rs"):   # the Ioctl helpers (libc 1.0)
    if os.path.exists(os.path.join(crate, f)):
        edit(f, port)
for d, _, fs in os.walk(os.path.join(crate, "src/new")):
    for f in fs:
        rel = os.path.relpath(os.path.join(d, f), crate)
        if f.endswith(".rs") and "/glibc" not in rel and "/uclibc" not in rel:
            edit(rel, port)
