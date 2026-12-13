//! The namespace at boot: a tmpfs root holding /bin, /usr/bin (the programs built
//! into the kernel image, served from it without copies), /lib and /usr/lib (shared
//! libraries, likewise) and /etc, with tmpfs on
//! /tmp, procfs on /proc and devfs on /dev. The data disk is mounted on /disk by
//! `ext2::init`.
use super::{devfs, mount, namei, procfs, tmpfs};
use alloc::vec::Vec;

static TMPFS: tmpfs::TmpfsType = tmpfs::TmpfsType("tmpfs");
static RAMFS: tmpfs::TmpfsType = tmpfs::TmpfsType("ramfs");

pub fn init(programs: &[(&str, &'static [u8])]) {
    init_with_applets(programs, &[]);
}

/// Like `init`, plus BusyBox: its applets fill /bin (each is the busybox binary
/// itself; BusyBox picks the applet from argv[0]), and /bin/sh is BusyBox ash.
/// rust-os's own programs are always in /usr/bin, and in /bin where BusyBox has no
/// equivalent (or ours suits rust-os better, like `ping` with ping sockets).
pub fn init_with_applets(programs: &[(&str, &'static [u8])], applets: &[&str]) {
    const OURS_WIN: &[&str] = &["ping"];
    mount::register_fs(&TMPFS);
    mount::register_fs(&RAMFS);
    mount::register_fs(&procfs::PROC_TYPE);
    crate::fat::register();
    super::chrdev::init();
    super::pagecache::register_shrinker(super::dentry::shrink);

    let (sb, r) = tmpfs::new_instance("rootfs", 0, 0o755);
    let bin = tmpfs::add_dir(&r, "bin", 0o755);
    let usr = tmpfs::add_dir(&r, "usr", 0o755);
    let usr_bin = tmpfs::add_dir(&usr, "bin", 0o755);
    // Data files of glibc programs (the Vulkan loader's /usr/share/vulkan/icd.d, ...)
    // live on the data disk, like their libraries (tools/install-vulkan.sh).
    tmpfs::add_symlink(&usr, "share", "/disk/usr/share");
    // ... and their other files at Debian's paths (tools/install-firefox.sh). /usr/lib
    // itself holds musl libraries from the kernel image (ROOT_FILES below).
    let usr_lib = tmpfs::add_dir(&usr, "lib", 0o755);
    tmpfs::add_symlink(&usr_lib, "firefox-esr", "/disk/usr/lib/firefox-esr");
    tmpfs::add_symlink(&usr_lib, "x86_64-linux-gnu", "/disk/usr/lib/x86_64-linux-gnu");
    let busybox = programs.iter().find(|(n, _)| *n == "busybox").map(|(_, d)| *d);
    for (name, data) in programs {
        if *name != "busybox" { tmpfs::add_static(&usr_bin, name, 0o755, data); }
        let shadowed = busybox.is_some() && applets.contains(name) && !OURS_WIN.contains(name);
        if !shadowed { tmpfs::add_static(&bin, name, 0o755, data); }
    }
    if let Some(bb) = busybox {
        for a in applets {
            if OURS_WIN.contains(a) && programs.iter().any(|(n, _)| n == a) { continue; }
            if bin.ops.lookup(&bin, a).ok().flatten().is_some() { continue; }
            tmpfs::add_static(&bin, a, 0o755, bb);
        }
    }
    let has_bash = programs.iter().any(|(n, _)| *n == "bash");
    let motd: &'static [u8] = if has_bash {
        b"Welcome to rust-os! Programs live in /bin (try: ls /bin).\n\
          The shell is GNU bash (BusyBox ash is /bin/sh). Python: python3. /disk: ext2 (see /proc/mounts).\n"
    } else if busybox.is_some() {
        b"Welcome to rust-os! Programs live in /bin (try: ls /bin).\n\
          The shell is BusyBox ash. rust-os's own tools are in /usr/bin; /disk: ext2 (see /proc/mounts).\n"
    } else {
        b"Welcome to rust-os! Programs live in /bin (try: ls /bin).\n\
          Builtins: cd, pwd, exit, help.  Supports  cmd &,  cmd > file,  cmd >> file,  cmd < file,  a | b\n"
    };
    let etc = tmpfs::add_dir(&r, "etc", 0o755);
    let f = |name: &str, data: &'static [u8]| { tmpfs::add_static(&etc, name, 0o644, data); };
    f("motd", motd);
    // nobody/nogroup: what programs drop privileges to (Trinity's children look it up).
    f("passwd", if has_bash { b"root:x:0:0:root:/root:/bin/bash\nnobody:x:65534:65534:nobody:/nonexistent:/bin/false\n" }
                else { b"root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:nobody:/nonexistent:/bin/false\n" });
    f("group", b"root:x:0:\nnogroup:x:65534:\n");
    f("hostname", b"rust-os\n");
    f("shells", b"/bin/sh\n/bin/ash\n/bin/bash\n");
    f("profile", b"export PS1='\\w \\$ '\n\
[ -n \"$BASH_VERSION\" ] && [ -f /etc/bash.bashrc ] && . /etc/bash.bashrc\n\
cat /etc/motd\n\
for f in /disk/etc/profile.d/*.sh; do [ -r \"$f\" ] && . \"$f\"; done; unset f\n");
    // Interactive bash: coloured prompt, history kept on the persistent disk, the usual
    // aliases. ~/.bashrc (if any) is read last, so it can override all of this.
    f("bash.bashrc", br#"export SHELL=/bin/bash
PS1='\[\e[1;32m\]\u@\h\[\e[0m\]:\[\e[1;34m\]\w\[\e[0m\]\$ '
HISTFILE=/disk/.bash_history
HISTSIZE=1000
HISTFILESIZE=5000
shopt -s histappend checkwinsize 2>/dev/null
PROMPT_COMMAND='history -a'
alias ls='ls --color=auto' ll='ls -la' la='ls -A' l='ls -CF' py=python3
[ -f ~/.bashrc ] && . ~/.bashrc
"#);
    // The DNS server comes from DHCP (option 6), so resolv.conf is generated.
    tmpfs::add_generated(&etc, "resolv.conf", 0o444, resolv_conf);
    tmpfs::add_symlink(&etc, "mtab", "/proc/mounts");
    for d in ["tmp", "home", "root", "disk", "proc", "dev", "mnt"] {
        tmpfs::add_dir(&r, d, if d == "tmp" { 0o1777 } else { 0o755 });
    }
    // Shared libraries (musl's dynamic linker in /lib) and dynamically linked programs.
    for (path, mode, data) in crate::programs::ROOT_FILES {
        let mut parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        let Some(name) = parts.pop() else { continue };
        let dir = parts.iter().fold(r.clone(), |d, c| tmpfs::add_dir(&d, c, 0o755));
        tmpfs::add_static(&dir, name, *mode, data);
    }
    // glibc programs, with glibc itself installed on the data disk by
    // tools/install-glibc.sh: its dynamic linker is /lib64/ld-linux-x86-64.so.2 and its
    // libraries are in /lib/x86_64-linux-gnu, as on Debian.
    tmpfs::add_symlink(&r, "lib64", "/disk/lib64");
    let lib = tmpfs::add_dir(&r, "lib", 0o755);
    tmpfs::add_symlink(&lib, "x86_64-linux-gnu", "/disk/lib/x86_64-linux-gnu");
    mount::set_root(sb, r);

    let root = mount::root_path();
    let at = |p: &str| namei::lookup_path(&root, &root, p, namei::FOLLOW).expect("rootfs mount point");
    mount::do_mount("tmpfs", &at("/tmp"), "tmpfs", 0, "mode=1777").expect("mount /tmp");
    mount::do_mount("proc", &at("/proc"), "proc", 0, "").expect("mount /proc");
    devfs::mount_on(&at("/dev")).expect("mount /dev");
}

fn resolv_conf() -> Vec<u8> {
    let servers = crate::net::dns_servers();
    if servers.is_empty() { return b"# no DNS server yet (waiting for DHCP / router advertisements)\n".to_vec(); }
    let mut s = alloc::string::String::new();
    for a in servers.iter().take(3) { s.push_str(&alloc::format!("nameserver {}\n", crate::net::fmt_addr(a))); }
    s.into_bytes()
}
