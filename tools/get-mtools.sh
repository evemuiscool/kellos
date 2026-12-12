#!/bin/bash
# Put mtools (mcopy, mmd, mdir, mtype...) in target/mtools/bin if it is not installed:
# the FAT tests (tests/fat.rs) fill and check their disk images with it. Needs no root:
# apt-get download + dpkg-deb -x. Prints the directory to add to PATH.
set -e
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if command -v mcopy >/dev/null; then dirname "$(command -v mcopy)"; exit 0; fi
dir="$ROOT/target/mtools"
if [ ! -x "$dir/usr/bin/mtools" ]; then
  tmp="$(mktemp -d)"
  (cd "$tmp" && apt-get download mtools >/dev/null)
  dpkg-deb -x "$tmp"/mtools_*.deb "$dir"
  rm -rf "$tmp"
fi
echo "$dir/usr/bin"
