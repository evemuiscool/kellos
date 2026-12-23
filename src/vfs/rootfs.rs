//! The namespace at boot: a tmpfs root holding /bin, /usr/bin (the programs built
//! into the kernel image, served from it without copies), /lib and /usr/lib (shared
//! libraries, likewise) and /etc, with tmpfs on
//! /tmp, procfs on /proc and devfs on /dev. The data disk is mounted on /disk by
//! `ext2::init`; the persistent data partition on /data, with /root, /home,
//! /usr/local, /opt, /var and /etc bound from it, by `persist::setup`.
use super::{devfs, mount, namei, procfs, tmpfs};
use alloc::vec::Vec;
use spin::Mutex;

/// The files of /etc built into the kernel image (name, contents): `persist` keeps
/// them up to date on the data partition's /etc.
static ETC_DEFAULTS: Mutex<Vec<(&'static str, &'static [u8])>> = Mutex::new(Vec::new());

/// The default /etc files of this kernel (see `ETC_DEFAULTS`).
pub fn etc_defaults() -> Vec<(&'static str, &'static [u8])> { ETC_DEFAULTS.lock().clone() }

/// Symbolic links in /etc (name, target): the data partition's /etc gets them too.
pub const ETC_SYMLINKS: &[(&str, &str)] = &[("mtab", "/proc/mounts"), ("resolv.conf", "/run/resolv.conf")];

/// The dynamic linkers' library search path (musl's and the Kellos libc's
/// /etc/ld-*-x86_64.path): the musl default, written out so it can be extended.
const LD_PATH: &[u8] = b"/lib\n/usr/local/lib\n/usr/lib\n";

static TMPFS: tmpfs::TmpfsType = tmpfs::TmpfsType("tmpfs");
static RAMFS: tmpfs::TmpfsType = tmpfs::TmpfsType("ramfs");

pub fn init(programs: &[(&str, &'static [u8])]) {
    init_with_applets(programs, &[]);
}

/// What glibc programs find at Debian's paths but /disk holds: glibc itself
/// (tools/install-glibc.sh, and install-glibc32.sh for 32-bit programs) and data files
/// (/usr/share/vulkan/icd.d, ...: tools/install-vulkan.sh).
const FROM_DISK: &[&str] = &["lib64", "lib/x86_64-linux-gnu", "lib/i386-linux-gnu", "lib/ld-linux.so.2",
    "usr/lib/x86_64-linux-gnu", "usr/share"];

/// Once /disk is mounted, show what it has of `FROM_DISK` in place. Bind mounts, not
/// links into /disk: a container that takes this system's /lib (Steam's) follows a
/// library's real path, which must not lead somewhere it doesn't have.
pub fn bind_from_disk() {
    let r = mount::root_path();
    for path in FROM_DISK {
        let find = |p: &str| super::namei::lookup_path(&r, &r, p, super::namei::FOLLOW).ok();
        let Some(src) = find(&alloc::format!("/disk/{}", path)) else { continue };
        let mut parts: Vec<&str> = path.split('/').collect();
        let name = parts.pop().unwrap();
        let dir = parts.iter().fold(r.inode(), |d, c| tmpfs::add_dir(&d, c, 0o755));
        if dir.ops.lookup(&dir, name).ok().flatten().is_none() {
            if src.inode().is_dir() { tmpfs::add_dir(&dir, name, 0o755); } else { tmpfs::add_static(&dir, name, 0o755, b""); }
        }
        let at = find(&alloc::format!("/{}", path));
        if at.is_none_or(|at| mount::bind(&src, &at).is_err()) {
            crate::serial_println!("[rootfs] cannot show /disk/{} at /{}", path, path);
        }
    }
}

/// Like `init`, plus BusyBox: its applets fill /bin (each is the busybox binary
/// itself; BusyBox picks the applet from argv[0]), and /bin/sh is BusyBox ash.
/// kellos's own programs are always in /usr/bin, and in /bin where BusyBox has no
/// equivalent (or ours suits kellos better, like `ping` with ping sockets).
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
    // Files of glibc programs at Debian's paths (tools/install-firefox.sh). /usr/lib
    // itself holds musl libraries from the kernel image (ROOT_FILES below).
    let usr_lib = tmpfs::add_dir(&usr, "lib", 0o755);
    tmpfs::add_symlink(&usr_lib, "firefox-esr", "/disk/usr/lib/firefox-esr");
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
    // Scripts start with `#!/usr/bin/env sh` (libtoolize), `#!/usr/bin/env python3` and
    // the like: env is BusyBox's /bin/env.
    if usr_bin.ops.lookup(&usr_bin, "env").ok().flatten().is_none() && bin.ops.lookup(&bin, "env").ok().flatten().is_some() {
        tmpfs::add_symlink(&usr_bin, "env", "/bin/env");
    }
    // X servers run the keymap compiler by this path (kpkg's xwayland package has both).
    tmpfs::add_symlink(&usr_bin, "xkbcomp", "/opt/xwayland/bin/xkbcomp");
    // glibc's ldd, a script for bash (tools/install-glibc.sh). Steam's checks run it.
    tmpfs::add_symlink(&usr_bin, "ldd", "/disk/bin/ldd");
    let has_bash = programs.iter().any(|(n, _)| *n == "bash");
    let motd: &'static [u8] = if has_bash {
        b"Welcome to Kellos! Programs live in /bin (try: ls /bin).\n\
          The shell is GNU bash (BusyBox ash is /bin/sh). Python: python3. /disk: ext2 (see /proc/mounts).\n"
    } else if busybox.is_some() {
        b"Welcome to Kellos! Programs live in /bin (try: ls /bin).\n\
          The shell is BusyBox ash. kellos's own tools are in /usr/bin; /disk: ext2 (see /proc/mounts).\n"
    } else {
        b"Welcome to Kellos! Programs live in /bin (try: ls /bin).\n\
          Builtins: cd, pwd, exit, help.  Supports  cmd &,  cmd > file,  cmd >> file,  cmd < file,  a | b\n"
    };
    let etc = tmpfs::add_dir(&r, "etc", 0o755);
    ETC_DEFAULTS.lock().clear();
    // `name` may be in a subdirectory of /etc ("kpkg/repos").
    let f = |name: &'static str, data: &'static [u8]| {
        let mut parts: Vec<&str> = name.split('/').collect();
        let file = parts.pop().unwrap();
        let dir = parts.iter().fold(etc.clone(), |d, c| tmpfs::add_dir(&d, c, 0o755));
        tmpfs::add_static(&dir, file, 0o644, data);
        ETC_DEFAULTS.lock().push((name, data));
    };
    f("motd", motd);
    // nobody/nogroup: what programs drop privileges to (Trinity's children look it up).
    f("passwd", if has_bash { b"root:x:0:0:root:/root:/bin/bash\nnobody:x:65534:65534:nobody:/nonexistent:/bin/false\n" }
                else { b"root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:nobody:/nonexistent:/bin/false\n" });
    f("group", b"root:x:0:\nnogroup:x:65534:\n");
    f("hostname", b"kellos\n");
    f("shells", b"/bin/sh\n/bin/ash\n/bin/bash\n");
    // Login shells: programs installed under /opt/<name>/bin are on PATH, and
    // /etc/profile.d/*.sh (persistent, for installed software) is read last.
    f("profile", b"export PS1='\\w \\$ '\n\
for d in /opt/*/bin; do [ -d \"$d\" ] && case \":$PATH:\" in *\":$d:\"*) ;; *) PATH=\"$PATH:$d\" ;; esac; done; unset d\n\
export PATH\n\
[ -n \"$BASH_VERSION\" ] && [ -f /etc/bash.bashrc ] && . /etc/bash.bashrc\n\
cat /etc/motd\n\
for f in /etc/profile.d/*.sh /disk/etc/profile.d/*.sh; do [ -r \"$f\" ] && . \"$f\"; done; unset f\n");
    // glibc's linker looks in /lib/x86_64-linux-gnu by itself, but not for 32-bit
    // libraries. Its cache is made by ldconfig, which runs
    // at boot (main.rs: the ramdisk's libraries may be new) and after kpkg.
    f("ld.so.conf", b"include /etc/ld.so.conf.d/*.conf\n");
    f("ld.so.conf.d/kellos.conf", b"/lib/x86_64-linux-gnu\n/lib/i386-linux-gnu\n");
    f("ld-musl-x86_64.path", LD_PATH);
    f("ld-kellos-x86_64.path", LD_PATH);
    // Interactive bash: coloured prompt, history kept on the persistent disk, the usual
    // aliases. ~/.bashrc (if any) is read last, so it can override all of this.
    f("bash.bashrc", br#"export SHELL=/bin/bash
PS1='\[\e[1;32m\]\u@\h\[\e[0m\]:\[\e[1;34m\]\w\[\e[0m\]\$ '
if [ -d /data/root ]; then HISTFILE=~/.bash_history; else HISTFILE=/disk/.bash_history; fi
HISTSIZE=1000
HISTFILESIZE=5000
shopt -s histappend checkwinsize 2>/dev/null
PROMPT_COMMAND='history -a'
alias ls='ls --color=auto' ll='ls -la' la='ls -A' l='ls -CF' py=python3
[ -f ~/.bashrc ] && . ~/.bashrc
"#);
    // kpkg (docs/packages.md): where packages come from, and the key their lists must
    // be signed with (the secret half is kept by whoever builds the packages).
    f("kpkg/repos", b"# Package repositories for kpkg: one URL per line. Each one's list\n\
# (index.json) must be signed by a key in /etc/kpkg/keys.\n\
https://kellos.org/pkg/\n");
    f("kpkg/keys/kellos.pub", include_bytes!("../../pkg/keys/kellos.pub"));
    tmpfs::add_dir(&etc, "profile.d", 0o755);
    // The DNS server comes from DHCP (option 6), so resolv.conf is generated, in /run
    // (/etc may be the data partition's).
    let run = tmpfs::add_dir(&r, "run", 0o755);
    tmpfs::add_generated(&run, "resolv.conf", 0o444, resolv_conf);
    for (name, target) in ETC_SYMLINKS { tmpfs::add_symlink(&etc, name, target); }
    for d in ["tmp", "home", "root", "disk", "data", "boot", "proc", "dev", "mnt", "opt", "sys"] {
        tmpfs::add_dir(&r, d, match d { "tmp" => 0o1777, "root" => 0o700, _ => 0o755 });
    }
    // Where installed software goes (on the data partition when there is one).
    let local = tmpfs::add_dir(&usr, "local", 0o755);
    for d in ["bin", "sbin", "lib", "include", "share", "src"] { tmpfs::add_dir(&local, d, 0o755); }
    let var = tmpfs::add_dir(&r, "var", 0o755);
    for d in ["lib", "log", "cache", "tmp"] { tmpfs::add_dir(&var, d, if d == "tmp" { 0o1777 } else { 0o755 }); }
    // Shared libraries (musl's dynamic linker in /lib) and dynamically linked programs.
    for (path, mode, data) in crate::programs::ROOT_FILES {
        let mut parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        let Some(name) = parts.pop() else { continue };
        let dir = parts.iter().fold(r.clone(), |d, c| tmpfs::add_dir(&d, c, 0o755));
        tmpfs::add_static(&dir, name, *mode, data);
    }
    for (path, target) in crate::programs::ROOT_SYMLINKS {
        let mut parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        let Some(name) = parts.pop() else { continue };
        let dir = parts.iter().fold(r.clone(), |d, c| tmpfs::add_dir(&d, c, 0o755));
        tmpfs::add_symlink(&dir, name, target);
    }
    tmpfs::add_dir(&r, "lib", 0o755);
    // A fuzzing kernel has Linux's path to kcov (and syzkaller's sandbox binds /sys),
    // and the class directory Linux's mac80211_hwsim module makes, which is what
    // syzkaller looks for before injecting WiFi frames (simulated radios: net/wifi/hwsim.rs).
    #[cfg(kellos_kcov)]
    {
        let sys = tmpfs::add_dir(&r, "sys", 0o755);
        let debug = tmpfs::add_dir(&tmpfs::add_dir(&sys, "kernel", 0o755), "debug", 0o700);
        crate::kcov::init(&debug);
        tmpfs::add_dir(&tmpfs::add_dir(&sys, "class", 0o755), "mac80211_hwsim", 0o755);
    }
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
