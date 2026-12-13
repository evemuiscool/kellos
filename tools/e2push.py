#!/usr/bin/env python3
"""Copy a directory tree into an ext2 image with debugfs, replacing what is there.

    python3 tools/e2push.py <image> <staging-dir> [<dest-dir-in-image>]

Directories are created as needed (debugfs's mkdir on an existing directory corrupts
the filesystem, so existing ones are looked up first), files and symlinks already in
the image are removed and written again, and modes come from the staged files.
Everything else in the image is left alone. One debugfs run for the lookups and one
for the writes, so thousands of files take seconds.
"""
import os, stat, subprocess, sys, tempfile

img, src = sys.argv[1], os.path.abspath(sys.argv[2])
dest = sys.argv[3].strip("/") if len(sys.argv) > 3 else ""

def q(s):
    if '"' in s or "\n" in s:
        sys.exit(f"e2push: unsupported file name {s!r}")
    return f'"{s}"'

def debugfs(cmds, write=False):
    with tempfile.NamedTemporaryFile("w", suffix=".cmds", delete=False) as f:
        f.write("\n".join(cmds) + "\n")
        name = f.name
    try:
        args = ["debugfs"] + (["-w"] if write else []) + ["-f", name, img]
        return subprocess.run(args, capture_output=True, text=True, check=True).stdout
    finally:
        os.unlink(name)

dirs, files, links = [], [], []
for top, ds, fs in os.walk(src):
    rel = os.path.relpath(top, src)
    rel = "" if rel == "." else rel
    for d in sorted(ds):
        p = os.path.join(top, d)
        (links if os.path.islink(p) else dirs).append(os.path.join(rel, d))
    for f in sorted(fs):
        p = os.path.join(top, f)
        (links if os.path.islink(p) else files).append(os.path.join(rel, f))
    ds[:] = [d for d in ds if not os.path.islink(os.path.join(top, d))]

def img_path(rel):
    return "/" + "/".join(x for x in (dest, rel) if x)

# What exists: `ls -p` every parent directory (missing ones just print an error).
parents = sorted({os.path.dirname(img_path(r)) for r in dirs + files + links} | {img_path("")})
out = debugfs([f"ls -p {q(p)}" for p in parents])
existing = {}  # path -> mode
cur = None
for line in out.splitlines():
    if line.startswith("debugfs: ls -p "):
        cur = line[len("debugfs: ls -p "):].strip('"')
        continue
    parts = line.split("/")
    if cur is not None and len(parts) >= 7 and parts[0] == "" and parts[2].isdigit():
        name = parts[5]
        if name not in (".", ".."):
            existing[os.path.join(cur, name)] = int(parts[2], 8)

cmds = []
# The destination's own ancestors, then the staged directories (parents first).
want_dirs = []
acc = ""
for c in dest.split("/") if dest else []:
    acc = f"{acc}/{c}"
    want_dirs.append(acc)
want_dirs += [img_path(d) for d in dirs]
for d in want_dirs:
    m = existing.get(d)
    if m is None:
        cmds.append(f"mkdir {q(d)}")
    elif not stat.S_ISDIR(m):
        cmds += [f"rm {q(d)}", f"mkdir {q(d)}"]
for f in files:
    p, host = img_path(f), os.path.join(src, f)
    if p in existing:
        cmds.append(f"rm {q(p)}")
    mode = os.stat(host).st_mode
    cmds += [f"write {q(host)} {q(p)}", f"sif {q(p)} mode 0{stat.S_IFREG | stat.S_IMODE(mode):o}",
             f"sif {q(p)} uid 0", f"sif {q(p)} gid 0"]
for l in links:
    p = img_path(l)
    if p in existing:
        cmds.append(f"rm {q(p)}")
    cmds.append(f"symlink {q(p)} {q(os.readlink(os.path.join(src, l)))}")

debugfs(cmds, write=True)
print(f"e2push: {len(files)} files, {len(links)} symlinks, {len(dirs)} directories -> {img}:{img_path('') or '/'}")
