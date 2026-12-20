# Persistent storage

Kellos runs from RAM: `/bin`, `/usr/bin`, `/lib`, `/usr/lib` and the default `/etc`
are built into the kernel image, so they are replaced, never patched, by each update.
What you make and install lives on the **data partition** instead, holding ext2 or
ext3 (4 KiB blocks; no `metadata_csum`, `64bit`, `extents` or `flex_bg`):

- on a GPT disk (a USB stick, or an internal disk): a partition named `KELLOS-DATA`
  with the Kellos data type GUID (`326B31F5-4C58-4EE9-806B-4EBBC6B98DDC`).
  `tools/flashusb.sh` puts one on the boot stick.
- on an MBR disk (an internal disk whose MBR another OS boots from, like Debian's
  GRUB in legacy BIOS mode): a primary or logical partition of type `0x7F`, whose
  ext2/ext3 volume label is exactly `KELLOS-DATA`. See "Installing next to another OS".

These are the only partitions Kellos writes on real hardware (`src/block.rs`): every
other sector of the disk (the MBR, the partition table, the other OS's partitions,
swap, the EFI system partition) stays read-only, in the block layer and again in the
disk drivers.

At boot the kernel (`src/persist.rs`) mounts it at `/data` and binds these
directories of it over the ones in RAM:

| on the partition | appears at   | for |
|------------------|--------------|-----|
| `root`           | `/root`      | the home directory |
| `home`           | `/home`      | other users' homes |
| `usr/local`      | `/usr/local` | installed software: `bin`, `sbin`, `lib`, `include`, `share`, `src` |
| `opt`            | `/opt`       | self-contained packages, `/opt/<name>` |
| `var`            | `/var`       | `lib`, `log`, `cache`, `tmp` |
| `etc`            | `/etc`       | configuration (below) |

`/data/README` says the same on the partition. Without a data partition nothing is
bound: those directories are empty RAM directories, as before.

## First boot

A partition without `/.kellos-layout` is laid out: the directories above are made and
the marker written. If it already holds files at its top level (a stick made before
this layout, when the whole partition was `/root`), they are moved into `root/`
first, so your home directory carries over.

## /etc

`/data/etc` is a real directory, so anything you create or edit there is kept. The
kernel's own default files are kept up to date in it the way Debian handles package
configuration files:

- a default you never changed is replaced by the new kernel's version;
- one you edited is kept, and the new version is written beside it as
  `<name>.kellos-new`;
- a missing default is put back (delete a file to get the default again);
- `/etc/.kellos-defaults/` holds the defaults last installed, which is how "never
  changed" is told apart.

`/etc/resolv.conf` is a symlink to `/run/resolv.conf` (generated from DHCP) and
`/etc/mtab` one to `/proc/mounts`.

Why this, and not an overlay or copying `/etc` back at shutdown: Kellos has no union
filesystem, and a copy-back loses everything written since the last clean shutdown
(bare metal is usually just switched off). A bind mount writes edits to the disk as
they happen, and the default-tracking above still lets updates change `/etc`.

## Installing software

The easy way is `kpkg install <name>` ([packages.md](packages.md)), which follows the
layout below. By hand:

- **One program**: put it in `/usr/local/bin` (on everyone's `PATH`, before
  `/bin` and `/usr/bin`, so it can override a built-in one).
- **Shared libraries**: `/usr/local/lib` is searched by both dynamic linkers (musl's
  `/lib/ld-musl-x86_64.so.1` and the Kellos libc's `/lib/ld-kellos-x86_64.so.1`). For
  another directory, add a line to `/etc/ld-musl-x86_64.path` or
  `/etc/ld-kellos-x86_64.path`, or, for native Kellos programs, a file of your own
  in `/etc/ld-kellos-x86_64.path.d/` (`<name>.path`, one directory per line).
- **A toolchain or package with its own tree**: unpack it to `/opt/<name>`; login
  shells put every `/opt/*/bin` on `PATH`. Environment it needs goes in
  `/etc/profile.d/<name>.sh`, which login shells read.

The native toolchains follow this:

| toolchain | install to | profile |
|-----------|------------|---------|
| Rust (`rustc`, `cargo`, `x86_64-unknown-kellos`) | `/opt/rust` | `/etc/profile.d/rust.sh`: `export CARGO_HOME=/root/.cargo` and `PATH=$CARGO_HOME/bin:$PATH` |
| GCC + binutils (on the Kellos libc) | `/opt/gcc` | `/etc/profile.d/gcc.sh`: `C_INCLUDE_PATH`, `CPLUS_INCLUDE_PATH`, `LIBRARY_PATH` under `/opt/gcc` |

(`/disk/etc/profile.d/*.sh` is still read too, for toolchains installed on the test
disk by `tools/install-kellos-toolchain.sh` and `tools/install-selfhost.sh`.)

## Shell environment

- `PATH`: `/usr/local/sbin:/usr/local/bin:/bin:/usr/bin:/disk/bin`, then `/opt/*/bin`
  in login shells.
- `/etc/profile` (login shells) reads `/etc/profile.d/*.sh` last.
- bash keeps its history in `~/.bash_history` when `/root` is on the data partition.

## Notes

- Partition discovery (`ext2::is_data_device`, GPT today) is separate from the layout:
  `persist::layout(dir)` works on any directory the data filesystem is mounted at.
- `/tmp` stays in RAM; use `/var/tmp` for temporary files that should survive a
  reboot.
- Run `sync` (or shut down from the GUI) before switching off: writeback runs every
  few seconds, but whatever was written since then is lost.

## Installing next to another OS

On an MBR disk Kellos needs two primary partitions, made in space freed by shrinking
the other OS's partition (from a live USB: a mounted ext4 can't be shrunk):

1. **The EFI system partition**: type `0xEF`, FAT32, holding the boot image's files
   (`efi/boot/bootx64.efi`, the kernel and the ramdisk, as `tools/mkusb.sh` lays them
   out). The firmware boots it in UEFI mode; the other OS keeps booting from the MBR
   in legacy mode, chosen from the firmware's boot menu.
2. **The data partition**: type `0x7F`, then

       mkfs.ext3 -b 4096 -L KELLOS-DATA /dev/<partition>

   Both are required: type `0x83` (Linux's) with that label, or type `0x7F` with
   another label, is never written. `sfdisk --part-type /dev/<disk> <n> 7f` sets the
   type. Linux still mounts it as ext3 or ext4.

On a GPT disk: one partition with the Kellos data type GUID and the name `KELLOS-DATA`
(`sfdisk` `type=326B31F5-4C58-4EE9-806B-4EBBC6B98DDC, name="KELLOS-DATA"`), then the same
`mkfs.ext3`.

**Which data partition**: with several attached (an internal install and a USB stick),
the boot image names its own: `/etc/kellos-data` in its ramdisk (so `/disk/etc/kellos-data`
on Kellos) holds the data filesystem's UUID (`UUID=<uuid>`, as `blkid` prints it).
Without that file, or if it names a filesystem that isn't attached, the first one found
is used (internal disks are found before USB ones) and the kernel log says so. The
installer writes the file into the ramdisk on the EFI system partition it makes:

    uuid=$(blkid -s UUID -o value /dev/<data partition>)
    echo "UUID=$uuid" > kellos-data
    debugfs -w -R "write kellos-data /etc/kellos-data" <ramdisk image>

**No kernel log partition on MBR**: the log (`tools/usblog.py`) stays on the USB stick.

`tests/mbr.rs` (disks from `tools/mkmbrtest.sh`) checks all this on a disk laid out
like Debian's after the install.
