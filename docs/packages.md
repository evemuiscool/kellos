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
| `gcc` | native GCC 14 and binutils (C, C++), with `libstdc++` for the programs it builds | static (Kellos) |
| `firefox` | Debian's Firefox ESR | glibc |
| `git` | Debian's git | glibc |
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
  `pkg/test/hello-native.sh` is a small example built with `kellos-gcc`.
  `pkg/recipes/rust.sh` packages the native Rust toolchain (`kpkg install rust`).
- **Debian's programs** (`runtime: glibc`) find their libraries through
  `/etc/ld.so.cache`. A package lists its library directory in
  `/etc/ld.so.conf.d/<name>.conf`, and kpkg runs `/sbin/ldconfig` (Debian's, static,
  in the ramdisk) after every change. See [software.md](software.md), "Notes for a
  package installer".

kpkg itself is a native Kellos program. `tools/build-kpkg.sh` cross-builds it for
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

## Package format

A package is a zstd-compressed tar archive, `<name>_<version>.kpkg`. Its first entry
is `.kpkg.json`, the manifest:

```json
{
 "name": "git",
 "version": "2.47.3-0+deb13u1",
 "summary": "Distributed version control (Debian's git)",
 "runtime": "glibc",
 "depends": [{"name": "ca-certificates"}],
 "conffiles": []
}
```

The rest are paths relative to `/`. `depends` entries may have `"min": "<version>"`.
`runtime` is `static`, `glibc`, `musl` or `kellos` (see above).
Versions compare as runs of digits (numerically) and of everything else (byte by byte),
so `1.9` < `1.10` and `1.0` < `1.0-1`.

A repository is a directory of packages with `index.json` (the manifests, plus each
file's name, size, SHA-256 and installed size) and `index.json.sig`.

## Making packages

On the build machine (Debian):

    tools/build-kpkg.sh                       kpkg for the ramdisk, and kpkg-repo for the host
    tools/pkg-build.sh --out REPO --key KEY pkg/recipes/*.sh

A recipe (`pkg/recipes/*.sh`) sets `pkg_name`, `pkg_version`, `pkg_summary`,
`pkg_runtime`, `pkg_depends` and `pkg_conffiles`. It defines `build()`, which lays the
files out in the current directory as they go under `/`. `pkg/recipes/git.sh` shows
how a Debian program moves to `/opt/<name>` (see [software.md](software.md)).
`target/kpkg-host/release/kpkg-repo` makes keys (`keygen`), checks packages (`check`)
and indexes and signs a repository (`index REPO KEY`).

Kellos's own repository is signed with the key whose public half is
`pkg/keys/kellos.pub` (built into `/etc/kpkg/keys/kellos.pub`). The secret half is kept
off the source tree, by whoever publishes the packages.

To try kpkg on the build machine, point `--root DIR` (or `KPKG_ROOT`) at a scratch
tree with `etc/kpkg/` in it.

## Tests

`cargo test --test pkg` (tests/pkg.rs) runs kpkg in QEMU on a USB stick's data
partition. It uses test repositories served over HTTPS by the host (tools/runner.sh,
`pkg*`), signed by a test key. The test covers updating, installing, upgrading with an
edited conffile, a native package with its own library (and its refusal without the
Kellos dynamic linker), git with its dependency and libraries, a list changed after
signing, a package changed after signing, and removing. `cargo test --test pkg_rust`
installs the native Rust toolchain package, and builds and runs a cargo project with
it. Afterwards the runner checks the
partition with `e2fsck`. `cargo test` in `pkg/kpkg` (from `/`, with
`--manifest-path`) runs kpkg's own unit tests (versions, path rules, signatures, URLs).
