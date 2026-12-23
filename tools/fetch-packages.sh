#!/usr/bin/env bash
# Fetch kpkg packages, with everything they depend on, for tools/install-packages.sh to
# put on a data partition without a network:
#
#   tools/fetch-packages.sh DIR [PACKAGE...]        (default: KELLOS_PACKAGES, steam)
#
# DIR gets the .kpkg files, checked against the repository's signed list with
# pkg/keys/kellos.pub, and the host's build of kpkg. Files already there and still
# current are not downloaded again.
#
# KELLOS_PKG_REPO (kellos.env) is the repository: a URL, or a directory with a signed
# index (kpkg's tools/pkg-build.sh --key). Default https://kellos.org/pkg/.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/tools/lib/config.sh" "$ROOT"
die() { echo "fetch-packages: $*" >&2; exit 1; }
dir="${1:?usage: fetch-packages.sh DIR [PACKAGE...]}"; shift
[ $# -gt 0 ] || read -r -a words <<< "${KELLOS_PACKAGES:-steam}"
[ $# -gt 0 ] || set -- "${words[@]}"
[ -f "$KELLOS_PKG/kpkg/Cargo.toml" ] || die "no kpkg checkout at $KELLOS_PKG (KELLOS_PKG)"
mkdir -p "$dir"; dir="$(cd "$dir" && pwd)"
( cd / && cargo +nightly build -q --release --manifest-path "$KELLOS_PKG/kpkg/Cargo.toml" --target-dir "$KELLOS_PKG/target/kpkg-host" )
install -m 755 "$KELLOS_PKG/target/kpkg-host/release/kpkg" "$dir/kpkg"

# kpkg itself resolves, downloads and checks them, into a root that is then dropped.
tmp="$(mktemp -d "$dir/.fetch.XXXXXX")" server=""
trap '[ -z "$server" ] || kill "$server" 2>/dev/null; rm -rf "$tmp"' EXIT
repo="${KELLOS_PKG_REPO:-https://kellos.org/pkg/}"
if [ -d "$repo" ]; then
  python3 -I -u -m http.server --bind 127.0.0.1 --directory "$repo" 0 > "$tmp/server" 2>/dev/null &
  server=$!
  port=""
  for _ in $(seq 50); do
    port="$(sed -n 's/.* port \([0-9]*\) .*/\1/p' "$tmp/server")"; [ -z "$port" ] || break; sleep 0.1
  done
  [ -n "$port" ] || die "can't serve $repo"
  repo="http://127.0.0.1:$port/"
fi
r="$tmp/root"
mkdir -p "$r/etc/kpkg/keys" "$r/var/cache/kpkg"
echo "$repo" > "$r/etc/kpkg/repos"
cp "$ROOT/pkg/keys/kellos.pub" "$r/etc/kpkg/keys/"
shopt -s nullglob
old=("$dir"/*.kpkg)
[ ${#old[@]} -eq 0 ] || ln "${old[@]}" "$r/var/cache/kpkg/"
"$dir/kpkg" --root "$r" update > "$tmp/log" 2>&1 && "$dir/kpkg" --root "$r" install "$@" >> "$tmp/log" 2>&1 \
  || { cat "$tmp/log" >&2; die "can't get $* from ${KELLOS_PKG_REPO:-$repo}"; }
# Exactly the ones installed just now.
keep=()
for m in "$r"/var/lib/kpkg/installed/*.json; do
  keep+=("$(python3 -I -c 'import json,sys; m=json.load(open(sys.argv[1])); m=m.get("manifest",m); print(m["name"]+"_"+m["version"]+".kpkg")' "$m")")
done
for f in "${keep[@]}"; do [ -f "$r/var/cache/kpkg/$f" ] || die "kpkg left no $f"; done
rm -f "${old[@]}"
for f in "${keep[@]}"; do mv "$r/var/cache/kpkg/$f" "$dir/$f"; done
echo "packages: ${keep[*]%.kpkg} in $dir"
