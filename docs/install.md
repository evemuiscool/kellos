# Installing Kellos next to another OS (dual boot)

`tools/install-disk.sh` puts Kellos on an internal disk that already holds another OS.
It only adds two partitions in free space. Everything that was on the disk before stays
byte-for-byte the same: the other OS, its bootloader (GRUB in the MBR) and the
partition table entries. You then choose the OS in the firmware's boot menu: the other
OS keeps booting as it did, and Kellos boots in UEFI mode from its own EFI partition.

What it makes, in the largest free space on the disk:

| Partition | MBR type | GPT | Filesystem | Holds |
|---|---|---|---|---|
| EFI system | `0xef` | EF00, named `KELLOS-ESP` | FAT32 `KELLOS` | bootloader, kernel, ramdisk (`/disk`) |
| data | `0x7f` | Kellos's type GUID, named `KELLOS-DATA` | ext3 `KELLOS-DATA` | `/data`: `/root`, `/home`, `/usr/local`, `/opt`, `/var`, `/etc` |

The data partition is described in [persistence.md](persistence.md). Kellos writes to
nothing else on the disk.

## The easy way: the installer stick

    tools/mkinstaller.sh
    sudo dd if=target/installer/kellos-installer.img of=/dev/sdX bs=4M conv=fsync status=progress

Boot the stick (UEFI): it starts the "Install Kellos" window, which can shrink an ext4
partition to make room, then adds the two partitions above and copies the system,
including the Rust toolchain, Firefox, git and Claude Code on the data partition
(`--no-toolchain`, `--no-firefox`, `--no-git`, `--no-claude` leave them out). Ctrl+Alt+T
opens a terminal; `kellos-install` is the same installer on the command line. Back up
first. Later updates go through [Updating Kellos](#updating-kellos).

The rest of this page installs from Linux with `tools/install-disk.sh` instead.

## The steps (Debian on an MBR NVMe, booting in legacy BIOS mode)

1. **Back up** what matters on the disk. Shrinking a partition is the risky part of
   this, and it happens outside the installer.

2. **Make room on Debian's partition.** You can only shrink it by as much as it has
   free, so free that space first (move big directories to another disk, `sudo apt clean`).
   About 100 GiB is a good size for Kellos: 1 GiB EFI, the rest data.

3. **Build the boot image**, as yourself (not root), from the Kellos tree:

       KELLOS_NVIDIA=$PWD/target/nvidia/nv-kernel.o tools/mkusb.sh

   It has the GUI in its ramdisk (from `../kellos-gui`, or `KELLOS_GUI`), so Kellos
   boots into it; `--no-gui` leaves it out. With `KELLOS_NVIDIA` the kernel has the
   NVIDIA driver and the ramdisk NVIDIA's Vulkan, which the compositor uses; without it
   the GUI draws to the UEFI framebuffer.

4. **Shrink Debian's partition from a live USB.** A mounted ext4 can't be shrunk, so
   boot GParted Live (or any live Linux with GParted) from a USB stick:
   - select the disk (`/dev/nvme0n1`), then the Debian partition (`nvme0n1p1`)
   - *Resize/Move*: make it smaller and leave the freed space **after** it
     (don't move its start: that would break GRUB)
   - leave the free space unallocated (the installer makes the partitions)
   - *Apply*, then reboot into Debian and check it boots and works.

5. **See what the installer would do**, and check it is the disk and space you expect:

       sudo tools/install-disk.sh /dev/nvme0n1 --dry-run

6. **Install:**

       sudo tools/install-disk.sh /dev/nvme0n1

   It prints the plan and asks you to type the disk's name. Options: `--esp-size 1G`
   (default), `--data-size 80G` (default: the rest of the free space).
   It also puts the native Rust toolchain (`rustc`, `cargo`, `rustfmt`, `rustdoc` for
   `x86_64-unknown-kellos`, with `rust-src` and `x86_64-unknown-none`) on the data
   partition as `/opt/rust`, from `KELLOS_TOOLCHAIN_DIST` (default
   `../kellos-toolchain/build/dist`, or what `kellos.env` says: see `kellos.env.example`);
   `--no-toolchain` skips it. It goes there, not in the ramdisk, because it's ~670 MiB:
   too big for the EFI partition, and the ramdisk is held in RAM.
   For the same reason Firefox goes there too: the host's Firefox ESR
   (`apt install firefox-esr`) as `/opt/firefox`, ~430 MiB, started from the
   taskbar's Firefox entry or `firefox` in a terminal; `--no-firefox` skips it.
   So does the `steam` package with all it needs (32-bit Mesa, an X server, D-Bus, ...),
   ~500 MiB, which `tools/mkusb.sh` fetched: the launcher's Steam entry or `steam`
   starts it, and downloads the client from Valve. `--no-packages` skips it.
   It saves the first MiB of the disk to `/var/backups/kellos/` before writing anything.

7. **Boot Kellos.** Restart and press the firmware's boot-menu key (often F8, F11 or
   F12; F2 or Del for setup). Pick the **UEFI** entry for the NVMe disk, e.g.
   "UEFI: <disk model>". With no key pressed, the machine boots Debian as before.
   - Debian here boots in legacy (BIOS/CSM) mode, so the firmware must allow both:
     "UEFI and Legacy", or CSM enabled with UEFI boot allowed. If there is no UEFI
     entry for the disk, that's the setting to check.
   - Secure Boot must be off: Kellos's bootloader isn't signed.
   - If Linux was booted in UEFI mode, the installer also prints an `efibootmgr`
     command that adds a "Kellos" entry to the firmware's list.

What to expect on the first boot: Kellos finds its data partition, makes the
directories in it (`/data/README` says what's where) and mounts `/root`, `/home`,
`/usr/local`, `/opt`, `/var` and `/etc` from it. Files you save there and programs you
install under `/usr/local` or `/opt` are still there next boot. Run `sync` (or shut
down from the menu) before switching off: the journal keeps the filesystem consistent
after a power cut, but the last few seconds of changes may be lost.

## Updating Kellos

From Linux, everything (kernel, ramdisk with the GUI, bootloader):

    tools/build.sh --update-disk /dev/nvme0n1

which is `tools/mkusb.sh` (after building what it needs) followed by
`sudo tools/install-disk.sh /dev/nvme0n1 --update`.

From Kellos itself, a new kernel only: Kellos's EFI partition is mounted read-write at
`/boot` (the one on the same disk as `/data`; the kernel lets it be written because its
FAT label is `KELLOS`). In the Kellos tree on Kellos:

    cargo build
    kellos-install-kernel          # the newest target/x86_64-kellos/{release,debug}/kellos
    reboot

The kernel it replaces is kept as `/boot/kernel-x86_64.prev`: `kellos-install-kernel
--rollback` puts it back, `--status` shows both. If the new kernel doesn't boot at all,
put the old one back from Linux: mount the EFI partition (`sudo mount /dev/nvme0n1p3
/mnt`) and `sudo mv /mnt/kernel-x86_64.prev /mnt/kernel-x86_64`. The programs in `/bin`
and `/usr/bin` are part of the kernel, so they change with it; the ramdisk (`/disk`: the
GUI, glibc, firmware) doesn't: that is `install-disk.sh --update`, or
`kellos-install-kernel --ramdisk FILE`.

`--update` rewrites the EFI partition (bootloader, kernel, ramdisk) and replaces
`/opt/rust` on the data partition with the current toolchain build (`--no-toolchain`:
leave it) and `/opt/firefox` with the host's Firefox (`--no-firefox`: leave it),
and installs or upgrades the packages in `target/usb/packages` (`--no-packages`: don't).
Nothing else in `/data` is touched. The toolchain alone:
`sudo tools/install-kellos-toolchain.sh --data /dev/sda4`; Firefox alone:
`sudo tools/install-firefox.sh --data /dev/sda4`; the packages alone:
`sudo tools/install-packages.sh --data /dev/sda4 target/usb/packages`.

`tools/test-desktop.sh` checks all this on a disk image: install, boot in QEMU, cargo
builds and runs a program from `/opt/rust` in `/root`, the GUI comes up, and the
taskbar's Firefox entry starts Firefox from `/opt/firefox`. `tools/test-steam.sh` does the
same for Steam: no library missing for either word size, and the client starts.

## Recovery

- **The installer stopped half way** (after writing the partition table): run it
  again; it formats the two partitions it made and finishes.
- **Debian doesn't boot after shrinking**: that's the shrink, not the installer. Boot
  the live USB and check the partition with `fsck`; restore from your backup if need be.
- **The installer said regions changed** (it compares the boot code, the existing
  entries and the first and last MiB of each existing partition after writing): put
  the old table back and stop. On MBR:

      sudo dd if=/var/backups/kellos/kellos-install-nvme0n1-<date>.first-1MiB of=/dev/nvme0n1 bs=512 count=1

  That restores sector 0 as it was (GRUB's code and the old table).

## Uninstalling

Delete the two partitions (on MBR: the type-`0xef` one labelled `KELLOS` and the
type-`0x7f` one), e.g. `sudo fdisk /dev/nvme0n1`, `d`, the partition number, twice,
then `w`. The space is free again; grow Debian's partition into it from a live USB if
you want it back. Debian's bootloader was never changed, so nothing else needs undoing.

## Testing the installer

`tools/test-install-disk.sh` runs it on disk images (no root): an MBR image laid out
like the NVMe above and a GPT one. It checks the refusals, that nothing else changes,
and then boots each image in QEMU (UEFI, the image as an NVMe disk) and checks the
data partition keeps files across boots and across `--update`.
