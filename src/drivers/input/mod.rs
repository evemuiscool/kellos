//! Keyboards and mice, and the input layer that hands mouse events to user space the
//! Linux way.
//!
//! - ps2.rs: the 8042 controller and its keyboard; psmouse.rs: the mouse on its aux
//!   port; kbd.rs: keyboards (PS/2 and USB) as evdev devices, next to the console.
//! - Input layer (this file): drivers `register` a device (name, ids, the event codes it
//!   can send) and get a `Handle`; they report one frame at a time (`Handle::report`,
//!   or `report_mouse` for the usual buttons + motion + wheel), the layer appends the
//!   EV_SYN/SYN_REPORT. Two "handlers" read the frames, as in Linux:
//!   - evdev.rs: /dev/input/eventN (character major 13, minor 64 + N), one node per
//!     device: `struct input_event` records, ioctls to describe the device;
//!   - mousedev.rs: /dev/input/mice (13:63), every mouse merged into one stream of
//!     PS/2 packets (3 bytes, or 4 after the ImPS/2 / Explorer sample-rate knock).
//!
//! Design:
//! - Everything lives under one IRQ-saving spinlock (`STATE`): devices, evdev clients and
//!   mice clients. Reports come from the PS/2 interrupt and from the xHCI event work
//!   (under its controller lock), so nothing under `STATE` may sleep, allocate on the
//!   report path, or touch user memory: client queues are allocated at open() with
//!   their full capacity, readers copy events out to the stack and write user memory
//!   after unlocking. Waiters are woken after the lock is dropped.
//! - Readers sleep on the device's wait queue (evdev) or `mousedev::MICE_WQ`; poll and
//!   select use the same queues (`FileOps::poll_queues`).
//! - Device nodes are made and removed by a work item (`NODE_WORK`), since devfs may
//!   sleep and drivers register under spinlocks. Before the workers run (early boot),
//!   `init` makes the nodes of the devices already registered itself.
//! - Like Linux's input core: key events that don't change the key state and zero
//!   relative motion are dropped; a frame with nothing left is not sent at all. When a
//!   device goes away its held buttons are released first (so /dev/input/mice doesn't
//!   keep a button down), then its readers get ENODEV and poll reports POLLHUP.
//! - Minors are reused (lowest free), but each registration has a unique id, so a file
//!   still open on an unplugged mouse never sees the events of a new one.
pub mod evdev;
pub mod kbd;
pub mod mousedev;
pub mod ps2;
pub mod psmouse;

use crate::sync::{SpinLock, WaitQueue};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;

/// Linux's input character major: /dev/input/mice is minor 63, eventN 64 + N.
pub const INPUT_MAJOR: u32 = 13;
pub const MICE_MINOR: u32 = 63;
pub const EVDEV_MINOR_BASE: u32 = 64;
/// Input devices at once (Linux's evdev has 32 static minors too).
pub const MAX_DEVICES: usize = 32;

// Event types (linux/input-event-codes.h).
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const EV_MSC: u16 = 0x04;
pub const EV_SW: u16 = 0x05;
pub const EV_LED: u16 = 0x11;
pub const EV_SND: u16 = 0x12;
pub const EV_REP: u16 = 0x14;
pub const EV_FF: u16 = 0x15;
pub const SYN_REPORT: u16 = 0;
pub const SYN_DROPPED: u16 = 3;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_MAX: u16 = 0x3f;
pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;
pub const KEY_MAX: u16 = 0x2ff;
pub const REL_MAX: u16 = 0x0f;
pub const BUS_USB: u16 = 0x03;
pub const BUS_I8042: u16 = 0x11;

/// u64 words in a key bitmap (KEY_MAX + 1 bits).
pub(crate) const KEY_LONGS: usize = (KEY_MAX as usize + 1) / 64;

/// Mouse buttons in report order (bit n of `MouseReport::buttons`): HID boot order,
/// which PS/2 shares for the first three.
pub const MOUSE_BUTTONS: [u16; 5] = [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA];

/// `struct input_id`.
#[derive(Clone, Copy, Default, Debug)]
#[repr(C)]
pub struct InputId { pub bustype: u16, pub vendor: u16, pub product: u16, pub version: u16 }

/// What a driver tells the layer about a device.
pub struct DeviceInfo {
    pub name: String,
    /// Where it is plugged in ("isa0060/serio1/input0", "usb-xhci0-2.1/input0").
    pub phys: String,
    pub id: InputId,
    /// EV_KEY codes it can send.
    pub keys: &'static [u16],
    /// EV_REL codes it can send.
    pub rels: &'static [u16],
    /// EV_ABS axes it has (tablets).
    pub abs: Vec<AbsAxis>,
}

/// An absolute axis: its code, then `struct input_absinfo` with the current value.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct AbsAxis { pub code: u16, pub value: i32, pub min: i32, pub max: i32, pub fuzz: i32, pub flat: i32, pub res: i32 }

/// The screen size absolute positions are turned into motion on for /dev/input/mice
/// (Linux's mousedev defaults).
const MICE_SCREEN: [i64; 2] = [1024, 768];

impl AbsAxis {
    /// Motion on the screen, `size` pixels long, when the value becomes `v`.
    fn motion(&self, v: i32, size: i64) -> i32 {
        let range = (self.max as i64 - self.min as i64).max(1);
        let at = |v: i32| (v as i64 - self.min as i64) * size / range;
        (at(v) - at(self.value)) as i32
    }
}

/// One queued event. The time is the monotonic clock; readers convert it to the clock
/// they asked for (EVIOCSCLOCKID).
#[derive(Clone, Copy, Default)]
pub(crate) struct Event { pub time_ns: u64, pub ty: u16, pub code: u16, pub value: i32 }

pub(crate) struct Dev {
    pub uid: u64,
    pub info: DeviceInfo,
    pub keybits: [u64; KEY_LONGS],
    pub relbits: u64,
    /// Keys (buttons) held down now.
    pub keystate: [u64; KEY_LONGS],
    /// The evdev client that grabbed it (EVIOCGRAB): the only one that gets events.
    pub grab: Option<u64>,
    /// Sends REL_X/REL_Y (or ABS_X/ABS_Y) and BTN_LEFT: feeds /dev/input/mice.
    pub mouse: bool,
    pub wq: Arc<WaitQueue>,
}

impl Dev {
    pub fn key_down(&self, code: u16) -> bool { self.keystate[code as usize / 64] & 1 << (code % 64) != 0 }
    fn has_key(&self, code: u16) -> bool { code <= KEY_MAX && self.keybits[code as usize / 64] & 1 << (code % 64) != 0 }
    fn has_rel(&self, code: u16) -> bool { code <= REL_MAX && self.relbits & 1 << code != 0 }
    /// Event types it sends (EVIOCGBIT(0)).
    pub fn evbits(&self) -> u64 {
        let keys = self.keybits.iter().any(|&w| w != 0);
        1 << EV_SYN | (keys as u64) << EV_KEY | ((self.relbits != 0) as u64) << EV_REL | ((!self.info.abs.is_empty()) as u64) << EV_ABS
    }
    pub fn absbits(&self) -> u64 { self.info.abs.iter().fold(0, |b, a| b | 1 << a.code) }
    /// Mouse buttons held, as `MouseReport::buttons` bits.
    fn buttons(&self) -> u8 {
        MOUSE_BUTTONS.iter().enumerate().fold(0, |b, (i, &c)| b | (self.key_down(c) as u8) << i)
    }
}

pub(crate) struct State {
    pub devs: [Option<Dev>; MAX_DEVICES],
    pub clients: Vec<evdev::Client>,
    pub mice: Vec<mousedev::Client>,
    next_id: u64,
}

impl State {
    pub fn next_id(&mut self) -> u64 { self.next_id += 1; self.next_id }
    pub fn dev_by_uid(&self, uid: u64) -> Option<&Dev> { self.devs.iter().flatten().find(|d| d.uid == uid) }
    /// Buttons held on all mice together (what /dev/input/mice reports).
    fn mice_buttons(&self) -> u8 { self.devs.iter().flatten().filter(|d| d.mouse && d.grab.is_none()).fold(0, |b, d| b | d.buttons()) }
}

pub(crate) static STATE: SpinLock<State> = SpinLock::new(State {
    devs: [const { None }; MAX_DEVICES], clients: Vec::new(), mice: Vec::new(), next_id: 0,
});

/// A registered device, as its driver holds it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Handle { uid: u64, minor: u32 }

/// One report of a mouse: motion (evdev directions: +x right, +y down), wheel (+ up,
/// away from the user) and the buttons held (bit n = `MOUSE_BUTTONS[n]`).
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct MouseReport { pub dx: i32, pub dy: i32, pub wheel: i32, pub buttons: u8 }

/// Frames longer than this are cut (no driver comes close).
const MAX_FRAME: usize = 16;

impl Handle {
    /// The N of /dev/input/eventN.
    pub fn minor(&self) -> u32 { self.minor }

    /// Report one frame: (type, code, value) events; SYN_REPORT is added. Any context
    /// (interrupt handlers included); doesn't allocate or sleep.
    pub fn report(&self, events: &[(u16, u16, i32)]) {
        let now = crate::time::monotonic_ns();
        let mut frame = [Event::default(); MAX_FRAME + 1];
        let mut n = 0;
        let (mut rel, mut keys_changed) = ([0i32; 3], false);
        let (wq, mice) = {
            let mut st = STATE.lock();
            let st = &mut *st;
            let Some(d) = st.devs[self.minor as usize].as_mut().filter(|d| d.uid == self.uid) else { return };
            for &(ty, code, value) in events {
                if n == MAX_FRAME { break; }
                let keep = match ty {
                    EV_REL => value != 0 && d.has_rel(code),
                    EV_ABS => match d.info.abs.iter_mut().find(|a| a.code == code) {
                        Some(a) if a.value != value => {
                            if let Some(&size) = MICE_SCREEN.get(code as usize) { rel[code as usize] += a.motion(value, size); }
                            a.value = value;
                            true
                        }
                        _ => false,
                    },
                    // Autorepeat: only for a key that is down.
                    EV_KEY if value == 2 => d.has_key(code) && d.key_down(code),
                    EV_KEY if d.has_key(code) => {
                        let down = value != 0;
                        if d.key_down(code) == down { false } else {
                            d.keystate[code as usize / 64] ^= 1 << (code % 64);
                            keys_changed = true;
                            true
                        }
                    }
                    _ => false,
                };
                if !keep { continue; }
                if ty == EV_REL {
                    match code { REL_X => rel[0] += value, REL_Y => rel[1] += value, REL_WHEEL => rel[2] += value, _ => {} }
                }
                frame[n] = Event { time_ns: now, ty, code, value: if ty == EV_KEY && value != 2 { (value != 0) as i32 } else { value } };
                n += 1;
            }
            if n == 0 { return; }
            frame[n] = Event { time_ns: now, ty: EV_SYN, code: SYN_REPORT, value: 0 };
            n += 1;
            let (uid, grab, is_mouse) = (d.uid, d.grab, d.mouse);
            let wq = d.wq.clone();
            for c in st.clients.iter_mut().filter(|c| c.dev_uid == uid && grab.is_none_or(|g| g == c.id)) {
                c.push_frame(&frame[..n]);
            }
            // /dev/input/mice: PS/2 directions (+y up, +wheel down).
            let mut mice = false;
            if is_mouse && grab.is_none() && (rel != [0; 3] || keys_changed) {
                let buttons = st.mice_buttons();
                for m in st.mice.iter_mut() { m.feed(rel[0], -rel[1], -rel[2], buttons); }
                mice = !st.mice.is_empty();
            }
            (wq, mice)
        };
        wq.wake_all();
        if mice { mousedev::MICE_WQ.wake_all(); }
    }

    /// An evdev client has grabbed it (EVIOCGRAB): it alone gets the events.
    pub fn grabbed(&self) -> bool {
        STATE.lock().devs[self.minor as usize].as_ref().is_some_and(|d| d.uid == self.uid && d.grab.is_some())
    }

    /// Report a mouse's state: buttons first, then motion and wheel, then SYN_REPORT
    /// (the order Linux's mouse drivers use).
    pub fn report_mouse(&self, r: MouseReport) {
        let mut ev = [(0u16, 0u16, 0i32); 8];
        for (i, &code) in MOUSE_BUTTONS.iter().enumerate() { ev[i] = (EV_KEY, code, (r.buttons >> i & 1) as i32); }
        ev[5] = (EV_REL, REL_X, r.dx);
        ev[6] = (EV_REL, REL_Y, r.dy);
        ev[7] = (EV_REL, REL_WHEEL, r.wheel);
        self.report(&ev);
    }
}

/// Register a device: it gets the lowest free /dev/input/eventN. None when all
/// `MAX_DEVICES` are taken. Process context (allocates); may be called under
/// spinlocks (the node is made by a work item).
pub fn register(mut info: DeviceInfo) -> Option<Handle> {
    info.abs.retain(|a| a.code <= ABS_MAX);
    let mut keybits = [0u64; KEY_LONGS];
    for &k in info.keys.iter().filter(|&&k| k <= KEY_MAX) { keybits[k as usize / 64] |= 1 << (k % 64); }
    let relbits = info.rels.iter().filter(|&&r| r <= REL_MAX).fold(0u64, |b, &r| b | 1 << r);
    let has_abs = |c| info.abs.iter().any(|a| a.code == c);
    let moves = relbits & (1 << REL_X | 1 << REL_Y) == (1 << REL_X | 1 << REL_Y) || (has_abs(ABS_X) && has_abs(ABS_Y));
    let mouse = moves && keybits[BTN_LEFT as usize / 64] & 1 << (BTN_LEFT % 64) != 0;
    let wq = Arc::new(WaitQueue::new());
    let name = info.name.clone();
    let h = {
        let mut st = STATE.lock();
        let minor = st.devs.iter().position(|d| d.is_none())?;
        let uid = st.next_id();
        st.devs[minor] = Some(Dev { uid, info, keybits, relbits, keystate: [0; KEY_LONGS], grab: None, mouse, wq });
        Handle { uid, minor: minor as u32 }
    };
    crate::serial_println!("[input] event{}: {}", h.minor, name);
    nodes_changed();
    Some(h)
}

/// The device is gone (unplugged): held buttons are released, its readers get ENODEV
/// and its node goes away. Any non-interrupt context.
pub fn unregister(h: Handle) {
    // Release held keys through the normal path, so /dev/input/mice sees it too.
    let held: Vec<u16> = {
        let st = STATE.lock();
        match st.devs[h.minor as usize].as_ref().filter(|d| d.uid == h.uid) {
            Some(d) => (0..=KEY_MAX).filter(|&k| d.key_down(k)).collect(),
            None => return,
        }
    };
    for k in held { h.report(&[(EV_KEY, k, 0)]); }
    let dev = {
        let mut st = STATE.lock();
        let d = st.devs[h.minor as usize].take_if(|d| d.uid == h.uid);
        // Its clients stay until closed; they now read ENODEV.
        d
    };
    if let Some(d) = dev {
        crate::serial_println!("[input] event{}: {} removed", h.minor, d.info.name);
        d.wq.wake_all();
    }
    nodes_changed();
}

/// Registered devices: (N of eventN, name, phys).
pub fn devices() -> Vec<(u32, String, String)> {
    let st = STATE.lock();
    st.devs.iter().enumerate().filter_map(|(i, d)| d.as_ref().map(|d| (i as u32, d.info.name.clone(), d.info.phys.clone()))).collect()
}

/// Open evdev files on /dev/input/event`minor` (tests use it to know a reader is
/// waiting).
pub fn clients(minor: u32) -> usize {
    let st = STATE.lock();
    let Some(uid) = st.devs.get(minor as usize).and_then(|d| d.as_ref()).map(|d| d.uid) else { return 0 };
    st.clients.iter().filter(|c| c.dev_uid == uid).count()
}

/// Open /dev/input/mice files.
pub fn mice_clients() -> usize { STATE.lock().mice.len() }

/// Set up the layer: the character driver, /dev/input/mice, and the PS/2 mouse if the
/// 8042 probe found one. Needs the heap; called with the built-in character drivers
/// (vfs::chrdev::init). Idempotent.
pub fn init() {
    static DONE: spin::Once<()> = spin::Once::new();
    DONE.call_once(|| {
        let _ = crate::vfs::chrdev::register(INPUT_MAJOR, "input", open_minor);
        let _ = crate::vfs::devfs::add_char_node("input/mice", 0o660, INPUT_MAJOR, MICE_MINOR);
        kbd::register_ps2();
        psmouse::register();
        sync_nodes();
    });
}

fn open_minor(minor: u32) -> crate::vfs::Result<Arc<dyn crate::vfs::file::FileOps>> {
    match minor {
        MICE_MINOR => mousedev::open(),
        m if m >= EVDEV_MINOR_BASE && m < EVDEV_MINOR_BASE + MAX_DEVICES as u32 => evdev::open(m - EVDEV_MINOR_BASE),
        _ => Err(crate::syscall::errno::ENODEV),
    }
}

// ---------- device nodes ----------

/// eventN nodes that exist in /dev/input.
static MADE: crate::sync::Mutex<Vec<u32>> = crate::sync::Mutex::new(Vec::new());

fn node_work() -> &'static crate::workqueue::Work {
    static W: spin::Once<crate::workqueue::Work> = spin::Once::new();
    W.call_once(|| crate::workqueue::Work::new("input-nodes", sync_nodes))
}

fn nodes_changed() { node_work().queue(); }

/// Make /dev/input/eventN for every device and remove the nodes of devices gone.
/// Process context, no locks held (devfs may sleep).
fn sync_nodes() {
    let want: Vec<u32> = STATE.lock().devs.iter().enumerate().filter(|(_, d)| d.is_some()).map(|(i, _)| i as u32).collect();
    let mut made = MADE.lock();
    for &m in made.iter().filter(|m| !want.contains(m)) {
        crate::vfs::devfs::remove_node(&alloc::format!("input/event{}", m));
    }
    made.retain(|m| want.contains(m));
    let missing: Vec<u32> = want.iter().copied().filter(|m| !made.contains(m)).collect();
    for m in missing {
        let name = alloc::format!("input/event{}", m);
        match crate::vfs::devfs::add_char_node(&name, 0o660, INPUT_MAJOR, EVDEV_MINOR_BASE + m) {
            Ok(()) => made.push(m),
            Err(e) => crate::serial_println!("[input] /dev/{}: error {}", name, e),
        }
    }
}

/// Wait until the node work has run (tests: the nodes match the devices).
pub fn flush_nodes() { crate::workqueue::flush_workqueue(); }

/// /proc/input: like Linux's /proc/bus/input/devices.
pub fn describe() -> String {
    let st = STATE.lock();
    let mut s = String::new();
    for (i, d) in st.devs.iter().enumerate() {
        let Some(d) = d else { continue };
        let id = d.info.id;
        let _ = writeln!(s, "I: Bus={:04x} Vendor={:04x} Product={:04x} Version={:04x}", id.bustype, id.vendor, id.product, id.version);
        let _ = writeln!(s, "N: Name=\"{}\"", d.info.name);
        let _ = writeln!(s, "P: Phys={}", d.info.phys);
        let _ = writeln!(s, "H: Handlers={}event{}", if d.mouse { "mice " } else { "" }, i);
        let _ = writeln!(s, "B: EV={:x}", d.evbits());
        // Bitmaps as Linux prints them: words from the highest non-zero one down.
        let top = d.keybits.iter().rposition(|&w| w != 0);
        if let Some(top) = top {
            let _ = write!(s, "B: KEY=");
            for w in (0..=top).rev() { let _ = write!(s, "{:x}{}", d.keybits[w], if w == 0 { "\n" } else { " " }); }
        }
        if d.relbits != 0 { let _ = writeln!(s, "B: REL={:x}", d.relbits); }
        if d.absbits() != 0 { let _ = writeln!(s, "B: ABS={:x}", d.absbits()); }
        s.push('\n');
    }
    s
}

#[test_case]
fn frames_drop_unchanged_keys_and_zero_motion() {
    static KEYS: [u16; 3] = [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE];
    static RELS: [u16; 3] = [REL_X, REL_Y, REL_WHEEL];
    let h = register(DeviceInfo { name: String::from("test mouse"), phys: String::new(), id: InputId::default(), keys: &KEYS, rels: &RELS, abs: Vec::new() }).unwrap();
    // A fake client to look at the queue.
    let id = { let mut st = STATE.lock(); let id = st.next_id(); st.clients.push(evdev::Client::new(id, h.uid, 8)); id };
    h.report_mouse(MouseReport { dx: 3, dy: 0, wheel: 0, buttons: 1 });
    h.report_mouse(MouseReport { dx: 0, dy: 0, wheel: 0, buttons: 1 }); // nothing new: no frame
    h.report(&[(EV_KEY, BTN_SIDE, 1)]); // not a capability: dropped
    let got: Vec<(u16, u16, i32)> = {
        let mut st = STATE.lock();
        let c = st.clients.iter_mut().find(|c| c.id == id).unwrap();
        core::iter::from_fn(|| c.pop()).map(|e| (e.ty, e.code, e.value)).collect()
    };
    assert_eq!(got, alloc::vec![(EV_KEY, BTN_LEFT, 1), (EV_REL, REL_X, 3), (EV_SYN, SYN_REPORT, 0)]);
    // Overflow: the queue is emptied and SYN_DROPPED queued, then the new frame.
    for _ in 0..4 { h.report_mouse(MouseReport { dx: 1, dy: 1, wheel: 0, buttons: 1 }); }
    let first = { let mut st = STATE.lock(); let c = st.clients.iter_mut().find(|c| c.id == id).unwrap(); c.pop().unwrap() };
    assert_eq!((first.ty, first.code), (EV_SYN, SYN_DROPPED));
    STATE.lock().clients.retain(|c| c.id != id);
    unregister(h);
    assert!(devices().iter().all(|d| d.1 != "test mouse"));
}

#[test_case]
fn tablets_report_changes_and_move_the_mice() {
    static KEYS: [u16; 1] = [BTN_LEFT];
    let axis = |code| AbsAxis { code, min: 0, max: 32767, ..AbsAxis::default() };
    let h = register(DeviceInfo { name: String::from("test tablet"), phys: String::new(), id: InputId::default(), keys: &KEYS, rels: &[],
        abs: alloc::vec![axis(ABS_X), axis(ABS_Y)] }).unwrap();
    let id = { let mut st = STATE.lock(); let id = st.next_id(); st.clients.push(evdev::Client::new(id, h.uid, 16)); id };
    h.report(&[(EV_ABS, ABS_X, 16384), (EV_ABS, ABS_Y, 0), (EV_ABS, 5, 1)]); // Y unchanged, no axis 5
    h.report(&[(EV_ABS, ABS_X, 16384)]); // nothing new: no frame
    let got: Vec<(u16, u16, i32)> = {
        let mut st = STATE.lock();
        assert!(st.dev_by_uid(h.uid).unwrap().mouse);
        assert_eq!(st.dev_by_uid(h.uid).unwrap().evbits(), 1 << EV_SYN | 1 << EV_KEY | 1 << EV_ABS);
        let c = st.clients.iter_mut().find(|c| c.id == id).unwrap();
        core::iter::from_fn(|| c.pop()).map(|e| (e.ty, e.code, e.value)).collect()
    };
    assert_eq!(got, alloc::vec![(EV_ABS, ABS_X, 16384), (EV_SYN, SYN_REPORT, 0)]);
    assert_eq!(axis(ABS_X).motion(32767, 1024), 1024);
    STATE.lock().clients.retain(|c| c.id != id);
    unregister(h);
}
