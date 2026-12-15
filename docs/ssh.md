# SSH

Kellos has an SSH client and server: [Dropbear](https://matt.ucc.asn.au/dropbear/dropbear.html)
2026.95, one static binary embedded in the kernel image like bash. SSH is an ordinary
program on Kellos, as on Linux; the kernel only provides TCP, terminals and processes.

| command | what |
|---|---|
| `ssh`, `dbclient` | the client |
| `scp` | copy files |
| `ssh-keygen`, `dropbearkey` | make a key, show its public half (`-y`) |
| `dropbearconvert` | convert private keys from and to OpenSSH's format |
| `dropbear` | the server; `kellos-sshd` starts and stops it |

## Logging in to Kellos

Put your public key (from the other machine, `~/.ssh/id_ed25519.pub`) on Kellos:

    mkdir -p -m 700 /root/.ssh
    echo 'ssh-ed25519 AAAA... you@laptop' >> /root/.ssh/authorized_keys
    chmod 600 /root/.ssh/authorized_keys
    kellos-sshd start

From then on it starts at every boot. Without a key in that file the server isn't
started at all, so a new Kellos listens on nothing.

- **Keys only.** The server is built without password login.
- **A key is full control.** Everyone is root on Kellos, and file permissions aren't
  enforced, so give a key only to who may do anything on the machine.
- **All interfaces, IPv4 and IPv6**, port 22. A global IPv6 address can be reachable from
  the internet, and Kellos has no firewall. To limit it, write options to
  `/etc/dropbear/options`, e.g. `-p 192.168.1.22:22`, then `kellos-sshd restart`.
- Host keys are in `/etc/dropbear` (on the data partition, so updates keep them), made
  at the first connection. The log is `/var/log/sshd.log`.
- To switch it off: `kellos-sshd stop`, and empty `authorized_keys`.

Copying to Kellos with a recent OpenSSH needs `scp -O`: there is no SFTP server.

## Logging in from Kellos

    ssh-keygen -t ed25519 -f ~/.ssh/id_dropbear     # the key ssh uses by default
    ssh user@host

An existing OpenSSH private key has to be converted first:

    dropbearconvert openssh dropbear id_ed25519 ~/.ssh/id_dropbear

`~/.ssh/config` is read, but Dropbear knows only a few of OpenSSH's options.

## Building

`tools/build-dropbear.sh` builds it, on a Linux host (musl) or on Kellos itself with the
native GCC (`bash tools/build-dropbear.sh`), where it is a Kellos executable on the Kellos
libc. The source's SHA-256 is pinned in the script; to update, change the version and the
hash together, after comparing the tarball with upstream's git tag. Watch upstream's
`CHANGES` for security fixes. Dropbear's licence (MIT-style, with BSD and public domain
parts) is in `/usr/lib/dropbear/LICENSE`.

`tests/ssh.rs` (`cargo test --test ssh`) checks it in QEMU over loopback.
