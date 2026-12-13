#!/usr/bin/env python3
"""Generate the Kellos libc's arch/x86_64/bits/syscall.h.in from the Kellos syscall table.

    gen-syscalls.py <src/abi/kellos.tbl> <upstream musl arch/x86_64/bits/syscall.h.in>

Writes the header to stdout: `#define __NR_<name> <kellos number>` for every call in
the table (musl's build adds the SYS_* aliases), plus __KELLOS_SYSCALL_ABI, which the
Kellos libc's syscall_arch.h insists on.

The upstream musl header is the Linux list. It is used as a check: every system call
musl knows must be in the Kellos table (a C library that lost calls would fail to build
or, worse, silently lose features), and while a call's Kellos number equals its Linux
one its handler must be the Linux handler of the same name.
"""
import re, sys

def read_tbl(path):
    calls = []
    for ln, line in enumerate(open(path), 1):
        line = line.split("#", 1)[0].split()
        if not line:
            continue
        if len(line) != 3 or not line[0].isdigit() or not line[2].isdigit():
            sys.exit(f"{path}:{ln}: want '<number> <name> <handler>'")
        calls.append((int(line[0]), line[1], int(line[2])))
    return calls

def main():
    tbl, upstream = sys.argv[1], sys.argv[2]
    calls = read_tbl(tbl)
    linux = {m.group(1): int(m.group(2))
             for m in re.finditer(r"^#define __NR_(\w+)\s+(\d+)", open(upstream).read(), re.M)}
    names, nums = {}, {}
    for nr, name, handler in calls:
        if name in names: sys.exit(f"gen-syscalls: {name} listed twice")
        if nr in nums: sys.exit(f"gen-syscalls: number {nr} used by {nums[nr]} and {name}")
        names[name], nums[nr] = nr, name
        if nr == linux.get(name) and handler != nr:
            sys.exit(f"gen-syscalls: {name} keeps its Linux number {nr} but has handler {handler}")
    missing = sorted(set(linux) - set(names))
    if missing:
        sys.exit("gen-syscalls: musl system calls missing from the Kellos table: " + " ".join(missing))

    out = ["/* Kellos system call numbers. GENERATED from the Kellos kernel's syscall table",
           " * (src/abi/kellos.tbl) by tools/kellos-libc/gen-syscalls.py: edit the table, not this.",
           " * musl's build turns this into <bits/syscall.h> (adding SYS_* aliases). */",
           "#define __KELLOS_SYSCALL_ABI 1", ""]
    width = max(len(n) for n in names) + 8
    for nr, name, _ in sorted(calls):
        out.append(f"#define __NR_{name}".ljust(width) + f" {nr}")
    print("\n".join(out))

main()
