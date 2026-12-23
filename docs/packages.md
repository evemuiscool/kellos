# Packages: kpkg

`kpkg` installs software onto an installed Kellos from signed package repositories,
over the network, with nothing but Kellos itself. Packages go onto the data partition
([persistence.md](persistence.md)), so they last across reboots and Kellos updates.

    kpkg update               fetch the package lists
    kpkg install git          install git and what it needs
    kpkg upgrade              newer versions of everything installed
    kpkg remove git
    kpkg list [-a]            installed (-a: everything available)
    kpkg search TEXT
    kpkg info git
    kpkg files git            what it put on the disk
    kpkg install ./x.kpkg     a package file (unsigned: you vouch for it)
    kpkg clean                delete downloaded packages

Changing anything needs root. `--force` installs over files that belong to another
package (or to none) and removes packages that others need.

## What's in kellos.org/pkg

| package | what | runtime |
|---|---|---|
| `rust` | the native Rust toolchain: rustc, cargo, rustdoc, rustfmt, std for `x86_64-unknown-kellos`, plus rust-src and `x86_64-unknown-none` (for building Kellos on Kellos) | kellos |
| `python` | Python 3.13 and pip: ssl, ctypes, sqlite3, lzma, readline, curses and the rest of the standard library; `pip install` goes to `/usr/local` | kellos |
| `gcc` | native GCC 14 and binutils (C, C++), with `libstdc++` for the programs it builds | static (Kellos) |
| `curl` | curl 8 over OpenSSL, and libcurl for building programs (`pkg-config --static --libs libcurl`) | kellos |
| `make`, `cmake`, `ninja`, `pkgconf` | GNU make, CMake (Kellos is Linux to it), Ninja, pkg-config | kellos |
| `perl` | Perl 5.44 with its XS modules; CPAN installs to `/usr/local` | kellos |
| `autoconf`, `automake`, `libtool`, `m4`, `bison`, `flex`, `patch`, `diffutils` | what `./configure && make` and `autoreconf` need | kellos |
| `vim`, `nano` | text editors (Vim with huge features, `view`, `vimdiff`, `xxd`) | kellos |
| `tmux`, `htop`, `less`, `tree` | terminal multiplexer, process viewer, pager, directory lister | kellos |
| `openssh` | OpenSSH's client: `ssh`, `scp`, `sftp`, `ssh-keygen`, `ssh-agent`; settings in `/etc/openssh` | kellos |
| `rsync` | file copying, locally or over SSH | kellos |
| `zip`, `unzip`, `xz`, `zstd` | archives and compression (zip and unzip with Debian's patches) | kellos |
| `jq`, `sqlite` | JSON filter; the `sqlite3` shell | kellos |
| `ripgrep`, `fd`, `bat`, `eza` | `rg` (with PCRE2), and modern `find`, `cat` and `ls` in Rust | kellos |
| `hyperfine`, `zoxide` | command benchmarks; a `cd` that learns (`eval "$(zoxide init bash)"`) | kellos |
| `firefox` | Debian's Firefox ESR | glibc |
| `git` | Debian's git | glibc |
| `coreutils` | GNU coreutils | kellos |
| `dbus` | the D-Bus daemon and tools (`dbus-run-session`) | kellos |
| `mesa` | OpenGL and Vulkan drawn by the CPU (Debian's Mesa) | glibc |
| `mesa32` | the same for 32-bit programs | glibc |
| `xwayland` | an X server in a GUI window; `xrun PROGRAM` runs an X11 program on one | glibc |
| `steam` | Steam's launcher, and as dependencies everything Steam needs; the first start downloads the client from Valve, and root's runs as the user `steam` | glibc |
| `tar` | GNU tar | kellos |
| `ca-certificates` | Mozilla's certificate authorities (Debian's bundle) | |

The Kellos installer already puts `rust` and `firefox` in `/opt`, not through kpkg. To
have kpkg update them, take them over once with `kpkg install --force rust firefox`.

## Where things go

A package named `<name>` may install only into:

| path | what |
|---|---|
| `/opt/<name>/` | its own tree: programs, libraries, data. Replaced whole on upgrade |
| `/usr/local/...` | links to its programs (`/usr/local/bin/git -> /opt/git/bin/git`) |
| `/etc/<name>/`, `/etc/profile.d/`, `/etc/ld.so.conf.d/`, `/etc/ld-kellos-x86_64.path.d/`, `/etc/ssl/` | configuration |

Anything else in a package (`/etc/passwd`, `/usr/bin`, `..`) is refused, both when
the repository is built and when kpkg installs it. Setuid and setgid bits are dropped,
and nothing is written through a symbolic link.

## Native Kellos programs and Linux ones

A package says what its programs need in its manifest's `runtime`. kpkg refuses to
install it if that C library's dynamic linker isn't there (`--force` installs it
anyway):

| runtime | programs | dynamic linker | where their libraries are found |
|---|---|---|---|
| `kellos` | native Kellos programs, on the Kellos C library ([abi.md](abi.md)) | `/lib/ld-kellos-x86_64.so.1` | `/etc/ld-kellos-x86_64.path.d/<name>.path` |
| `glibc` | Debian's programs | `/lib64/ld-linux-x86-64.so.2` | `/etc/ld.so.conf.d/<name>.conf`, then `ldconfig` |
| `musl` | Linux musl programs | `/lib/ld-musl-x86_64.so.1` | `/usr/local/lib`, or an rpath |
| `static` | anything statically linked | none | |

- **Native programs** (`runtime: kellos`): a package lists its library directories,
  one per line, in `/etc/ld-kellos-x86_64.path.d/<name>.path`. The Kellos dynamic
  linker reads those after `/etc/ld-kellos-x86_64.path`. An rpath of
  `$ORIGIN/../lib` works too, and is what the Rust toolchain uses.
  kpkg's `test/hello-native.sh` is a small example built with `kellos-gcc`, and its
  `recipes/rust.sh` and `recipes/python.sh` package the native Rust toolchain and
  Python.
- **Debian's programs** (`runtime: glibc`) find their libraries through
  `/etc/ld.so.cache`. A package lists its library directory in
  `/etc/ld.so.conf.d/<name>.conf`, and kpkg runs `/sbin/ldconfig` (Debian's, static,
  in the ramdisk) after every change. See [software.md](software.md), "Notes for a
  package installer".

kpkg itself is a native Kellos program. Its source, the recipes for kellos.org/pkg and
the tools that build packages are their own repository,
[evemuiscool/kpkg](https://github.com/evemuiscool/kpkg), checked out beside this tree
(`KELLOS_PKG` in `kellos.env`, default `../kpkg`). `tools/build-kpkg.sh` cross-builds it for
`x86_64-unknown-kellos`, statically linked against the Kellos C library, with the Kellos
toolchain's stage 1 compiler. It does this the way the toolchain builds its own tools:
the crates are vendored, their Linux code is enabled for Kellos by
`tools/kellos-toolchain/rewrite-cfgs.py`, and the `libc` crate is the toolchain's Kellos
port. Without the toolchain, it builds a static Linux (glibc) kpkg instead.

## Safety

- **Signed lists.** Each repository's `index.json` is signed with Ed25519
  (`index.json.sig`). `kpkg update` keeps a list only if a key in `/etc/kpkg/keys/*.pub`
  verifies it. The list holds every package's size and SHA-256, and a download that
  doesn't match is thrown away. A repository can therefore be served over plain
  `http://` too.
- **Power cuts.** Each package is installed as a transaction. Its `/opt/<name>` tree
  is unpacked beside the old one (`/opt/.kpkg-new-<name>`), and every other file
  beside its final place (`<file>.kpkg-new`). They are renamed into place only once the
  whole package has unpacked. A failed install leaves nothing behind. The next kpkg
  finishes or rolls back an interrupted swap of the tree. One kpkg runs at a time
  (`/var/lib/kpkg/lock`).
- **Edited configuration.** A package's conffiles (in its manifest) are treated like
  Kellos's own `/etc` files. If you edited one, an upgrade keeps your version and puts
  the new one beside it as `<file>.kellos-new`, and removing the package keeps it.

## Files

| path | what |
|---|---|
| `/etc/kpkg/repos` | repository URLs, one per line (default `https://kellos.org/pkg/`) |
| `/etc/kpkg/keys/*.pub` | keys lists may be signed with (default `kellos.pub`) |
| `/etc/kpkg/ca/*.pem` | extra certificate authorities for HTTPS (Mozilla's are built in) |
| `/var/lib/kpkg/lists/` | the verified lists |
| `/var/lib/kpkg/installed/<name>.json` | each installed package: version, files, conffile sums |
| `/var/cache/kpkg/` | downloaded packages (`kpkg clean`) |

Source tarballs build on Kellos with `./configure && make`. Kellos's `uname` says
`kellos`, which GNU's `config.guess` doesn't know yet: the gcc package's
`/opt/gcc/share/config.site` (set as `CONFIG_SITE` by `/etc/profile.d/gcc.sh`) tells
configure scripts the build system is `x86_64-pc-linux-musl`, and automake's
`config.guess` knows Kellos for projects set up with `autoreconf -i`.

## Making packages

The package format, recipes, `pkg-build.sh` and signing are documented in kpkg's own
[README](https://github.com/evemuiscool/kpkg#readme). Kellos's own repository is
signed with the key whose public half is `pkg/keys/kellos.pub` here (built into
`/etc/kpkg/keys/kellos.pub`).

## Tests

`cargo test --test pkg` (tests/pkg.rs) runs kpkg in QEMU on a USB stick's data
partition. It uses test repositories served over HTTPS by the host (tools/runner.sh,
`pkg*`), signed by a test key. The test covers updating, installing, upgrading with an
edited conffile, a native package with its own library (and its refusal without the
Kellos dynamic linker), git with its dependency and libraries, a list changed after
signing, a package changed after signing, and removing. `cargo test --test pkg_rust`
installs the native Rust toolchain package, and builds and runs a cargo project with
it. `cargo test --test pkg_python` installs Python, then tries its extension modules
(TLS against the test server, ctypes, SQLite, compression), pip (a wheel into
`/usr/local` and out again) and a venv. `cargo test --test pkg_devtools` installs GCC, curl, make,
CMake, Ninja and pkgconf, then builds C and C++ projects with them (make, CMake with
Ninja and with make, a libcurl program through pkg-config). `cargo test --test
pkg_buildtools` installs Perl and the GNU build tools, builds an XS module, a
bison/flex program and an autotools project with a libtool library, and GNU hello from
its release tarball. `cargo test --test pkg_clitools` installs the everyday tools and uses
each: the full-screen ones in tmux panes, OpenSSH and rsync against Kellos's own SSH
server. `cargo test --test pkg_rusttools` does the same for the Rust ones. `cargo test --test pkg_apps` does GCC and Firefox. Afterwards the runner checks the partition with `e2fsck`. The packages come
from the kpkg checkout's recipes, built with this tree (`KELLOS`). kpkg's own unit
tests (versions, path rules, signatures, URLs) are in its repository.
