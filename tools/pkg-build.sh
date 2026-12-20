#!/usr/bin/env bash
# Build Kellos packages from recipes, and optionally index and sign the repository
# (docs/packages.md).
#
#   tools/pkg-build.sh --out DIR [--key KEYFILE] RECIPE...
#
# Each RECIPE (pkg/recipes/*.sh) is a bash file that sets pkg_name, pkg_version,
# pkg_summary, and optionally pkg_depends ("name" or "name>=version" words),
# pkg_runtime (static, glibc, musl, kellos) and pkg_conffiles (paths under etc/), and
# defines build(), which fills $STAGE: a tree laid out from / (opt/<name>/...,
# usr/local/..., etc/...). The package becomes DIR/<name>_<version>.kpkg. With --key,
# DIR/index.json and DIR/index.json.sig are then made from every package in DIR
# (target/kpkg-host/release/kpkg-repo index).
set -euo pipefail
umask 022
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
die() { echo "pkg-build: $*" >&2; exit 1; }
out="" key=""
recipes=()
while [ $# -gt 0 ]; do
  case "$1" in
    --out) out="$2"; shift 2 ;;
    --key) key="$2"; shift 2 ;;
    -h|--help) sed -n '2,14p' "$0"; exit 0 ;;
    -*) die "unknown option $1" ;;
    *) recipes+=("$1"); shift ;;
  esac
done
[ -n "$out" ] || die "--out DIR is needed"
command -v zstd >/dev/null || die "needs zstd (apt install zstd)"
mkdir -p "$out"
out="$(cd "$out" && pwd)"

# The host's kpkg-repo (and kpkg, for trying things out with --root).
hostdir="$ROOT/target/kpkg-host"
( cd / && cargo +nightly build -q --release --manifest-path "$ROOT/pkg/kpkg/Cargo.toml" --target-dir "$hostdir" )
repo="$hostdir/release/kpkg-repo"

# Big packages are staged twice over: not in /tmp (often small), beside the build.
export TMPDIR="$ROOT/target/pkg-tmp"
mkdir -p "$TMPDIR"
for r in "${recipes[@]}"; do
  [ -f "$r" ] || die "no recipe $r"
  r="$(cd "$(dirname "$r")" && pwd)/$(basename "$r")"
  tmp="$(mktemp -d)"
  (
    set -euo pipefail
    STAGE="$tmp/stage"; mkdir "$STAGE"
    export STAGE ROOT
    pkg_name="" pkg_version="" pkg_summary="" pkg_runtime="" pkg_depends="" pkg_conffiles=""
    # shellcheck disable=SC1090
    . "$r"
    [ -n "$pkg_name" ] && [ -n "$pkg_version" ] || die "$r: pkg_name and pkg_version are needed"
    ( cd "$STAGE" && build )
    python3 - "$STAGE/.kpkg.json" "$pkg_name" "$pkg_version" "$pkg_summary" "$pkg_runtime" "$pkg_depends" "$pkg_conffiles" <<'PY'
import json, re, sys
path, name, version, summary, runtime, depends, conffiles = sys.argv[1:]
deps = []
for d in depends.split():
    m = re.fullmatch(r"([a-z0-9][a-z0-9+.-]*)(?:>=(\S+))?", d)
    if not m: sys.exit(f"pkg-build: bad dependency {d!r}")
    deps.append({"name": m[1], **({"min": m[2]} if m[2] else {})})
m = {"name": name, "version": version, "summary": summary, "runtime": runtime or "static"}
if deps: m["depends"] = deps
if conffiles.split(): m["conffiles"] = conffiles.split()
open(path, "w").write(json.dumps(m, indent=1) + "\n")
PY
    for c in $pkg_conffiles; do [ -f "$STAGE/$c" ] || die "$r: conffile $c is not in the package"; done
    file="$out/${pkg_name}_${pkg_version}.kpkg"
    # The manifest first, then everything else in a stable order; owned by root.
    ( cd "$STAGE" && { echo .kpkg.json; find . -mindepth 1 ! -path ./.kpkg.json | sed 's|^\./||' | LC_ALL=C sort; } |
        tar --create --no-recursion --format=gnu --owner=0 --group=0 --numeric-owner --mtime=@0 -T - ) |
      zstd -q -19 -T0 > "$file.tmp"
    mv "$file.tmp" "$file"
    "$repo" check "$file"
  ) || { rm -rf "$tmp"; die "$r failed"; }
  rm -rf "$tmp"
done
[ -z "$key" ] || "$repo" index "$out" "$key"
