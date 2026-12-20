# Software from Debian on Kellos

Kellos runs Debian's glibc programs unchanged. Small ones can go in the ramdisk
(`tools/install-glibc.sh [img] /usr/bin/prog`); bigger ones, and anything you want to
keep across Kellos updates, go on the data partition under `/opt/<name>`
([persistence.md](persistence.md)). Claude Code is one ([claude-code.md](claude-code.md));
git is another. Packaged, they install on Kellos itself with `kpkg install git`
([packages.md](packages.md)); the scripts below do it from Debian instead.

## git

`tools/install-git.sh` copies the host's git (Debian's `git` package: `/usr/bin/git`,
`/usr/lib/git-core`, the templates) and every library it needs onto the data partition.
From Debian, with Kellos not running:

    cd <kellos tree>
    tools/install-git.sh                         # as yourself: glibc + boot image
    sudo tools/install-disk.sh /dev/sda --update # the boot image onto the EFI partition
    sudo tools/install-git.sh --to /dev/sda4     # git onto the data partition

The first two are the same as Claude Code's: if you've just done them for one, skip
them for the other. `--to` refuses a partition that isn't ext2/ext3 labelled
`KELLOS-DATA`, or is mounted. Run it again to update git after Debian updates it.

What it makes:

| on the data partition | what |
|---|---|
| `opt/git/libexec/git-core/` | `/usr/lib/git-core`: `git` itself and its helpers (`git-remote-https`, ...) |
| `opt/git/share/git-core/templates/` | the templates `git init` copies |
| `opt/git/lib/` | the libraries they need that aren't glibc's (curl-gnutls, gnutls, pcre2, zlib, ...) |
| `opt/git/bin/git` | a script that sets `GIT_EXEC_PATH` and `GIT_TEMPLATE_DIR` and runs the real git |
| `usr/local/bin/git` | a link to it, so every PATH finds it |
| `etc/ld.so.conf.d/opt-git.conf`, `etc/ld.so.cache` | how glibc's dynamic linker finds `/opt/git/lib` |
| `etc/ssl/certs/ca-certificates.crt` | Debian's CA certificates, for HTTPS remotes (kept if there is one) |

- **Why a wrapper:** Debian's git has `/usr/lib/git-core` compiled in, and `/usr/lib` on
  Kellos comes from the kernel image, not the data partition. The wrapper also makes
  `less` (BusyBox's) the default pager, as Debian's default `pager` doesn't exist on
  Kellos; your `core.pager`, `GIT_PAGER` or `PAGER` win over it.
- **Why ld.so.cache, not LD_LIBRARY_PATH:** glibc's `ld.so` finds libraries outside its
  default directories through `/etc/ld.so.cache` only (`/etc/ld.so.conf` is read by
  `ldconfig`, which makes the cache). The cache is on the data partition with the
  libraries, so it lasts, and nothing leaks into the environment of programs git runs.
  glibc's own libraries (libc, libm, libresolv, ...) are not in it: they're in the
  ramdisk, found in `ld.so`'s default directories, and always match its version.

Remotes: HTTPS works (`git clone https://...`). SSH remotes use
Kellos's `ssh` ([ssh.md](ssh.md)), with the key in `~/.ssh/id_dropbear`; its warning about
`SendEnv=GIT_PROTOCOL` is harmless. Set your name and email on Kellos as anywhere
(`git config --global user.name ...`); `~/.gitconfig` is on the data partition.

`tests/git.rs` checks it in QEMU: commits, a branch and a merge, status and diff, a
clone of `https://github.com/octocat/Hello-World.git`, and that `git` is found both
from a login shell and from a plain environment (as Claude Code's Bash tool runs it).

## Notes for a package installer

What installing Debian programs onto the data partition takes, learnt from git (kpkg
and its recipes, [packages.md](packages.md), follow these):

- **Libraries:** put them in `/opt/<pkg>/lib` (or one shared directory), list the
  directory in `/etc/ld.so.conf.d/<pkg>.conf`, and regenerate `/etc/ld.so.cache`.
  Debian's `ldconfig` is static (static-pie), so it runs on Kellos itself; on the host,
  `ldconfig -r <root>` builds the cache for a tree without root privileges (`-r` only
  prefixes paths). Don't copy glibc's own libraries (libc, libm, libresolv, libpthread,
  libdl, librt, libutil, libanl, libnss_*, ld-linux): they must match the ramdisk's
  `ld.so` (`tools/install-glibc.sh` puts them there).
- **Compiled-in paths:** Debian packages expect `/usr/lib/...`, `/usr/share/...`,
  `/usr/libexec/...` and `/etc/...`. On Kellos `/etc` is on the data partition (files
  go straight there); `/usr/lib` and `/usr/share` are not, so either use the program's
  environment variables (as for git) or a wrapper, or make Kellos bind a persistent
  directory over them.
- **Debian alternatives:** names like `pager`, `editor`, `x-www-browser` are links
  made by `update-alternatives`; programs fall over without them.
- **CA certificates:** `/etc/ssl/certs/ca-certificates.crt` (the `ca-certificates`
  package's bundle) is where curl/gnutls/openssl look on Debian.
- **DNS:** glibc reads `/etc/resolv.conf` (Kellos links it to `/run/resolv.conf`, set
  by DHCP); without `/etc/nsswitch.conf` glibc's default (`dns` then `files`) works.
- **Kernel ABI:** syscall arguments that are C `int`s (fds, `dirfd`) arrive with an
  undefined high half from glibc; the kernel must use only the low 32 bits (fixed for
  `AT_FDCWD` when git first ran).
