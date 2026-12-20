//! WiFi: our own 802.11 station, shared by every chipset driver.
//!
//!   crypto.rs   SHA-1, AES-CCM, key derivation and wrapping
//!   frame.rs    802.11 frames, information elements, CCMP
//!   wpa.rs      the WPA2 handshakes
//!   station.rs  scanning, joining, staying connected, data frames
//!   mod.rs      this: the `Radio` trait drivers implement, a kernel thread per radio,
//!               the `wlanN` interface and /dev/wifiN (programs: user/c/wifi.c)
//!   sim.rs, ap.rs  a simulated radio and access point for tests
//!
//! The first four know nothing about the kernel and are also tested on the host, against
//! ap.rs: tools/wifi-test/run.sh.
//!
//! A radio belongs to its thread: only the thread calls the driver, so drivers need no
//! locks and may sleep (load firmware, wait for a calibration). Everyone else (the
//! network stack, /dev/wifiN) leaves frames and requests in `Shared` and wakes it.
//! Interrupt handlers only call `irq_wake`.
pub mod ap;
pub mod crypto;
pub mod frame;
pub mod sim;
pub mod station;
pub mod wpa;

use crate::net::{self, dhcp::Dhcp, iface::Iface, NetDevice};
use crate::sync::{wait_on, SpinLockNoIrq, WaitOpts, WaitQueue};
use crate::syscall::errno::*;
use crate::syscall::{copy_to_user, read_user, write_user};
use crate::vfs::file::{File, FileOps};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use frame::{Bss, Channel};
use station::{Act, Caps, Link, Network, RxFrame, State, Station, TxFrame};

/// A chipset driver. Called from the radio's own thread only; every call may sleep.
pub trait Radio: Send {
    /// For the log and `wifi status`, e.g. "rtl8192ee".
    fn name(&self) -> String;
    fn caps(&self) -> Caps;
    /// Load the firmware, bring the hardware up, enable interrupts (whose handler
    /// acknowledges them and calls `irq_wake`).
    fn start(&mut self) -> Result<(), String>;
    fn tune(&mut self, channel: Channel);
    /// Whom we are joining or have joined (with its `aid` once associated): address
    /// filter, rates, acknowledgement timing.
    fn link(&mut self, link: Option<&Link>);
    /// Is there room for a frame?
    fn room(&mut self) -> bool;
    /// Queue a frame; dropped if there is no room.
    fn send(&mut self, frame: TxFrame);
    /// Frames received since the last call.
    fn poll(&mut self, rx: &mut Vec<RxFrame>);
    /// About every two seconds: temperature compensation, gain control.
    fn watchdog(&mut self) {}
    /// Counters since the last call, for `TRACE`.
    fn trace(&mut self) -> String { String::new() }
    /// Switch the hardware off, DMA first. Also after a `start` that failed halfway.
    fn stop(&mut self);
}

const QUEUE: usize = 256;
const WATCHDOG_MS: u64 = 2000;

static WQ: WaitQueue = WaitQueue::new();
static IRQS: AtomicU64 = AtomicU64::new(0);
/// Radios whose threads haven't switched them off.
static RUNNING: AtomicUsize = AtomicUsize::new(0);
static STOPPING: AtomicBool = AtomicBool::new(false);
/// Log each radio's counters every two seconds while connected (tests/wifi_card.rs).
pub static TRACE: AtomicBool = AtomicBool::new(false);
static IRQ_TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("wifi-irq", || { WQ.wake_all(); });

/// From radio interrupt handlers: there are frames to `poll`.
pub fn irq_wake() {
    IRQS.fetch_add(1, Ordering::Release);
    IRQ_TASKLET.schedule();
}

enum Cmd { Scan, Connect(Network), Disconnect }

/// Between the radio's thread and everyone else.
#[derive(Default)]
struct Shared {
    tx: VecDeque<Vec<u8>>,
    rx: VecDeque<Vec<u8>>,
    carrier: bool,
    cmds: VecDeque<Cmd>,
    status: Status,
    networks: Vec<Bss>,
    scans: u64,
}

struct Dev {
    ifname: String,
    driver: String,
    shared: SpinLockNoIrq<Shared>,
}

static DEVS: SpinLockNoIrq<Vec<Arc<Dev>>> = SpinLockNoIrq::new(Vec::new());

pub fn now_ms() -> u64 { crate::time::monotonic_ns() / 1_000_000 }

/// Key-quality random bytes: the CPU's generator where there is one, mixed with what
/// timing jitter there is.
pub fn random(out: &mut [u8]) {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    static POOL: SpinLockNoIrq<[u8; 32]> = SpinLockNoIrq::new([0; 32]);
    let have = core::arch::x86_64::__cpuid(1).ecx & 1 << 30 != 0;
    for o in out.chunks_mut(32) {
        let mut hw = [0u8; 32];
        for h in hw.chunks_mut(8) {
            let mut v: u64 = 0;
            for _ in 0..10 {
                let ok: u8;
                if !have { break; }
                unsafe { core::arch::asm!("rdrand {}", "setc {}", out(reg) v, out(reg_byte) ok, options(nomem, nostack)) };
                if ok != 0 { break; }
            }
            h.copy_from_slice(&v.to_le_bytes());
        }
        let mut pool = POOL.lock();
        let mix = [COUNT.fetch_add(1, Ordering::Relaxed), unsafe { core::arch::x86_64::_rdtsc() }, crate::syscall::rand_u64(), IRQS.load(Ordering::Relaxed)];
        let mix = mix.map(u64::to_le_bytes);
        *pool = crypto::sha256(&[&*pool, &hw, mix.as_flattened()]);
        // What is handed out doesn't tell the pool.
        o.copy_from_slice(&crypto::sha256(&[&*pool, b"out"])[..o.len()]);
    }
}

// ---------------- the interface ----------------

struct WlanDev { dev: Arc<Dev>, mac: [u8; 6], link: bool }

impl NetDevice for WlanDev {
    fn name(&self) -> String { self.dev.driver.clone() }
    fn mac(&self) -> [u8; 6] { self.mac }
    fn link_up(&self) -> bool { self.link }
    fn irq_desc(&self) -> String { String::from("WiFi") }
    fn send(&mut self, frame: &[u8]) -> bool {
        {
            let mut s = self.dev.shared.lock();
            if !s.carrier || s.tx.len() >= QUEUE { return false; }
            s.tx.push_back(frame.to_vec());
        }
        WQ.wake_all();
        true
    }
    fn recv(&mut self) -> Option<Vec<u8>> { self.dev.shared.lock().rx.pop_front() }
    fn poll_link(&mut self) -> Option<bool> {
        let up = self.dev.shared.lock().carrier;
        (up != self.link).then(|| { self.link = up; up })
    }
}

/// Take over a radio a driver found: its thread starts the hardware, then adds `wlanN`
/// and /dev/wifiN.
pub fn add_radio(radio: Box<dyn Radio>) {
    RUNNING.fetch_add(1, Ordering::Relaxed);
    crate::kthread::spawn("wifi", move || {
        let mut radio = radio;
        run(&mut *radio);
        radio.stop();
        RUNNING.fetch_sub(1, Ordering::Release);
        0
    });
}

/// Before the machine restarts: leave the networks and switch the radios off. One left
/// on keeps writing the frames it receives to where our buffers were, over whatever runs
/// next (the UEFI firmware, for one). False if a radio didn't stop in time.
pub fn stop() -> bool {
    STOPPING.store(true, Ordering::Release);
    irq_wake();
    for _ in 0..200 {
        if RUNNING.load(Ordering::Acquire) == 0 { return true; }
        crate::timer::msleep(10);
    }
    crate::serial_println!("[wifi] a radio didn't stop");
    false
}

fn register(radio: &dyn Radio, mac: [u8; 6]) -> Arc<Dev> {
    let (dev, n) = {
        let mut devs = DEVS.lock();
        let n = devs.len();
        let dev = Arc::new(Dev { ifname: format!("wlan{n}"), driver: radio.name(), shared: SpinLockNoIrq::new(Shared::default()) });
        devs.push(dev.clone());
        (dev, n)
    };
    let _ = net::with(|net| {
        let index = net.next_index();
        let mut i = Iface::new(index, dev.ifname.clone(), Some(Box::new(WlanDev { dev: dev.clone(), mac, link: false })));
        i.dhcp = Some(Dhcp::new(crate::syscall::rand_u64()));
        net.ifaces.push(i);
        net.set_up(index, true)
    });
    net::start_background(); // not running yet if this is the only network card
    static MAJOR: spin::Once<Option<u32>> = spin::Once::new();
    let major = *MAJOR.call_once(|| {
        let m = crate::vfs::chrdev::free_major(254, 234)?;
        crate::vfs::chrdev::register(m, "wifi", open).ok().map(|_| m)
    });
    if let Some(m) = major { let _ = crate::vfs::devfs::add_char_node(&format!("wifi{n}"), 0o600, m, n as u32); }
    dev
}

// ---------------- the radio's thread ----------------

/// Until `stop`, or the hardware doesn't start.
fn run(radio: &mut dyn Radio) {
    let name = radio.name();
    if let Err(e) = radio.start() {
        crate::serial_println!("[wifi] {}: {}", name, e);
        return;
    }
    let caps = radio.caps();
    crate::serial_println!("[wifi] {}: {}, {}{}", name, net::fmt_mac(caps.mac), if caps.ghz5 { "2.4 and 5 GHz" } else { "2.4 GHz" }, if caps.ht.is_some() { ", 802.11n" } else { "" });
    let dev = register(radio, caps.mac);
    let mut sta = Station::new(caps, random);
    let mut rx = Vec::new();
    let mut watchdog = now_ms() + WATCHDOG_MS;
    loop {
        let irqs = IRQS.load(Ordering::Acquire);
        if STOPPING.load(Ordering::Acquire) {
            sta.disconnect(now_ms());
            act(&mut sta, radio, &dev, &mut Vec::new());
            publish(&dev, &sta);
            return;
        }
        radio.poll(&mut rx);
        let mut to_stack = Vec::new();
        for f in rx.drain(..) {
            sta.rx(now_ms(), &f);
            act(&mut sta, radio, &dev, &mut to_stack);
        }
        loop {
            let Some(c) = dev.shared.lock().cmds.pop_front() else { break };
            match c {
                Cmd::Scan => sta.start_scan(now_ms()),
                Cmd::Connect(n) => sta.connect(now_ms(), n),
                Cmd::Disconnect => sta.disconnect(now_ms()),
            }
            act(&mut sta, radio, &dev, &mut to_stack);
        }
        if now_ms() >= sta.deadline() {
            sta.tick(now_ms());
            act(&mut sta, radio, &dev, &mut to_stack);
        }
        let mut full = false;
        while sta.ready() {
            if !radio.room() { full = true; break; }
            let Some(f) = dev.shared.lock().tx.pop_front() else { break };
            sta.tx_eth(now_ms(), &f);
            act(&mut sta, radio, &dev, &mut to_stack);
        }
        if now_ms() >= watchdog {
            radio.watchdog();
            let (c, r) = (core::mem::take(&mut sta.counts), radio.trace());
            if TRACE.load(Ordering::Relaxed) && sta.ready() {
                crate::serial_println!("[wifi] {}s {:?} {}", now_ms() / 1000, c, r);
            }
            watchdog = now_ms() + WATCHDOG_MS;
        }
        let was = publish(&dev, &sta);
        if !to_stack.is_empty() || was != sta.ready() {
            dev.shared.lock().rx.extend(to_stack);
            net::irq_wake();
        }
        // A full ring: the hardware frees entries without telling us.
        let until = if full { now_ms() + 1 } else { sta.deadline().min(watchdog) };
        let ready = sta.ready() && !full;
        let _ = wait_on(&[&WQ], WaitOpts::PLAIN.timeout_ns(until.saturating_sub(now_ms()).max(1) * 1_000_000), || {
            IRQS.load(Ordering::Acquire) != irqs || { let s = dev.shared.lock(); !s.cmds.is_empty() || ready && !s.tx.is_empty() }
        });
    }
}

/// Do what the station decided.
fn act(sta: &mut Station, radio: &mut dyn Radio, dev: &Dev, to_stack: &mut Vec<Vec<u8>>) {
    while let Some(a) = sta.acts.pop_front() {
        match a {
            Act::Tune(c) => radio.tune(c),
            Act::Tx(f) => {
                // Handshake frames and the like aren't dropped for a moment's congestion.
                for _ in 0..20 { if radio.room() { break; } crate::timer::msleep(1); }
                radio.send(f);
            }
            Act::Link(l) => radio.link(l.as_ref()),
            Act::Eth(e) => to_stack.push(e),
            Act::Carrier(up) => {
                let mut s = dev.shared.lock();
                s.carrier = up;
                s.tx.clear();
                drop(s);
                net::irq_wake();
            }
            Act::Log(l) => crate::serial_println!("[wifi] {}: {}", dev.ifname, l),
        }
    }
}

/// Refresh what /dev/wifiN shows. Returns whether the station was ready before.
fn publish(dev: &Dev, sta: &Station) -> bool {
    let mut st = Status { state: sta.state() as u32, scanning: sta.scanning() as u32, ..Status::default() };
    fn put(to: &mut [u8], from: &[u8]) { let n = from.len().min(to.len() - 1); to[..n].copy_from_slice(&from[..n]); }
    put(&mut st.ifname, dev.ifname.as_bytes());
    put(&mut st.driver, dev.driver.as_bytes());
    put(&mut st.error, sta.error.as_deref().unwrap_or("").as_bytes());
    if let Some(n) = sta.wanted() { st.ssid_len = n.ssid.len() as u32; st.ssid[..n.ssid.len()].copy_from_slice(&n.ssid); }
    if let Some(b) = sta.current() { st.bssid = b.bssid; st.signal = b.signal as i32; st.channel = b.channel.0 as u32; }
    st.ready = sta.ready() as u32;
    let mut s = dev.shared.lock();
    let was = s.status.ready != 0;
    s.status = st;
    if s.scans != sta.scans {
        s.scans = sta.scans;
        s.networks = sta.networks().to_vec();
        drop(s);
        SCAN_WQ.wake_all();
    }
    was
}

// ---------------- /dev/wifiN ----------------
// The structures and requests are repeated in user/c/wifi.h.

#[repr(C)]
#[derive(Clone, Copy)]
struct Status {
    /// station::State.
    state: u32,
    scanning: u32,
    signal: i32,
    channel: u32,
    ready: u32,
    ssid_len: u32,
    ssid: [u8; 32],
    bssid: [u8; 6],
    ifname: [u8; 16],
    driver: [u8; 32],
    error: [u8; 98],
}
impl Default for Status {
    fn default() -> Status { unsafe { core::mem::zeroed() } }
}
const _: () = assert!(core::mem::size_of::<Status>() == 208);

#[repr(C)]
#[derive(Clone, Copy)]
struct NetEntry { ssid: [u8; 32], ssid_len: u8, security: u8, bssid: [u8; 6], signal: i32, channel: u32 }
const _: () = assert!(core::mem::size_of::<NetEntry>() == 48);

/// In: room for `count` entries at `buf`. Out: how many there are.
#[repr(C)]
#[derive(Clone, Copy)]
struct NetList { count: u64, buf: u64 }

#[repr(C)]
#[derive(Clone, Copy)]
struct Join { ssid_len: u8, password_len: u8, ssid: [u8; 32], password: [u8; 64] }

const WIFI_STATUS: u64 = 0x80D0_5701;
/// Scan every channel and wait until that is done.
const WIFI_SCAN: u64 = 0x5702;
const WIFI_NETWORKS: u64 = 0xC010_5703;
const WIFI_CONNECT: u64 = 0x4062_5704;
const WIFI_DISCONNECT: u64 = 0x5705;

static SCAN_WQ: WaitQueue = WaitQueue::new();

fn open(minor: u32) -> crate::vfs::Result<Arc<dyn FileOps>> {
    DEVS.lock().get(minor as usize).map(|d| d.clone() as Arc<dyn FileOps>).ok_or(ENXIO)
}

impl Dev {
    fn command(&self, c: Cmd) {
        self.shared.lock().cmds.push_back(c);
        WQ.wake_all();
    }
}

impl FileOps for Dev {
    fn seekable(&self) -> bool { false }
    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> crate::vfs::Result<u64> {
        match cmd {
            WIFI_STATUS => { let s = self.shared.lock().status; write_user(arg, s)?; }
            WIFI_SCAN => {
                // The scan running now may have passed some channels long ago: that is fine.
                let before = self.shared.lock().scans;
                self.command(Cmd::Scan);
                wait_on(&[&SCAN_WQ], WaitOpts::INTERRUPTIBLE.timeout_ns(20_000_000_000), || self.shared.lock().scans != before)
                    .map_err(|e| if matches!(e, crate::sync::WaitError::Interrupted) { EINTR } else { ETIMEDOUT })?;
            }
            WIFI_NETWORKS => {
                let mut l: NetList = read_user(arg)?;
                let list: Vec<NetEntry> = self.shared.lock().networks.iter().map(|b| {
                    let mut ssid = [0; 32];
                    ssid[..b.ssid.len()].copy_from_slice(&b.ssid);
                    NetEntry { ssid, ssid_len: b.ssid.len() as u8, security: b.security() as u8, bssid: b.bssid, signal: b.signal as i32, channel: b.channel.0 as u32 }
                }).collect();
                let n = list.len().min(l.count as usize);
                copy_to_user(l.buf, unsafe { core::slice::from_raw_parts(list.as_ptr() as *const u8, n * core::mem::size_of::<NetEntry>()) })?;
                l.count = list.len() as u64;
                write_user(arg, l)?;
            }
            WIFI_CONNECT => {
                let j: Join = read_user(arg)?;
                let (Some(s), Some(p)) = (j.ssid.get(..j.ssid_len as usize), j.password.get(..j.password_len as usize)) else { return Err(EINVAL) };
                // Deriving the key takes a while: here, not in the radio's thread.
                let n = Network::new(s, p).map_err(|_| EINVAL)?;
                self.command(Cmd::Connect(n));
            }
            WIFI_DISCONNECT => self.command(Cmd::Disconnect),
            _ => return Err(ENOTTY),
        }
        Ok(0)
    }
}

/// (has a carrier, state) of wlan`n`, for tests.
pub fn carrier(n: usize) -> Option<(bool, State)> {
    let d = DEVS.lock().get(n)?.clone();
    let s = d.shared.lock();
    let st = [State::Idle, State::Searching, State::Authenticating, State::Associating, State::Handshake, State::Connected];
    Some((s.carrier, st[s.status.state as usize]))
}
