#!/usr/bin/env bash
# Test the WiFi stack on the host (no QEMU): tools/wifi-test/run.sh [cargo test arguments]
# Run from / so that the kernel's .cargo/config.toml (its target, build-std) doesn't apply.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$here/../../target/wifi-test}
cd /
exec cargo "+$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$here/../../rust-toolchain.toml")" test --manifest-path "$here/Cargo.toml" "$@"
