//! Everyday command-line tools (kpkg's recipes/{vim,nano,htop,tmux,less,tree,zip,unzip,
//! xz,zstd,jq,rsync,sqlite,openssh,coreutils,dbus}.sh): installed from a signed repository over HTTPS
//! (tools/runner.sh pkg_clitools*), then each used. The full-screen ones run in tmux
//! panes: keys go in with send-keys, and the screen is read back with capture-pane.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::drivers::usb;
use kellos::process::{self, exited};
use kellos::vfs::{self, mount};
use kellos::{entry_point, ext2, net, persist, programs, serial_println, tty, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    serial_println!("[test] usb: {}", usb::init());
    serial_println!("[test] net: {:?}", net::init());
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn sh(script: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn_foreground("/bin/sh", &["sh"]).unwrap();
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    serial_println!("{}", out.escape_ascii());
    // Without the shell's echo of what it was given (after its `... # ` prompt): a
    // command's text isn't its result.
    let out = String::from_utf8_lossy(&out);
    let out: Vec<&str> = out.lines().filter(|l| !l.contains(" # ")).collect();
    (st, out.join("\n"))
}

fn expect(out: &str, wants: &[&str]) {
    for w in wants { assert!(out.contains(w), "missing {:?} in:\n{}", w, out); }
}

const PROFILE: &str = "set -e\n. /etc/profile\ncd /root\n";
const TOOLS: &str = "vim nano htop tmux less tree zip unzip xz zstd jq rsync sqlite openssh coreutils dbus";

/// Shell functions for tmux: `pane CMD` starts CMD in a fresh 100x30 session, `keys ...`
/// types, `waitfor TEXT` waits up to 20 s for TEXT on the screen, `done_` ends it.
const TMUX: &str = r#"pane() { tmux new-session -d -s t -x 100 -y 30 "$1"; }
keys() { tmux send-keys -t t "$@"; sleep 0.3; }
screen() { tmux capture-pane -p -t t; }
waitfor() { i=0; while ! screen 2>/dev/null | grep -qF -e "$1"; do i=$((i+1)); if [ $i -gt 40 ]; then echo "TIMEOUT waiting for $1"; screen; return 1; fi; sleep 0.5; done; }
done_() { tmux kill-server 2>/dev/null || true; sleep 0.3; }
"#;

fn run(script: &str) -> (i32, String) { sh(&alloc::format!("{}{}exit 0\n", PROFILE, script)) }
fn run_tmux(script: &str) -> (i32, String) { run(&alloc::format!("{}{}", TMUX, script)) }

#[test_case]
fn a_install() {
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    let (st, out) = sh(&alloc::format!("kpkg install {} || exit 1\nkpkg list\nexit 0\n", TOOLS));
    for t in TOOLS.split(' ') { expect(&out, &[&alloc::format!("installed {} ", t)]); }
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn b_archives() {
    let (st, out) = run(r#"rm -rf ar && mkdir -p ar/src/sub && cd ar
seq 1 200000 > src/numbers; echo kellos > "src/sub/naïve ø.txt"
tree src
xz -k -T2 src/numbers && xz -t src/numbers.xz && xzcat src/numbers.xz | cmp - src/numbers && echo xz-ok
xzgrep -c '^1999' src/numbers.xz | sed 's/^/xzgrep=/'
zstd -q -T2 -k src/numbers && zstd -q -dc src/numbers.zst | cmp - src/numbers && echo zstd-ok
zip -q -r a.zip src && unzip -tq a.zip && mkdir out && unzip -q a.zip -d out && diff -r src out/src && echo zip-ok
zip -q -P secret c.zip src/sub/* && unzip -q -P secret -p c.zip | grep -c kellos | sed 's/^/crypt=/'
"#);
    expect(&out, &["numbers", "2 directories, 2 files", "xz-ok", "xzgrep=111", "zstd-ok", "zip-ok", "crypt=1"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn c_jq_sqlite() {
    let (st, out) = run(r#"echo '{"os":[{"n":"kellos","v":2},{"n":"linux","v":6}]}' > a.json
jq -r '.os[] | select(.n|test("^k")) | "jq \(.n) \(.v+1)"' a.json
rm -f a.db
sqlite3 a.db "create table t(a int, b text); with recursive c(x) as (select 1 union all select x+1 from c where x<5000) insert into t select x, 'row'||x from c; create index i on t(b);"
sqlite3 a.db "select 'sum '||sum(a) from t; select 'idx '||a from t where b='row4321'; pragma integrity_check;"
sqlite3 a.db 'pragma journal_mode=wal; insert into t values(1,2);'
sqlite3 a.db "select 'rows '||count(*) from t"
"#);
    expect(&out, &["jq kellos 3", "sum 12502500", "idx 4321", "ok", "wal", "rows 5001"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// Local rsync, then OpenSSH's client against Kellos's own server (dropbear).
#[test_case]
fn d_rsync_ssh() {
    let (st, out) = run(r#"rm -rf rs && mkdir -p rs/a/b && seq 1 50000 > rs/a/f && ln -s f rs/a/l && echo x > rs/a/b/x
rsync -a rs/a/ rs/c/ && diff -r rs/a rs/c && [ -L rs/c/l ] && echo rsync-ok
echo more >> rs/a/f; rm rs/a/b/x
rsync -a --delete --no-whole-file --stats rs/a/ rs/c/ | grep 'Literal data'; cmp rs/a/f rs/c/f && [ ! -e rs/c/b/x ] && echo delta-ok
ssh -V 2>&1
mkdir -p -m 700 .ssh; rm -f .ssh/id_ed25519*
ssh-keygen -q -t ed25519 -N '' -f .ssh/id_ed25519 && cat .ssh/id_ed25519.pub > .ssh/authorized_keys; chmod 600 .ssh/authorized_keys
type ssh
kellos-sshd start; sleep 1
O="-o StrictHostKeyChecking=accept-new -o BatchMode=yes"
ssh $O root@127.0.0.1 'echo remote=$(uname -s)' </dev/null
ssh $O root@127.0.0.1 'exit 7' </dev/null || echo "status=$?"
ssh $O -tt root@127.0.0.1 tty </dev/ptmx | grep -c /dev/pts/ | sed 's/^/pty=/'
scp -q -O $O rs/a/f root@127.0.0.1:/root/rs/scp </dev/null && cmp rs/a/f rs/scp && echo scp-ok
rsync -az -e "ssh $O" --rsync-path=/usr/local/bin/rsync rs/a/ root@127.0.0.1:/root/rs/d/ </dev/null && diff -r rs/a rs/d && echo rsync-ssh-ok
eval $(ssh-agent) && ssh-add -q .ssh/id_ed25519 </dev/null && ssh-add -l | grep -c ED25519 | sed 's/^/agent=/'; ssh-agent -k >/dev/null
"#);
    expect(&out, &["rsync-ok", "delta-ok", "OpenSSH_10.6p2", "ssh is /usr/local/bin/ssh", "remote=kellos", "status=7", "pty=1",
                   "scp-ok", "rsync-ssh-ok", "agent=1"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// Panes, splitting, resizing, detached sessions and the shell in them.
#[test_case]
fn e_tmux() {
    let (st, out) = run_tmux(r#"tmux -V
pane sh; keys 'echo term=$TERM $((6*7))' Enter; waitfor 'term=screen 42' || waitfor 'term=tmux-256color 42'
tmux split-window -h -t t; tmux list-panes -t t | grep -c '^[01]:' | sed 's/^/panes=/'
keys 'stty size' Enter; waitfor '30 49' || true; screen | grep -E '^.*(29|30) [0-9]+' | head -2
tmux new-window -t t 'echo ünï─ok; sleep 30'; waitfor 'ünï─ok'; echo utf8-ok
tmux list-windows -t t | wc -l | sed 's/^ */windows=/'
done_; tmux ls 2>&1 || true
"#);
    expect(&out, &["tmux 3.8a", "panes=2", "utf8-ok", "windows=2"]);
    assert!(!out.contains("TIMEOUT waiting for \u{fc}"), "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn f_vim_nano_less() {
    let (st, out) = run_tmux(r#"rm -f v.c n.txt
vim --version | head -1; vim --version | grep -c 'media/joel' | sed 's/^/paths=/' || true
pane 'vim v.c'; waitfor 'v.c'
keys i '#include <stdio.h>' Enter 'int main(void) { return 0; }' Escape; keys ':syntax on' Enter; keys ':%s/return 0/return 42/' Enter; waitfor 'return 42'
tmux capture-pane -e -p -t t | grep include | grep -c "$(printf '\033')\[" | sed 's/^/vim-colour=/'
keys ':w' Enter; keys ':terminal ++curwin echo from-vim-term' Enter; waitfor 'from-vim-term'; echo vim-term-ok
keys ':e! v.c' Enter; keys ':wqa' Enter; sleep 1; done_
cat v.c
vim -Nu NONE -es -c 'let @a=string(searchpos("main", "", 0, 500))' -c 'call writefile([@a, v:errmsg], "pos")' -c 'qa!' v.c </dev/null || true
cat pos
pane 'nano n.txt'; waitfor 'GNU nano'; keys 'hello from nano'; keys C-o; keys Enter; waitfor 'Wrote 1 line'; keys C-x; sleep 0.5; done_
cat n.txt
seq 1 5000 > many; pane 'less many'; waitfor 'many'; keys G; waitfor '5000'; keys '/^2500$' Enter; keys g; keys n; waitfor '2500'; echo less-ok; keys q; done_
"#);
    expect(&out, &["VIM - Vi IMproved 9.2", "vim-colour=1", "vim-term-ok", "#include <stdio.h>", "return 42", "[2, 5]",
                   "hello from nano", "less-ok"]);
    assert!(!out.contains("TIMEOUT"), "{}", out);
    assert!(!out.contains("E1286"), "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn g_htop() {
    let (st, out) = run_tmux(r#"sleep 12345 & S=$!
pane htop; waitfor 'Load average'; waitfor 'sleep 12345'; screen
screen | grep -E 'Mem\[.*[0-9.]+[MG]/[0-9.]+[MG]' >/dev/null && echo mem-ok
screen | grep -E 'Tasks: [1-9]' >/dev/null && echo tasks-ok
keys F5; sleep 2; screen | grep -E '─ .*(htop|sleep)' >/dev/null && echo tree-ok
keys q; sleep 0.5; tmux ls 2>&1 | grep -c 'no server' | sed 's/^/quit=/'; done_; kill $S
"#);
    expect(&out, &["mem-ok", "tasks-ok", "tree-ok", "quit=1"]);
    assert!(!out.contains("TIMEOUT"), "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn y_remove() {
    let (st, out) = sh(&alloc::format!("kpkg remove {} || exit 1\n\
        [ ! -e /opt/vim ] && [ ! -e /usr/local/bin/ssh ] && [ ! -e /etc/nano/nanorc ] && echo tools-gone\nexit 0\n", TOOLS));
    expect(&out, &["removed vim", "tools-gone"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
    mount::shutdown();
    assert!(!mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "still mounted after shutdown");
    serial_println!("[test] unmounted; the runner checks the data partition with e2fsck");
}

#[test_case]
fn coreutils() {
    let (st, out) = run("command -v realpath ls\nrealpath --no-symlinks /usr/local/bin/ls\nrealpath /usr/local/bin/ls\n\
        ls --version | head -1\nmkdir -p /tmp/cu; cd /tmp/cu; printf '10\\n9\\n1K\\n' | sort -h | paste -sd,\n\
        cp --reflink=auto -v /etc/hostname h; stat --printf='%s %a\\n' h; date -u -d '2026-12-22 +1 day' +%F; sha256sum --tag /dev/null\n\
        nproc; df --output=target / | tail -1; timeout 1 sleep 5 || echo \"timeout=$?\"\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &["/usr/local/bin/realpath", "/usr/local/bin/ls", "/opt/coreutils/bin/coreutils", "GNU coreutils", "9,10,1K",
                   "'/etc/hostname' -> 'h'", "7 644", "2026-12-23", "SHA256 (/dev/null) = e3b0c442", "timeout=124"]);
}

/// A session bus: names are given out, a message reaches its receiver and is answered,
/// and an ordinary user gets a bus as root does.
#[test_case]
fn dbus() {
    persist::machine_id().unwrap();
    let id = "dbus-send --session --print-reply --dest=org.freedesktop.DBus / org.freedesktop.DBus.Peer.GetMachineId";
    let (st, out) = run(&alloc::format!("cat > /tmp/bus.sh <<'E'\nid -u\n{id} | grep -c $(cat /etc/machine-id)\n\
        dbus-test-tool echo --name=org.kellos.Echo & sleep 1\n\
        dbus-send --session --print-reply --dest=org.kellos.Echo / org.kellos.Echo.Hi string:x | head -1\n\
        dbus-send --session --print-reply --dest=org.freedesktop.DBus / org.freedesktop.DBus.GetConnectionUnixUser string:org.kellos.Echo\n\
        kill %1 2>/dev/null; echo bus-done\nE\n\
        chmod 755 /tmp/bus.sh; dbus-run-session sh /tmp/bus.sh; echo \"root=$?\"\n\
        adduser -D joe && id joe; cd /tmp; setuidgid joe dbus-run-session sh /tmp/bus.sh; echo \"user=$?\"\n"));
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &["bus-done\nroot=0", "bus-done\nuser=0", "uint32 0", "uint32 1000", "uid=1000(joe)", "method return"]);
    assert_eq!(out.lines().filter(|l| *l == "1").count(), 2, "machine id over the bus:\n{}", out);
}
