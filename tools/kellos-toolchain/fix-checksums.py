#!/usr/bin/env python3
"""Refresh .cargo-checksum.json of vendored crates whose files were changed by hand.

    fix-checksums.py <rustc-src-dir>

Cargo checks vendored crates against their .cargo-checksum.json. rewrite-cfgs.py keeps
the files it rewrites in step; this does the same after rust-<version>-kellos.patch
(e.g. the libc crates' Kellos port): every listed file whose hash differs is updated,
and new .rs files are added. The patch itself holds no checksum files.
"""
import hashlib, json, os, sys

vendor = os.path.join(os.path.abspath(sys.argv[1]), "vendor")
fixed = 0
for crate in sorted(os.listdir(vendor)):
    d = os.path.join(vendor, crate)
    ck = os.path.join(d, ".cargo-checksum.json")
    if not os.path.isfile(ck):
        continue
    j = json.load(open(ck))
    files, changed = j.get("files", {}), False
    for dirpath, _, fs in os.walk(d):
        for f in fs:
            p = os.path.join(dirpath, f)
            rel = os.path.relpath(p, d).replace(os.sep, "/")
            if rel == ".cargo-checksum.json" or (rel not in files and not rel.endswith(".rs")):
                continue
            h = hashlib.sha256(open(p, "rb").read()).hexdigest()
            if files.get(rel) != h:
                files[rel], changed = h, True
    if changed:
        json.dump(j, open(ck, "w"))
        fixed += 1
print(f"fix-checksums: {fixed} vendored crates updated")
