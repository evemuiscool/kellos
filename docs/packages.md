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

## Where things go

A package named `<name>` may install only into:

| path | what |
|---|---|
| `/opt/<name>/` | its own tree: programs, libraries, data. Replaced whole on upgrade |
| `/usr/local/...` | links to its programs (`/usr/local/bin/git -> /opt/git/bin/git`) |
| `/etc/<name>/`, `/etc/profile.d/`, `/etc/ld.so.conf.d/`, `/etc/ssl/` | configuration |

Anything else in a package (`/etc/passwd`, `/usr/bin`, `..`) is refused, both when
the repository is built and when kpkg installs it. Setuid and setgid bits are dropped,
and nothing is written through a symbolic link.

Programs linked against Debian's glibc find their libraries through `/etc/ld.so.cache`.
A package lists its library directory in `/etc/ld.so.conf.d/<name>.conf`, and kpkg runs
`/sbin/ldconfig` (Debian's, static, in the ramdisk) after every change (see
[software.md](software.md), "Notes for a package installer").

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
`runtime` is `static`, `glibc` (kpkg warns if Kellos has no glibc), `musl` or `kellos`.
Versions compare as runs of digits (numerically) and of everything else (byte by byte),
so `1.9` < `1.10` and `1.0` < `1.0-1`.

A repository is a directory of packages with `index.json` (the manifests, plus each
file's name, size, SHA-256 and installed size) and `index.json.sig`.

## Making packages

On the build machine (Debian):

    tools/build-kpkg.sh                       kpkg for the ramdisk, and kpkg-repo for the host
    tools/pkg-build.sh --out REPO --key KEY pkg/recipes/git.sh pkg/recipes/ca-certificates.sh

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
edited conffile, git with its dependency and libraries, a list changed after signing,
a package changed after signing, and removing. Afterwards the runner checks the
partition with `e2fsck`. `cargo test` in `pkg/kpkg` (from `/`, with
`--manifest-path`) runs kpkg's own unit tests (versions, path rules, signatures, URLs).
