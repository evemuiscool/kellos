# Claude Code on Kellos

Claude Code's Linux build (the native `claude` installer's program: one glibc
executable with the Bun runtime inside) runs on Kellos unchanged, in the GUI terminal
or the text console. `tests/claude.rs` checks it in QEMU without logging in:
`claude --version`, the interactive TUI up to its first (onboarding) screen, and a
real request to Anthropic's API over TLS (sent with an invalid key, so the answer must
be the API's rejection).

## Where it goes

| what | where on Kellos | from |
|---|---|---|
| glibc (`ld-linux-x86-64.so.2`, `libc`, `libm`, and the `librt`/`libpthread`/`libdl` stubs) | `/lib64`, `/lib/x86_64-linux-gnu` (the ramdisk, `/disk`) | `tools/install-glibc.sh`, in the boot image |
| the program | `/opt/claude/bin/claude` (the data partition), linked from `/usr/local/bin/claude` | `tools/install-claude.sh --to` |
| settings, login, history | `/root/.claude`, `/root/.claude.json` (the data partition) | Claude Code itself, or `--with-login` |

glibc goes with the kernel (so a kernel update brings a matching one); the 300 MB
program stays on the data partition, so updating Kellos doesn't touch it.

## Installing (on Debian, with Kellos installed by tools/install-disk.sh)

    cd <kellos tree>
    tools/install-claude.sh                              # as yourself: glibc + boot image
    sudo tools/install-disk.sh /dev/sda --update         # the boot image onto the EFI partition
    sudo tools/install-claude.sh --to /dev/sda4          # the program onto the data partition

`/dev/sda` and `/dev/sda4` are the disk and the `KELLOS-DATA` partition
(`lsblk -o NAME,LABEL` shows it; the first command prints it too). `--to` refuses a
partition that isn't ext2/ext3 labelled `KELLOS-DATA`, or is mounted. It works before
Kellos's first boot too: it makes `root/` so that boot doesn't take the new `opt/` for
an old stick's home directory.

To update Claude Code later, update it on Debian (`claude update`) and run the last
command again. (`claude update` on Kellos itself is untested.)

## Logging in

Pick one:

- **Log in on Kellos.** Run `claude`, pick a theme, then the login method. There's no
  browser to open, so open the URL it shows on another device (your phone), log in,
  and paste the code it gives you back into Claude Code.
- **A token from Debian.** On Debian run `claude setup-token`, and on Kellos put
  `export CLAUDE_CODE_OAUTH_TOKEN=<token>` into `/etc/profile.d/claude.sh`
  (`chmod 600` it). Login shells read it; the token is stored unencrypted on the data
  partition.
- **Copy Debian's login**: `sudo tools/install-claude.sh --to /dev/sda4 --with-login`
  copies `~/.claude/.credentials.json` and `~/.claude.json` into `/root` on the data
  partition (mode 600). Both systems then share one login; if one of them refreshes it,
  the other may have to log in again.

## Network

Claude Code needs the internet: on the real machine that is the Intel I211 ethernet
port (Kellos's `igb` driver) with DHCP. Wi-Fi (the Realtek RTL8192EE) has no driver.
`ip addr` and `wget -O- https://example.com` on Kellos show whether it's up.

## Known gaps

- Logged-in use (conversations, its Bash/Read/Edit tools) hasn't been tested: the
  tests don't log in. Bash 5.3 is there for its Bash tool.
- git: install it too (`tools/install-git.sh`, [software.md](software.md)) for Claude
  Code's git features.
- No browser hand-off for login (see above).
- Networking on the bare-metal I211 is untested.
