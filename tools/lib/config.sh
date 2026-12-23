# Machine-specific settings, sourced by the build and install scripts:
#   . "$ROOT/tools/lib/config.sh" "$ROOT"
#
# Reads kellos.env (git-ignored; see kellos.env.example) from the tree's root, or from
# the main checkout's when this is a git worktree, then fills in defaults. Variables
# already in the environment win over the file.
#
#   KELLOS_TOOLCHAIN_DIR   tools/build-kellos-toolchain.sh's work directory
#                          (default: ../kellos-toolchain beside the tree)
#   KELLOS_TOOLCHAIN_DIST  the toolchain's .tar.xz files (default: $KELLOS_TOOLCHAIN_DIR/build/dist)
#   KELLOS_GUI             the kellos-gui checkout (default: ../kellos-gui beside the tree)
#   KELLOS_PKG             the kpkg checkout: package manager and recipes (default: ../kpkg)
#   KELLOS_PKG_REPO        package repository: a URL or a directory with a signed index
#                          (default: https://kellos.org/pkg/; tools/fetch-packages.sh)
#   KELLOS_NVIDIA          nv-kernel.o to link the NVIDIA driver in (default: none)
kellos_config() {
  local root="$1" f main saved
  f="$root/kellos.env"
  if [ ! -f "$f" ]; then
    main="$(git -c safe.directory="*" -C "$root" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)"
    [ -n "$main" ] && f="$(dirname "$main")/kellos.env"
  fi
  if [ -f "$f" ]; then
    # The environment wins: remember what is set, read the file, put those back.
    saved="$(declare -p KELLOS_TOOLCHAIN_DIR KELLOS_TOOLCHAIN_DIST KELLOS_GUI KELLOS_PKG KELLOS_PKG_REPO KELLOS_NVIDIA 2>/dev/null || true)"
    . "$f"
    eval "$saved"
  fi
  : "${KELLOS_TOOLCHAIN_DIR:=$(cd "$root/.." && pwd)/kellos-toolchain}"
  : "${KELLOS_TOOLCHAIN_DIST:=$KELLOS_TOOLCHAIN_DIR/build/dist}"
  : "${KELLOS_GUI:=$(cd "$root/.." && pwd)/kellos-gui}"
  : "${KELLOS_PKG:=$(cd "$root/.." && pwd)/kpkg}"
  export KELLOS_TOOLCHAIN_DIR KELLOS_TOOLCHAIN_DIST KELLOS_GUI KELLOS_PKG
  [ -n "${KELLOS_NVIDIA:-}" ] && export KELLOS_NVIDIA
  return 0
}
kellos_config "$1"
