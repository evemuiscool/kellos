#!/usr/bin/env python3
"""Give target_os = "kellos" everything target_os = "linux" gets, in a Rust source tree.

    python3 rewrite-cfgs.py <rustc-src-dir>

Kellos has the Linux system call ABI and musl, so std, the libc crate, and every crate
rustc and cargo depend on can use their Linux code for it. Rather than port each one by
hand, every cfg predicate `target_os = "linux"` in .rs files and Cargo.toml becomes
`any(target_os = "linux", target_os = "kellos")` (which also turns `not(target_os =
"linux")` into its exact counterpart), and build scripts that compare
CARGO_CFG_TARGET_OS with "linux" are handled by rewrite_build_scripts below. Vendored
crates get their .cargo-checksum.json updated, so cargo still verifies them.

Not rewritten, but ported with explicit cfgs (in rust-<version>-kellos.patch):
- the standard library, library/ (port-std.py; std-kellos-cfgs.md lists every site);
- the libc crates (src/unix/kellos/, port-libc.py).

Crates that make raw system calls with Linux's numbers get explicit fixes here, so a
Kellos program's system calls all go through the Kellos libc (whose numbers come from
Kellos's syscall table), never with Linux numbers of their own (RAW_SYSCALL_FIXES):
- rustix: its libc backend on Kellos, never linux_raw (inline asm `syscall` with
  linux-raw-sys's __NR_* numbers). Its Cargo.toml dependency cfgs are rewritten only
  where they name the Linux kernel's types (linux-raw-sys's structures and constants
  for the libc backend), not where they pick the linux_raw backend.

Idempotent: text already rewritten is left alone.
"""
import hashlib, json, os, re, sys

root = os.path.abspath(sys.argv[1])
# library/ is ported explicitly (port-std.py), not rewritten.
DIRS = ["compiler", "src/tools/cargo", "src/tools/rustc-perf", "src/bootstrap", "vendor",
        "src/tools/rust-installer", "src/tools/remote-test-server", "src/tools/rustfmt", "src/tools/rust-analyzer",
        "src/tools/clippy", "src/tools/miri", "src/librustdoc", "src/tools/rustdoc", "src/tools/lld-wrapper",
        "src/tools/llvm-bitcode-linker", "src/tools/rustc-perf-wrapper"]

LINUX = re.compile(r'(?<![\w"])target_os\s*=\s*"linux"')
DONE = 'any(target_os = "linux", target_os = "kellos")'
# Build scripts: `target_os == "linux"`, `os == "linux"` after reading CARGO_CFG_TARGET_OS.
# These are fixed per file (see BUILD_SCRIPT_FIXES), since the shapes vary.

def rewrite(text):
    out, i = [], 0
    for m in LINUX.finditer(text):
        # Already rewritten (the "linux" half of our own any(...)).
        if text[max(0, m.start() - 4):m.start()] == "any(" and text[m.end():m.end() + 25].startswith(', target_os = "kellos")'):
            continue
        out.append(text[i:m.start()])
        out.append(DONE)
        i = m.end()
    out.append(text[i:])
    return "".join(out)

# Build scripts read the target OS from CARGO_CFG_TARGET_OS and compare strings in all
# sorts of ways; mapping "kellos" to "linux" where it is read covers them all.
ENV_READS = [
    (re.compile(r'((?:std::)?(?:env::)?var\(\s*"CARGO_CFG_TARGET_OS"\s*\))(?!\.map\(\|s\| if s == "kellos")'),
     r'\1.map(|s| if s == "kellos" { String::from("linux") } else { s })'),
    (re.compile(r'((?:std::)?env::var_os\(\s*"CARGO_CFG_TARGET_OS"\s*\))(?!\.map\(\|s\| if s == "kellos")'),
     r'\1.map(|s| if s == "kellos" { std::ffi::OsString::from("linux") } else { s })'),
    # cc: `let os = cargo_env("CARGO_CFG_TARGET_OS", ...)?;`  cmake: `let os = getenv_unwrap(...);`
    (re.compile(r'(let os = (?:cargo_env\("CARGO_CFG_TARGET_OS", ft\.map\(\|t\| t\.os\)\)\?|getenv_unwrap\("CARGO_CFG_TARGET_OS"\));)(?!\s*let os = if)'),
     r'\1 let os = if &*os == "kellos" { "linux".into() } else { os };'),
    # cargo's build-rs crate: `to_string(var_or_panic("CARGO_CFG_TARGET_OS"))`
    (re.compile(r'to_string\(var_or_panic\("CARGO_CFG_TARGET_OS"\)\)(?!\.replace)'),
     r'to_string(var_or_panic("CARGO_CFG_TARGET_OS")).replace("kellos", "linux")'),
]

def rewrite_env(text):
    for pat, rep in ENV_READS:
        text = pat.sub(rep, text)
    return text

# Crates that know targets by their full triple: (vendored crate name prefix, file, old, new).
# Each `old` must be in every version of the crate; `new` must contain "kellos" (that is
# how a re-run sees the fix is already in).
TRIPLE_FIXES = [
    # OpenSSL (cargo's, built from source): configure as Linux, with musl's workarounds.
    ("openssl-src-", "src/lib.rs", '"x86_64-unknown-linux-musl" => "linux-x86_64",',
     '"x86_64-unknown-linux-musl" => "linux-x86_64",\n            "x86_64-unknown-kellos" => "linux-x86_64",'),
    ("openssl-src-", "src/lib.rs", 'if target.contains("musl") {',
     'if target.contains("musl") || target.contains("kellos") {'),
]

# Raw system calls (see the top): (vendored crate name prefix, file, old, new), like
# TRIPLE_FIXES. `new` must contain "kellos".
RAW_SYSCALL_FIXES = [
    # rustix: the libc backend for Kellos (build.rs reads the target OS as "linux",
    # which gives it the linux_kernel cfg, Kellos having the Linux kernel's types; the
    # backend is picked from the triple instead).
    ("rustix-", "build.rs", "    let libc = feature_use_libc\n        || cfg_use_libc\n",
     "    let libc = feature_use_libc\n        || cfg_use_libc\n"
     "        // Kellos: system calls go through the Kellos libc (its own numbers), never linux_raw.\n"
     "        || var(\"TARGET\").map_or(false, |t| t.ends_with(\"-kellos\"))\n"),
]

# Vendored crates that use std::os::linux, which is Linux's alone (Kellos programs have
# std::os::kellos): (crate name prefix, file, old, new).
STD_OS_FIXES = [
    ("gix-discover-", "src/upwards/util.rs", "    use std::os::linux::fs::MetadataExt;\n",
     "    #[cfg(target_os = \"kellos\")]\n    use std::os::kellos::fs::MetadataExt;\n"
     "    #[cfg(not(target_os = \"kellos\"))]\n    use std::os::linux::fs::MetadataExt;\n"),
]

# Crates whose Cargo.toml is rewritten only in any(...) lists without a target_arch
# (the libc backend's linux-raw-sys types dependency, rustix 0.38's once_cell), never
# inside all(...) (the linux_raw backend's dependencies, `not(all(target_os = "linux",
# <arch>))` in the libc backend's): rustix stays off linux_raw for Kellos.
LIBC_BACKEND_MANIFESTS = ["rustix-"]

def enclosing_call(text, pos):
    depth, i = 0, pos - 1
    while i >= 0:
        c = text[i]
        if c == ")": depth += 1
        elif c == "(":
            if depth == 0:
                j = i
                while j > 0 and (text[j - 1].isalnum() or text[j - 1] == "_"): j -= 1
                end, d = i, 0
                for k in range(i, len(text)):
                    if text[k] == "(": d += 1
                    elif text[k] == ")":
                        d -= 1
                        if d == 0: end = k; break
                return text[j:i], text[i:end + 1]
            depth -= 1
        i -= 1
    return None, ""

def rewrite_any_only(text):
    out, i = [], 0
    for m in LINUX.finditer(text):
        name, group = enclosing_call(text, m.start())
        if name != "any" or "target_arch" in group or 'target_os = "kellos"' in group:
            continue
        out.append(text[i:m.start()])
        out.append(m.group(0) + ', target_os = "kellos"')
        i = m.end()
    out.append(text[i:])
    return "".join(out)

changed = {}
for prefix, rel, old, new in TRIPLE_FIXES + RAW_SYSCALL_FIXES + STD_OS_FIXES:
    vdir = os.path.join(root, "vendor")
    for crate in sorted(os.listdir(vdir)) if os.path.isdir(vdir) else []:
        if not crate.startswith(prefix):
            continue
        p = os.path.join(vdir, crate, rel)
        text = open(p, encoding="utf-8").read()
        if new in text:
            continue
        if old not in text:
            sys.exit(f"rewrite-cfgs: {old!r} not in {p}")
        open(p, "w", encoding="utf-8").write(text.replace(old, new))
        changed[p] = True

for d in DIRS:
    top = os.path.join(root, d)
    if not os.path.isdir(top):
        continue
    for dirpath, dirnames, filenames in os.walk(top):
        # Skip VCS data and build output (bootstrap's build/ at the top), not source dirs
        # that happen to be called target/ or build/ (cc's src/target, openssl-sys's build/).
        dirnames[:] = [x for x in dirnames if x != ".git" and not (dirpath == root and x in ("build", "target"))
                       and not (os.path.basename(dirpath) == "vendor" and x.startswith("libc-"))]
        for f in filenames:
            if not (f.endswith(".rs") or f == "Cargo.toml"):
                continue
            p = os.path.join(dirpath, f)
            try:
                text = open(p, encoding="utf-8").read()
            except (UnicodeDecodeError, OSError):
                continue
            if 'target_os' not in text and 'CARGO_CFG_TARGET_OS' not in text:
                continue
            crate = os.path.relpath(p, root).split(os.sep)
            if f == "Cargo.toml" and crate[0] == "vendor" and len(crate) == 3 and \
                    any(crate[1].startswith(c) for c in LIBC_BACKEND_MANIFESTS):
                new = rewrite_any_only(text)
            else:
                new = rewrite(text)
            if f.endswith(".rs") and "/tests/" not in p:
                new = rewrite_env(new)
            if new != text:
                open(p, "w", encoding="utf-8").write(new)
                changed[p] = True

# Vendored crates: refresh the checksums of the files we changed.
vendor = os.path.join(root, "vendor")
crates = {}
for p in changed:
    if p.startswith(vendor + os.sep):
        crate = p[len(vendor) + 1:].split(os.sep)[0]
        crates.setdefault(crate, []).append(p)
for crate, files in crates.items():
    ck = os.path.join(vendor, crate, ".cargo-checksum.json")
    if not os.path.exists(ck):
        continue
    j = json.load(open(ck))
    for p in files:
        rel = os.path.relpath(p, os.path.join(vendor, crate)).replace(os.sep, "/")
        if rel in j.get("files", {}):
            j["files"][rel] = hashlib.sha256(open(p, "rb").read()).hexdigest()
    json.dump(j, open(ck, "w"))

print(f"rewrite-cfgs: {len(changed)} files changed ({len(crates)} vendored crates)")
