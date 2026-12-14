#!/usr/bin/env python3
"""Port a pristine vendored libc crate to Kellos (src/unix/kellos/).

    port-libc.py <libc-crate-dir>

Used once per libc version to make the libc part of rust-1.95.0-kellos.patch (whose
result, not this script, is what the build applies; rewrite-cfgs.py leaves the libc
crates alone). Kept to redo the port on a newer libc, e.g. for the upstream libc PR.

- src/unix/kellos/mod.rs: the Kellos module; for now it compiles linux_like (Linux's
  definitions, musl's on Kellos) inside itself and re-exports it.
- src/unix/mod.rs: target_os = "kellos" dispatches to it.
- Where Kellos shares Linux items outside that module (src/unix/mod.rs, linux_like's own
  OS gates, src/new/), `target_os = "kellos"` is added next to `target_os = "linux"`:
  as a sibling in any(...) lists, else as any(linux, kellos). Gates that are
  glibc/uclibc-only are left alone (Kellos is musl).
"""
import os, re, sys

crate = sys.argv[1]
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

def port(text):
    out, last = [], 0
    for m in LINUX.finditer(text):
        name, nstart, op = enclosing(text, m.start())
        if name == "all":
            group = text[op:close_of(text, op) + 1]
            if (('target_env = "gnu"' in group or 'target_env = "uclibc"' in group)
                    and 'target_env = "musl"' not in group and "not(" not in group):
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

#[path = "../linux_like/mod.rs"]
mod linux_like;

pub use self::linux_like::*;
'''

os.makedirs(os.path.join(crate, "src/unix/kellos"), exist_ok=True)
open(os.path.join(crate, "src/unix/kellos/mod.rs"), "w").write(KELLOS_MOD)

def unix_mod(t):
    # The OS dispatch: Kellos gets its own module, ahead of linux_like.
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
for d, _, fs in os.walk(os.path.join(crate, "src/new")):
    for f in fs:
        rel = os.path.relpath(os.path.join(d, f), crate)
        if f.endswith(".rs") and "/glibc" not in rel:
            edit(rel, port)
