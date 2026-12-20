//! Mice: the input layer, /dev/input/eventN (evdev) and /dev/input/mice (mousedev), with
//! q35's PS/2 mouse, a USB mouse on root port 1 and another behind a hub on port 2
//! (tools/runner.sh, mouse*). tools/qmp-mouse.py moves them: the test writes its commands
//! to the debugcon port 0xE9. user/c/mousetest reads the events; it opens a second file
//! on the device when it is ready, and the test waits for that before moving anything.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::drivers::input::{self, psmouse};
use kellos::drivers::usb;
use kellos::process::{self, exited};
use kellos::task::keyboard;
use kellos::{entry_point, programs, serial_println, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    keyboard::init();
    serial_println!("[test] usb: {}", usb::init());
    // The xHCI event ring and the device nodes are serviced by work items.
    process::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn exists(path: &str) -> bool {
    let root = vfs::mount::root_path();
    vfs::namei::lookup_path(&root, &root, path, vfs::namei::FOLLOW).is_ok()
}

/// A line to tools/qmp-mouse.py.
fn ctl(cmd: &str) {
    for b in cmd.bytes().chain(core::iter::once(b'\n')) {
        unsafe { x86_64::instructions::port::Port::<u8>::new(0xe9).write(b) };
    }
    // QEMU's mouse queues are short (16 entries): let the guest take each event. "key"
    // is a press, 50 ms, a release: wait for the release too.
    kellos::timer::msleep(if cmd.starts_with("key") { 150 } else { 30 });
}

/// Wait (up to `secs`) until `f` holds, sleeping between checks so the workers run.
fn wait_for(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = kellos::time::tsc_deadline_ms(secs * 1000);
    while !kellos::time::tsc_passed(end) {
        if f() { return true; }
        kellos::timer::msleep(5);
    }
    f()
}

fn start_capture() {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
}

fn take_capture() -> String {
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    String::from_utf8(out).unwrap()
}

/// Run mousetest with `args`; once `ready` holds (it has opened its second file), call
/// `act`. Returns (wait status, output).
fn mousetest(args: &[&str], ready: impl FnMut() -> bool, act: impl FnOnce()) -> (i32, String) {
    run("mousetest", args, ready, act)
}

fn run(prog: &str, args: &[&str], ready: impl FnMut() -> bool, act: impl FnOnce()) -> (i32, String) {
    let mut argv = alloc::vec![prog];
    argv.extend_from_slice(args);
    start_capture();
    let pid = process::spawn_foreground(&format!("/usr/bin/{}", prog), &argv).expect("spawn mousetest");
    let ok = wait_for(15, ready);
    if ok { act(); }
    let st = process::wait_blocking(pid);
    let out = take_capture();
    serial_println!("mousetest {:?}: status {:#x}\n{}", args, st, out.trim_end());
    assert!(ok, "mousetest never got ready: {}", out);
    (st, out)
}

/// eventN of the device at `phys`.
fn minor(phys: &str) -> u32 {
    input::flush_nodes();
    input::devices().iter().find(|d| d.2 == phys).map(|d| d.0)
        .unwrap_or_else(|| panic!("no input device at {}: {:?}", phys, input::devices()))
}

const PS2: &str = "isa0060/serio1/input0";
const PS2_KBD: &str = "isa0060/serio0/input0";
// QEMU's xHCI puts its 4 USB 3 ports first: USB port 1 is root port 5, port 2 root port 6.
const USB0: &str = "usb-xhci0-5/input0";
const USB1: &str = "usb-xhci0-6.1/input0";

/// Every mouse, by the name tools/qmp-mouse.py knows it by.
const MICE: [(&str, &str); 3] = [("ps2", PS2), ("usb0", USB0), ("usb1", USB1)];

/// The USB mice are found by work items after `usb::init`: wait for both.
fn wait_mice() {
    assert!(wait_for(20, || usb::mice() >= 2), "{}", usb::describe());
}

/// Move, click left and right, turn the wheel 2 notches up, then click the middle
/// button (mousetest's "done").
fn gestures() {
    for _ in 0..3 { ctl("move 10 -5"); }
    for c in ["btn left 1", "btn left 0", "btn right 1", "btn right 0", "wheel 2", "btn middle 1", "btn middle 0"] {
        ctl(c);
    }
}

#[test_case]
fn three_mice_and_their_nodes() {
    wait_mice();
    assert!(psmouse::present(), "q35's PS/2 mouse");
    let d = usb::describe();
    serial_println!("{}", d);
    for (_, phys) in MICE { minor(phys); }
    let proc_input = input::describe();
    serial_println!("{}", proc_input);
    assert_eq!(proc_input.matches("H: Handlers=mice event").count(), 3, "{}", proc_input);
    assert!(proc_input.contains("I: Bus=0011"), "PS/2 (BUS_I8042): {}", proc_input);
    assert!(proc_input.contains("I: Bus=0003 Vendor=0627"), "QEMU's USB mice: {}", proc_input);
    // The nodes are in devfs.
    for (_, phys) in MICE {
        let path = format!("/dev/input/event{}", minor(phys));
        assert!(exists(&path), "{} missing", path);
    }
    assert!(exists("/dev/input/mice"));
}

#[test_case]
fn evdev_ioctls_describe_each_mouse() {
    wait_mice();
    for (_, phys) in MICE {
        let dev = format!("/dev/input/event{}", minor(phys));
        let (st, out) = mousetest(&["info", &dev], || true, || {});
        assert_eq!(st, exited(0), "{}", out);
        assert!(out.contains(&format!("phys={}", phys)), "{}", out);
        if phys != PS2 || psmouse::has_wheel() {
            assert!(out.contains("wheel=1"), "{}", out);
        }
    }
}

#[test_case]
fn evdev_reads_motion_buttons_and_wheel_from_each_mouse() {
    wait_mice();
    for (name, phys) in MICE {
        let m = minor(phys);
        let dev = format!("/dev/input/event{}", m);
        let (st, out) = mousetest(&["ev", &dev], || input::clients(m) >= 2, || {
            ctl(&format!("sel {}", name));
            gestures();
        });
        assert_eq!(st, exited(0), "{}: {}", name, out);
        // evdev: +y down, +wheel up.
        for want in ["x=30 ", "y=-15 ", "left_down=1 ", "left_up=1 ", "right_down=1 ", "right_up=1 ", "dropped=0 "] {
            assert!(out.contains(want), "{}: want {}: {}", name, want, out);
        }
        if phys != PS2 || psmouse::has_wheel() {
            assert!(out.contains("wheel=2 "), "{}: {}", name, out);
        }
    }
}

/// Events are 16 bytes in 32-bit programs, with 32-bit times.
#[test_case]
fn evdev_for_32_bit_programs() {
    if !programs::PROGRAMS.iter().any(|(n, _)| *n == "mousetest32") { serial_println!("(skipped: no mousetest32)"); return; }
    wait_mice();
    let m = minor(USB0);
    let dev = format!("/dev/input/event{}", m);
    let (st, out) = run("mousetest32", &["info", &dev], || true, || {});
    assert_eq!(st, exited(0), "{}", out);
    let (st, out) = run("mousetest32", &["ev", &dev], || input::clients(m) >= 2, || {
        ctl("sel usb0");
        gestures();
    });
    assert_eq!(st, exited(0), "{}", out);
    for want in ["x=30 ", "y=-15 ", "wheel=2 ", "left_down=1 ", "left_up=1 ", "right_down=1 ", "right_up=1 ", "dropped=0 "] {
        assert!(out.contains(want), "want {}: {}", want, out);
    }
    let (st, out) = run("mousetest32", &["poll", &dev], || input::clients(m) >= 2, || ctl("move 5 5"));
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn dev_input_mice_merges_every_mouse() {
    wait_mice();
    // Plain 3-byte packets: PS/2 directions (+y up).
    let (st, out) = mousetest(&["mice"], || input::mice_clients() >= 2, || {
        ctl("sel ps2");
        ctl("move 7 0");
        ctl("btn left 1");
        ctl("btn left 0");
        ctl("sel usb1");
        ctl("move 0 4");
        ctl("btn right 1");
        ctl("btn right 0");
        ctl("btn middle 1");
        ctl("btn middle 0");
    });
    assert_eq!(st, exited(0), "{}", out);
    for want in ["dx=7 ", "dy=-4 ", "dz=0 ", "left=1 ", "right=1 "] {
        assert!(out.contains(want), "want {}: {}", want, out);
    }
    // After the ImPS/2 knock: 4-byte packets with the wheel (+down).
    let (st, out) = mousetest(&["mice", "imps"], || input::mice_clients() >= 2, || {
        ctl("sel usb0");
        ctl("wheel 3");
        ctl("move -6 2");
        ctl("btn middle 1");
        ctl("btn middle 0");
    });
    assert_eq!(st, exited(0), "{}", out);
    for want in ["dx=-6 ", "dy=-2 ", "dz=-3 "] {
        assert!(out.contains(want), "imps: want {}: {}", want, out);
    }
}

#[test_case]
fn poll_and_select_wake_for_motion() {
    wait_mice();
    let m = minor(USB1);
    let dev = format!("/dev/input/event{}", m);
    let (st, out) = mousetest(&["poll", &dev], || input::clients(m) >= 2, || {
        ctl("sel usb1");
        ctl("move 5 5");
    });
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn ps2_keyboard_still_types_next_to_the_mouse() {
    wait_mice();
    while keyboard::try_read_char().is_some() {}
    ctl("sel ps2");
    // Mouse and keyboard bytes interleave on the 8042: neither may eat the other's.
    ctl("move 3 3");
    ctl("key q");
    ctl("move -3 -3");
    ctl("key w");
    let mut got = String::new();
    let ok = wait_for(10, || {
        while let Some(c) = keyboard::try_read_char() { got.push(c); }
        got.contains('q') && got.contains('w')
    });
    assert!(ok, "typed {:?}; {} PS/2 mouse packets, {} resyncs", got,
        psmouse::PACKETS.load(core::sync::atomic::Ordering::Relaxed),
        psmouse::RESYNCS.load(core::sync::atomic::Ordering::Relaxed));
    assert_eq!(psmouse::RESYNCS.load(core::sync::atomic::Ordering::Relaxed), 0);
}

/// Console characters typed so far (drained).
fn console_chars() -> String {
    let mut s = String::new();
    while let Some(c) = keyboard::try_read_char() { s.push(c); }
    s
}

#[test_case]
fn ps2_keyboard_reports_keys_on_evdev() {
    wait_mice();
    let m = minor(PS2_KBD);
    let dev = format!("/dev/input/event{}", m);
    console_chars();
    let (st, out) = mousetest(&["keys", &dev, "6"], || input::clients(m) >= 2, || {
        ctl("key q");
        ctl("key up"); // E0 48 / E0 C8
        ctl("key w");
    });
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("key=16:1 key=16:0 key=103:1 key=103:0 key=17:1 key=17:0"), "{}", out);
    // Not grabbed: the console got them too.
    let mut got = String::new();
    assert!(wait_for(5, || { got.push_str(&console_chars()); got.contains('q') && got.contains('w') }), "console: {:?}", got);
}

#[test_case]
fn ps2_keyboard_grab_keeps_keys_from_the_console() {
    wait_mice();
    let m = minor(PS2_KBD);
    let dev = format!("/dev/input/event{}", m);
    console_chars();
    let (st, out) = mousetest(&["keys", &dev, "2", "grab"], || input::clients(m) >= 2, || ctl("key e"));
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("key=18:1 key=18:0"), "{}", out);
    kellos::timer::msleep(200);
    assert_eq!(console_chars(), "", "a grabbed keyboard types nothing on the console");
    // Ungrabbed again: the console types.
    ctl("key r");
    let mut got = String::new();
    assert!(wait_for(5, || { got.push_str(&console_chars()); got.contains('r') }), "console: {:?}", got);
}

// Last: it unplugs usb0 (and plugs it back in).
#[test_case]
fn z_unplug_hangs_up_readers_and_replug_comes_back() {
    wait_mice();
    let m = minor(USB0);
    let dev = format!("/dev/input/event{}", m);
    let (st, out) = mousetest(&["hup", &dev], || input::clients(m) >= 2, || {
        // A button held at the unplug is released for /dev/input/mice.
        ctl("sel usb0");
        ctl("btn left 1");
        ctl("unplug usb0");
    });
    assert_eq!(st, exited(0), "{}", out);
    assert!(wait_for(10, || input::devices().iter().all(|d| d.2 != USB0)), "{:?}", input::devices());
    input::flush_nodes();
    assert!(!exists(&dev), "{} still there", dev);
    ctl("plug usb0");
    assert!(wait_for(20, || input::devices().iter().any(|d| d.2 == USB0)), "replug: {}", usb::describe());
    // The lowest free minor: the same one again, with a fresh node.
    assert_eq!(minor(USB0), m);
    let (st, out) = mousetest(&["info", &dev], || true, || {});
    assert_eq!(st, exited(0), "{}", out);
}
