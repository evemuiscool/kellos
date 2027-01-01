// Every virtio driver against QEMU's devices. Included by tests/virtio.rs (modern
// devices), virtio_legacy.rs (0.9.5) and virtio_iommu.rs (behind an IOMMU);
// tools/runner.sh (virtio*) makes the machine and tools/virtio-host.py plays the host.
extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use kellos::block::{self, BlockDevice};
use kellos::drivers::input::{self, ABS_X, ABS_Y, BTN_LEFT, EV_ABS, EV_KEY, EV_REL, REL_X, REL_Y};
use kellos::drivers::virtio::{self, balloon, disk, gpu, pci, rng};
use kellos::process::{self, exited};
use kellos::task::keyboard;
use kellos::{entry_point, programs, serial_println, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    virtio::init_early();
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    keyboard::init();
    serial_println!("[test] disk: {:?}", kellos::ext2::init()); // probes the disks
    serial_println!("[test] net: {:?}", kellos::net::init());
    serial_println!("[test] sound: {}", kellos::drivers::sound::init());
    process::init();
    virtio::init();
    kellos::net::start_background();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

/// A command to tools/virtio-host.py.
fn host(cmd: &str) {
    for b in cmd.bytes().chain(core::iter::once(b'\n')) {
        unsafe { x86_64::instructions::port::Port::<u8>::new(0xe9).write(b) };
    }
}

fn wait_for(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = kellos::time::tsc_deadline_ms(secs * 1000);
    while !kellos::time::tsc_passed(end) {
        if f() { return true; }
        kellos::timer::msleep(5);
    }
    f()
}

/// Run a shell command; (exit status, output).
fn sh(cmd: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn_foreground("/bin/sh", &["sh", "-c", cmd]).expect("spawn sh");
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    let out = String::from_utf8_lossy(&out).replace('\r', "");
    serial_println!("$ {}\n{}(status {:#x})", cmd, out, st);
    (st, out)
}

fn open(path: &str, flags: u32) -> vfs::file::FileRef {
    let root = vfs::mount::root_path();
    vfs::namei::open(&root, &root, path, flags | vfs::O_NONBLOCK, 0).unwrap_or_else(|e| panic!("open {}: {}", path, e))
}

/// Read from `f` until `done` says it has enough (10 s).
fn read_until(f: &vfs::file::FileRef, mut done: impl FnMut(&[u8]) -> bool) -> Vec<u8> {
    let mut all = Vec::new();
    let mut b = vec![0u8; 4096];
    let ok = wait_for(10, || {
        while let Ok(n) = f.read(&mut b) { if n == 0 { break; } all.extend_from_slice(&b[..n]); }
        done(&all)
    });
    assert!(ok, "only got {:?}", String::from_utf8_lossy(&all));
    all
}

/// `cmd` to the host, and the line it answers on the virtio port.
fn ask(cmd: &str) -> String {
    let f = open("/dev/virtio-ports/org.kellos.test", vfs::O_RDWR);
    // (What comes to a port no program has open is dropped.)
    host(cmd);
    let a = read_until(&f, |b| b.ends_with(b"\n"));
    let a: String = String::from_utf8(a).unwrap().trim().into();
    serial_println!("host: {} -> {}", cmd, a);
    a
}

fn dev(serial: &str) -> Arc<BlockDevice> {
    block::devices().into_iter().find(|d| d.model().contains(serial) && !d.name().contains("part")).unwrap_or_else(|| panic!("no disk {}", serial))
}

fn disk_by(name: &str) -> Arc<BlockDevice> { block::find(name).unwrap_or_else(|| panic!("no {}", name)) }

fn pattern(n: usize, seed: usize) -> Vec<u8> { (0..n).map(|i| ((i + seed) * 31 % 251) as u8).collect() }

/// What every writable disk must do.
fn exercise(d: &BlockDevice, sectors: u64) {
    assert_eq!(d.sectors(), sectors, "{}", d.name());
    // 3 MiB: split into several requests, and scattered over many pages.
    let big = pattern(3 << 20, 1);
    d.write(4096, &big).unwrap();
    let mut back = vec![0u8; big.len()];
    d.read(4096, &mut back).unwrap();
    assert!(back == big, "{}: 3 MiB came back different", d.name());
    // At an odd address, and the last sector.
    let mut odd = vec![0u8; 8 * 512 + 1];
    d.read(4096 + 5, &mut odd[1..]).unwrap();
    assert!(odd[1..] == big[5 * 512..13 * 512]);
    d.write(sectors - 1, &big[..512]).unwrap();
    d.read(sectors - 1, &mut odd[1..513]).unwrap();
    assert!(odd[1..513] == big[..512]);
    assert!(d.read(sectors, &mut odd[1..513]).is_err() && d.write(sectors, &big[..512]).is_err());
    // Single sectors over part of blocks: the neighbours stay.
    let patch = pattern(3 * 512, 77);
    d.write(4096 + 15, &patch).unwrap();
    let mut b = vec![0u8; 24 * 512];
    d.read(4096 + 8, &mut b).unwrap();
    let mut want = big[8 * 512..32 * 512].to_vec();
    want[7 * 512..10 * 512].copy_from_slice(&patch);
    assert!(b == want, "{}: a partial write damaged its neighbours", d.name());
    d.flush().unwrap();
}

#[test_case]
fn blk_reads_and_writes() {
    let d = dev("kellos-vda");
    assert_eq!(d.name(), "vda");
    let (irqs, cmds) = (pci::IRQS.load(Ordering::Relaxed), disk::COMMANDS.load(Ordering::Relaxed));
    exercise(&d, (32 << 20) / 512);
    let (irqs, cmds) = (pci::IRQS.load(Ordering::Relaxed) - irqs, disk::COMMANDS.load(Ordering::Relaxed) - cmds);
    serial_println!("[test] {} requests, {} interrupts", cmds, irqs);
    assert!(irqs >= cmds / 2, "completions come without interrupts");
}

#[test_case]
fn blk_with_4k_blocks() { exercise(&dev("kellos-vdb"), (16 << 20) / 512); }

#[test_case]
fn blk_read_only_with_partitions() {
    let d = dev("kellos-vdc");
    assert!(d.read_only());
    assert!(d.write(0, &[0u8; 512]).is_err());
    let p = disk_by("vdc-part1");
    assert!(p.read_only() && p.gpt_name().as_deref() == Some("KELLOS"));
    let (st, out) = sh("mkdir -p /tmp/p && mount -t ext2 -o ro /dev/vdc-part1 /tmp/p && cat /tmp/p/marker.txt && umount /tmp/p");
    assert!(st == exited(0) && out.contains("this is the kellos-part filesystem"), "{}", out);
}

#[test_case]
fn scsi_disks() {
    let (a, b) = (disk_by("sda"), disk_by("sdb"));
    assert_eq!(a.model(), "QEMU QEMU HARDDISK");
    exercise(&a, (24 << 20) / 512);
    exercise(&b, (16 << 20) / 512); // 4 KiB blocks, LUN 3
    assert!(block::find("sdc").is_none());
}

#[test_case]
fn a_filesystem_on_each_kind_of_disk() {
    for d in ["vda", "sda"] {
        let (st, out) = sh(&format!("mke2fs /dev/{d} >/dev/null 2>&1; mkdir -p /tmp/{d} && mount -t ext2 /dev/{d} /tmp/{d} && \
            dd if=/dev/urandom of=/tmp/{d}/f bs=64k count=64 2>/dev/null && md5sum < /tmp/{d}/f && sync && umount /tmp/{d} && \
            mount -t ext2 /dev/{d} /tmp/{d} && md5sum < /tmp/{d}/f && umount /tmp/{d}"));
        let sums: Vec<&str> = out.lines().collect();
        assert!(st == exited(0) && sums.len() == 2 && sums[0] == sums[1], "{}", out);
    }
}

#[test_case]
fn entropy_from_the_host() {
    assert!(rng::present() && kellos::random::ready());
    let (mut a, mut b) = ([0u8; 64], [0u8; 64]);
    assert!(rng::read(&mut a).unwrap() > 0 && rng::read(&mut b).unwrap() > 0);
    assert!(a != b && a != [0; 64]);
    let (st, out) = sh("head -c 5000 /dev/hwrng | wc -c; ls -l /dev/hwrng");
    assert!(st == exited(0) && out.contains("5000") && out.contains("10, 183"), "{}", out);
}

#[test_case]
fn network() {
    let (st, out) = sh("ping -c 2 10.0.2.2");
    assert!(st == exited(0) && out.contains("2 received"), "{}", out);
    // 8 MiB over TCP, more than the rings hold many times over.
    let a = ask("http 8388608");
    let (port, md5) = a.split_once(' ').unwrap();
    let (st, out) = sh(&format!("wget -q -O - http://10.0.2.2:{}/ | md5sum", port));
    assert!(st == exited(0) && out.contains(md5), "{} {}", md5, out);
    let (st, out) = sh("wget -q -O - http://10.0.2.2:1/ 2>&1; ip link set eth0 address 52:54:00:12:34:99 && ip link show eth0 && ping -c 1 10.0.2.2");
    assert!(st == exited(0) && out.contains("52:54:00:12:34:99"), "{}", out);
}

#[test_case]
fn network_cable() {
    let link = || kellos::net::with(|n| Ok(n.iface_by_name("eth0").unwrap().link)).unwrap();
    assert!(link());
    host("link off");
    assert!(wait_for(5, || !link()), "still up");
    host("link on");
    assert!(wait_for(5, link), "still down");
}

#[test_case]
fn port_to_the_host() {
    // Echoed in capitals; much more than one buffer.
    let f = open("/dev/virtio-ports/org.kellos.test", vfs::O_RDWR);
    let root = vfs::mount::root_path();
    assert_eq!(vfs::namei::open(&root, &root, "/dev/virtio-ports/org.kellos.test", vfs::O_RDWR, 0).err(), Some(kellos::syscall::errno::EBUSY));
    let text: Vec<u8> = (0..200_000).map(|i| b'a' + (i % 23) as u8).collect();
    let (mut sent, mut got, mut b) = (0, Vec::new(), vec![0u8; 8192]);
    assert!(wait_for(20, || {
        if sent < text.len() { if let Ok(n) = f.write(&text[sent..]) { sent += n; } }
        while let Ok(n) = f.read(&mut b) { if n == 0 { break; } got.extend_from_slice(&b[..n]); }
        got.len() >= text.len()
    }), "{} sent, {} back", sent, got.len());
    assert!(got == text.to_ascii_uppercase());
}

#[test_case]
fn terminal_on_the_host() {
    // A shell with /dev/hvc0 as its controlling terminal, used from the host.
    let pid = process::spawn("/bin/sh", &["sh", "-c", "exec setsid -c sh -i </dev/hvc0 >/dev/hvc0 2>&1"]).unwrap();
    host("hvc echo $((6 * 7))-from-$(tty)");
    assert_eq!(ask("seen 42-from-/dev/hvc0"), "yes");
    // ^C reaches what runs in it.
    host("hvc sleep 1000; echo interrupted=$?");
    kellos::timer::msleep(500);
    host("hvc \u{3}");
    host("hvc echo still-$((1 + 1))-here");
    assert_eq!(ask("seen still-2-here"), "yes");
    host("hvc exit");
    assert!(process::wait_blocking(pid) >= 0);
}

fn events(f: &vfs::file::FileRef, want: &[(u16, u16, i32)]) {
    let parse = |b: &[u8]| -> Vec<(u16, u16, i32)> {
        b.chunks_exact(24).map(|e| (u16::from_le_bytes([e[16], e[17]]), u16::from_le_bytes([e[18], e[19]]), i32::from_le_bytes([e[20], e[21], e[22], e[23]])))
            .filter(|e| e.0 != 0).collect()
    };
    let all = read_until(f, |b| parse(b).len() >= want.len());
    assert_eq!(parse(&all), want);
}

#[test_case]
fn keyboard_mouse_and_tablet() {
    input::flush_nodes();
    let node = |name: &str| {
        let d = input::devices();
        let m = d.iter().find(|d| d.1 == name).unwrap_or_else(|| panic!("no {}: {:?}", name, d)).0;
        open(&format!("/dev/input/event{}", m), vfs::O_RDONLY)
    };
    let (k, m, t) = (node("QEMU Virtio Keyboard"), node("QEMU Virtio Mouse"), node("QEMU Virtio Tablet"));
    let mice = open("/dev/input/mice", vfs::O_RDONLY);
    host("key x");
    events(&k, &[(EV_KEY, 45, 1), (EV_KEY, 45, 0)]);
    host("rel 7 -3");
    events(&m, &[(EV_REL, REL_X, 7), (EV_REL, REL_Y, -3)]);
    let p = read_until(&mice, |b| b.len() >= 3);
    assert_eq!((p[1] as i8, p[2] as i8), (7, 3)); // PS/2: up is positive
    host("abs 16384 8192");
    events(&t, &[(EV_ABS, ABS_X, 16384), (EV_ABS, ABS_Y, 8192)]);
    host("btn 1");
    host("btn 0");
    events(&t, &[(EV_KEY, BTN_LEFT, 1), (EV_KEY, BTN_LEFT, 0)]);
    // The console gets what is typed.
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn_foreground("/bin/sh", &["sh", "-c", "read a; echo \"<$a>\""]).unwrap();
    for c in ["h", "i", "up", "ret"] { if c != "up" { host(&format!("key {}", c)); } }
    process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    let out = String::from_utf8_lossy(&out).into_owned();
    assert!(out.contains("hi>"), "{:?}", out);
}

#[test_case]
fn balloon_takes_and_gives_back() {
    let free = || kellos::frame::stats().free_frames;
    let before = free();
    host("balloon 768");
    assert!(wait_for(60, || balloon::PAGES.load(Ordering::Relaxed) == (256 << 20) / 4096), "{} pages", balloon::PAGES.load(Ordering::Relaxed));
    assert!(before - free() > 60_000, "{} -> {} free frames", before, free());
    // More than there is: it stops short, and the system still runs.
    host("balloon 16");
    assert!(wait_for(60, || balloon::TARGET.load(Ordering::Relaxed) > 250_000));
    kellos::timer::msleep(3000);
    assert!(free() >= 4096, "only {} frames left", free());
    assert_eq!(sh("echo alive").1, "alive\n");
    host("balloon 1024");
    assert!(wait_for(60, || balloon::PAGES.load(Ordering::Relaxed) == 0));
    assert!(free() + 4096 > before, "{} -> {} free frames", before, free());
}

#[test_case]
fn screen() {
    let i = kellos::fbcon::info().expect("no framebuffer");
    assert!(kellos::fbcon::in_ram());
    let f = open("/dev/fb0", vfs::O_WRONLY);
    // A box at the top left: blue, green, red, unused.
    let row: Vec<u8> = [0x30, 0x20, 0xC0, 0].repeat(64);
    kellos::fbcon::set_graphics(true);
    for y in 0..64u64 { f.pwrite(&row, y * i.pitch as u64).unwrap(); }
    let n = gpu::FRAMES.load(Ordering::Relaxed);
    assert!(wait_for(5, || gpu::FRAMES.load(Ordering::Relaxed) >= n + 1));
    kellos::timer::msleep(100);
    assert_eq!(ask("pixel 10 10"), format!("{}x{} c02030", i.width, i.height));
    // A program drawing through a mapping is seen too.
    let (st, out) = sh("fbtest");
    assert!(st == exited(0), "{}", out);
    kellos::timer::msleep(100);
    assert_eq!(ask("pixel 200 20"), format!("{}x{} 11aa55", i.width, i.height));
    kellos::fbcon::set_graphics(false);
    kellos::timer::msleep(100);
    assert!(!ask("pixel 200 20").ends_with("11aa55"), "the console isn't back");
    // With nothing drawn and the mapping remembered it goes on, at most 60 a second.
    let n = gpu::FRAMES.load(Ordering::Relaxed);
    kellos::timer::msleep(1000);
    let n = gpu::FRAMES.load(Ordering::Relaxed) - n;
    serial_println!("[test] {} frames a second", n);
    assert!(n > 5 && n < 70);
}

/// A shell command that must succeed; its output.
fn ok(cmd: &str) -> String {
    let (st, out) = sh(cmd);
    assert!(st == exited(0), "{}\n{}", cmd, out);
    out
}

/// Mount the host's directory `tag` and go there.
fn share(tag: &str) -> String { ok(&format!("mkdir -p /tmp/{tag} && {{ grep -q ' /tmp/{tag} ' /proc/mounts || mount -t 9p -o trans=virtio,version=9p2000.L {tag} /tmp/{tag}; }}")) }

#[test_case]
fn shared_directory() {
    share("share");
    // From here to there,
    ok("cd /tmp/share && echo hello > a && mkdir -p d/e && echo deep > d/e/f && ln -s d/e/f link && ln a hard && cat link && ls -la && df . && stat a");
    assert_eq!(ask("sh cat a d/e/f; ls; stat -c %h a"), "hello deep a d hard link 2");
    // and from there to here: new names, names looked for before, other contents.
    assert!(sh("cat /tmp/share/new").0 != exited(0));
    ask("sh echo from the host > new; echo changed by the host > a; rm link; mkdir hostdir; touch hostdir/x");
    let out = ok("cd /tmp/share && cat new a hard && ls --color=never hostdir && ! ls link 2>/dev/null");
    assert_eq!(out, "from the host\nchanged by the host\nchanged by the host\nx\n");
    // Renaming, also over something, and a file open while its name goes.
    ok("cd /tmp/share && mv new d/moved && mv d/moved a && cat a && exec 3<a && rm a && cat <&3 && ! ls a 2>/dev/null && rmdir hostdir 2>/dev/null; rm -r hostdir d hard && test -z \"$(ls)\"");
    assert_eq!(ask("sh ls -A"), "-");
    // Owner and mode: kept in extended attributes there.
    let out = ok("cd /tmp/share && umask 027 && echo x > o && chown 12:34 o && stat -c '%u %g %a' o && chmod 4711 o && stat -c '%u %g %a' o && touch -d '2001-02-03 04:05:06' o && stat -c %Y o; rm o");
    assert!(out.starts_with("12 34 640\n12 34 4711\n981173106"), "{}", out);
    // Errors come through.
    assert!(ok("cd /tmp/share && mkdir x && touch x/y && rmdir x 2>&1; rm -r x").contains("not empty"));
    ok("umount /tmp/share");
    assert!(sh("mount -t 9p nosuchtag /tmp/share").0 != exited(0));
}

#[test_case]
fn shared_directory_big_files() {
    share("share");
    let out = ok("cd /tmp/share && dd if=/dev/urandom of=big bs=100k count=200 2>/dev/null && md5sum < big && sync && wc -c < big");
    let md5 = out.split(' ').next().unwrap();
    assert!(ask("sh md5sum big").starts_with(md5) && out.contains("20480000"));
    // Written there, read here; appended to, cut, with holes.
    let there = ask("sh head -c 5000001 /dev/urandom > big; md5sum < big");
    assert!(ok("md5sum < /tmp/share/big").starts_with(there.split(' ').next().unwrap()));
    ok("cd /tmp/share && echo -n 1 > s && echo -n 2 >> s && dd if=/dev/zero of=s bs=1 seek=100000 count=1 conv=notrunc 2>/dev/null && truncate -s 100000 s && rm big");
    assert_eq!(ask("sh stat -c %s s; head -c 2 s; echo; tr -d '\\0' < s | wc -c"), "100000 12 2");
    // Many names in one directory.
    ok("cd /tmp/share && mkdir many && cd many && for i in $(seq 1 700); do : > file-with-a-longer-name-$i; done && test $(ls | wc -l) = 700 && test $(ls | sort -u | wc -l) = 700 && cd .. && rm -r many s");
    assert_eq!(ask("sh ls -A"), "-");
}

#[test_case]
fn shared_directory_programs_and_mappings() {
    share("share");
    // A program running from there.
    assert_eq!(ok("cp /bin/busybox /tmp/share/busybox && /tmp/share/busybox echo it runs; rm /tmp/share/busybox"), "it runs\n");
    // Changed through a mapping: seen by read() here and by the host after the close.
    let out = ok("cd /tmp/share && dd if=/dev/zero of=m bs=4096 count=3 2>/dev/null && maptest m && cat m | tr -d '\\0'");
    assert_eq!(out.trim(), "written through a mapping");
    assert_eq!(ask("sh tr -d '\\0' < m; stat -c %s m"), "written through a mapping12288");
    // Changed there: a new mapping has it.
    ask("sh printf 'by the host' > m");
    assert_eq!(ok("maptest -r /tmp/share/m; rm /tmp/share/m").trim(), "by the host");
}

#[test_case]
fn shared_directory_of_one_user() {
    // Ownership can't be given away there, which mustn't keep files from being made.
    share("plain");
    ok("cd /tmp/plain && echo x > f && mkdir d && ln -s f l && cat l && rm -r f d l");
    // Mounts on top of its directories stay.
    ok("mkdir /tmp/plain/on && mount -t tmpfs none /tmp/plain/on && touch /tmp/plain/on/there && ls /tmp/plain/on | grep there && umount /tmp/plain/on && test -z \"$(ls /tmp/plain/on)\" && rmdir /tmp/plain/on");
    ok("umount /tmp/plain");
}

#[test_case]
fn sound() {
    // tools/wavcheck.py looks for the tones in what the host recorded.
    let out = ok("cat /proc/asound/cards; sndtest info && sndtest mixer && sndtest busy && sndtest xrun");
    assert!(out.contains("VirtIO sound") && !out.contains("FAIL"), "{}", out);
    for t in ["alsa 1000 700", "alsa 1500 700 mmap", "oss 2500 700"] {
        let out = ok(&format!("sndtest {}", t));
        assert!(!out.contains("FAIL"), "{}", out);
    }
}

#[test_case]
fn sockets_to_the_host() {
    if kellos::drivers::virtio::vsock::cid() == 0 { serial_println!("[test] no vsock device, skipped"); return; }
    let port = ask("vsock-echo");
    assert_eq!(ok(&format!("vsocktest connect {} 3000000", port)), "ok 3000000\n");
    ok(&format!("for i in 1 2 3 4 5 6; do vsocktest connect {port} 70000 & done; wait; vsocktest connect {port} 0"));
    ok("vsocktest refused 999");
    let pid = process::spawn("/usr/bin/vsocktest", &["vsocktest", "listen", "5000"]).unwrap();
    kellos::timer::msleep(300);
    assert_eq!(ask("vsock-send 5000 2000000"), "same");
    assert_eq!(process::wait_blocking(pid), exited(0));
}
