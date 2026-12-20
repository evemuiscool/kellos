//! WiFi: our own 802.11 station, shared by every chipset driver.
//!
//!   crypto.rs   SHA-1, AES-CCM, key derivation and wrapping
//!   frame.rs    802.11 frames, information elements, CCMP
//!   wpa.rs      the WPA2 handshakes
//!   station.rs  scanning, joining, staying connected, data frames
//!   mod.rs      this: the `Radio` trait drivers implement, a kernel thread per radio,
//!               the `wlanN` interface and /dev/wifiN (programs: user/c/wifi.c)
//!   ibss.rs     ad-hoc networks, the other thing a radio's thread can run
//!   sim.rs, ap.rs  a simulated radio and access point for tests
//!   hwsim.rs    simulated radios made from user space (MAC80211_HWSIM, for syzkaller)
//!   nl80211.rs  the generic netlink family WiFi tools configure radios with
//!   rfkill.rs   kill switches and /dev/rfkill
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
pub mod hwsim;
pub mod ibss;
pub mod nl80211;
pub mod rfkill;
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
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use frame::{Bss, Channel, Mac};
use ibss::Ibss;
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

enum Cmd { Scan, Connect(Network), Disconnect, JoinIbss(ibss::Params), LeaveIbss, Reset }

/// nl80211 interface types we do.
pub const IFTYPE_ADHOC: u32 = 1;
pub const IFTYPE_STATION: u32 = 2;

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
    /// IFTYPE_STATION or IFTYPE_ADHOC.
    iftype: u32,
    /// The ad-hoc network joined (asked for: the thread may not have got to it yet).
    ibss: Option<ibss::Params>,
    /// Remove the radio: its thread switches it off and ends.
    stop: bool,
    /// Its kill switch is on.
    blocked: bool,
}

/// A radio and its interface.
pub struct Dev {
    /// Its name when it was made (it may have been renamed since: `ifname()`).
    ifname: String,
    pub driver: String,
    /// Its /dev/wifiN.
    pub slot: usize,
    /// The wiphy index (nl80211), never reused.
    pub phy: u32,
    pub phy_name: String,
    pub mac: Mac,
    pub ghz5: bool,
    pub ifindex: u32,
    rfkill: AtomicU32,
    /// The MAC80211_HWSIM radio id, for simulated radios.
    pub hwsim: Option<u32>,
    shared: SpinLockNoIrq<Shared>,
}

static DEVS: SpinLockNoIrq<Vec<Option<Arc<Dev>>>> = SpinLockNoIrq::new(Vec::new());
static NEXT_PHY: AtomicU32 = AtomicU32::new(0);

/// Every radio there is.
pub fn devs() -> Vec<Arc<Dev>> { DEVS.lock().iter().flatten().cloned().collect() }
pub fn by_ifindex(i: u32) -> Option<Arc<Dev>> { devs().into_iter().find(|d| d.ifindex == i) }
pub fn by_phy(p: u32) -> Option<Arc<Dev>> { devs().into_iter().find(|d| d.phy == p) }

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
    fn can_up(&self) -> Result<(), i64> { if self.dev.shared.lock().blocked { Err(ERFKILL) } else { Ok(()) } }
}

/// Take over a radio a driver found: its thread starts the hardware, then adds `wlanN`
/// and /dev/wifiN.
pub fn add_radio(radio: Box<dyn Radio>) { spawn(radio, None); }

/// How `add_radio_now` makes the interface.
pub struct Opts {
    /// Bring it up at once.
    pub up: bool,
    /// Run a DHCP client on it.
    pub dhcp: bool,
    pub hwsim: Option<u32>,
    /// The wiphy's name, if not "phyN" (taken if nobody has it).
    pub phy_name: Option<String>,
}

/// Add a radio that needs no starting to know its address (a simulated one), with its
/// interface there when this returns.
pub fn add_radio_now(radio: Box<dyn Radio>, opts: Opts) -> Result<Arc<Dev>, i64> {
    let dev = register(&*radio, &radio.caps(), &opts)?;
    spawn(radio, Some(dev.clone()));
    Ok(dev)
}

fn spawn(radio: Box<dyn Radio>, dev: Option<Arc<Dev>>) {
    RUNNING.fetch_add(1, Ordering::Relaxed);
    crate::kthread::spawn("wifi", move || {
        let mut radio = radio;
        run(&mut *radio, dev);
        radio.stop();
        RUNNING.fetch_sub(1, Ordering::Release);
        0
    });
}

/// Take a radio away: its interface and /dev/wifiN go now, its thread switches it off.
pub fn remove(dev: &Arc<Dev>) {
    {
        let mut s = dev.shared.lock();
        if s.stop { return; }
        s.stop = true;
        s.carrier = false;
    }
    WQ.wake_all();
    let _ = net::with(|n| { n.remove_iface(dev.ifindex); Ok(()) });
    rfkill::remove(dev.rfkill.load(Ordering::Relaxed));
    if let Some(d) = DEVS.lock().get_mut(dev.slot) { *d = None; }
    crate::vfs::devfs::remove_node(&format!("wifi{}", dev.slot));
    SCAN_WQ.wake_all();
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

fn register(radio: &dyn Radio, caps: &station::Caps, opts: &Opts) -> Result<Arc<Dev>, i64> {
    let phy = NEXT_PHY.fetch_add(1, Ordering::Relaxed);
    let phy_name = match &opts.phy_name {
        Some(n) if !n.is_empty() && n.len() < 64 && !devs().iter().any(|d| &d.phy_name == n) => n.clone(),
        _ => format!("phy{phy}"),
    };
    let dev = net::with(|net| {
        // The lowest free wlanN, as Linux names them.
        let name = (0..1000).map(|k| format!("wlan{k}")).find(|n| net.iface_by_name(n).is_none()).ok_or(ENFILE)?;
        let index = net.next_index();
        let dev = {
            let mut devs = DEVS.lock();
            let slot = devs.iter().position(|d| d.is_none()).unwrap_or(devs.len());
            let dev = Arc::new(Dev {
                ifname: name.clone(), driver: radio.name(), slot, phy, phy_name: phy_name.clone(), mac: caps.mac, ghz5: caps.ghz5,
                ifindex: index, rfkill: AtomicU32::new(u32::MAX), hwsim: opts.hwsim,
                shared: SpinLockNoIrq::new(Shared { iftype: IFTYPE_STATION, ..Shared::default() }),
            });
            if slot == devs.len() { devs.push(Some(dev.clone())); } else { devs[slot] = Some(dev.clone()); }
            dev
        };
        let mut i = Iface::new(index, name, Some(Box::new(WlanDev { dev: dev.clone(), mac: caps.mac, link: false })));
        if opts.dhcp { i.dhcp = Some(Dhcp::new(crate::syscall::rand_u64())); }
        net.ifaces.push(i);
        net.changed();
        Ok(dev)
    })?;
    // Its kill switch: blocking takes the interface down.
    let weak = Arc::downgrade(&dev);
    let (idx, blocked) = rfkill::add(rfkill::TYPE_WLAN, Arc::new(move |on| { if let Some(d) = weak.upgrade() { d.block(on); } }));
    dev.rfkill.store(idx, Ordering::Relaxed);
    if blocked { dev.block(true); }
    if opts.up { let _ = net::with(|net| net.set_up(dev.ifindex, true)); }
    net::start_background(); // not running yet if this is the only network card
    static MAJOR: spin::Once<Option<u32>> = spin::Once::new();
    let major = *MAJOR.call_once(|| {
        let m = crate::vfs::chrdev::free_major(254, 234)?;
        crate::vfs::chrdev::register(m, "wifi", open).ok().map(|_| m)
    });
    if let Some(m) = major { let _ = crate::vfs::devfs::add_char_node(&format!("wifi{}", dev.slot), 0o600, m, dev.slot as u32); }
    Ok(dev)
}

impl Dev {
    /// The interface's name now.
    pub fn ifname(&self) -> String {
        net::with(|n| Ok(n.iface(self.ifindex).map(|i| i.name.clone()))).ok().flatten().unwrap_or_else(|| self.ifname.clone())
    }
    /// Is the interface up?
    pub fn is_up(&self) -> bool { net::with(|n| Ok(n.iface(self.ifindex).is_some_and(|i| i.up()))).unwrap_or(false) }
    pub fn iftype(&self) -> u32 { self.shared.lock().iftype }
    pub fn ibss(&self) -> Option<ibss::Params> { self.shared.lock().ibss.clone() }
    pub fn networks(&self) -> Vec<Bss> { self.shared.lock().networks.clone() }
    pub fn scans(&self) -> u64 { self.shared.lock().scans }
    /// (connected, the network's name, its BSSID, channel) of the station.
    pub fn link(&self) -> (bool, Vec<u8>, Mac, u32) {
        let s = self.shared.lock();
        let st = &s.status;
        (st.ready != 0 && s.ibss.is_none(), st.ssid[..st.ssid_len as usize].to_vec(), st.bssid, st.channel)
    }
    pub fn removed(&self) -> bool { self.shared.lock().stop }

    /// Become a station or an ad-hoc member: leaves whatever network there was.
    pub fn set_iftype(&self, t: u32) -> Result<(), i64> {
        if t != IFTYPE_STATION && t != IFTYPE_ADHOC { return Err(EOPNOTSUPP); }
        let mut s = self.shared.lock();
        if s.iftype == t { return Ok(()); }
        s.iftype = t;
        s.ibss = None;
        drop(s);
        self.command(Cmd::Reset);
        Ok(())
    }

    pub fn join_ibss(&self, p: ibss::Params) -> Result<(), i64> {
        let mut s = self.shared.lock();
        if s.iftype != IFTYPE_ADHOC { return Err(EOPNOTSUPP); }
        if s.ibss.is_some() { return Err(EALREADY); }
        s.ibss = Some(p.clone());
        drop(s);
        self.command(Cmd::JoinIbss(p));
        Ok(())
    }

    pub fn leave_ibss(&self) -> Result<(), i64> {
        let mut s = self.shared.lock();
        if s.iftype != IFTYPE_ADHOC { return Err(EOPNOTSUPP); }
        if s.ibss.take().is_none() { return Err(ENOTCONN); }
        drop(s);
        self.command(Cmd::LeaveIbss);
        Ok(())
    }

    pub fn scan(&self) { self.command(Cmd::Scan); }
    pub fn connect(&self, n: Network) { self.command(Cmd::Connect(n)); }
    pub fn disconnect(&self) { self.command(Cmd::Disconnect); }

    /// Back to how it was made: a station on no network, interface down and named as at
    /// first.
    pub fn reset(&self) {
        {
            let mut s = self.shared.lock();
            s.iftype = IFTYPE_STATION;
            s.ibss = None;
        }
        self.command(Cmd::Reset);
        let _ = net::with(|n| {
            n.set_up(self.ifindex, false)?;
            let renamed = n.iface(self.ifindex).is_some_and(|i| i.name != self.ifname);
            if renamed && n.iface_by_name(&self.ifname).is_none() { n.rename(self.ifindex, &self.ifname)?; }
            Ok(())
        });
    }

    /// Its kill switch changed.
    fn block(&self, on: bool) {
        {
            let mut s = self.shared.lock();
            s.blocked = on;
            if on { s.ibss = None; }
        }
        if on {
            self.command(Cmd::Reset);
            let _ = net::with(|n| n.set_up(self.ifindex, false));
        }
    }
}

// ---------------- the radio's thread ----------------

/// Until `stop`, or the hardware doesn't start. `dev`: registered already.
fn run(radio: &mut dyn Radio, dev: Option<Arc<Dev>>) {
    let name = radio.name();
    if let Err(e) = radio.start() {
        crate::serial_println!("[wifi] {}: {}", name, e);
        if let Some(d) = dev { remove(&d); }
        return;
    }
    let caps = radio.caps();
    let dev = match dev {
        Some(d) => d,
        None => {
            crate::serial_println!("[wifi] {}: {}, {}{}", name, net::fmt_mac(caps.mac), if caps.ghz5 { "2.4 and 5 GHz" } else { "2.4 GHz" }, if caps.ht.is_some() { ", 802.11n" } else { "" });
            match register(radio, &caps, &Opts { up: true, dhcp: true, hwsim: None, phy_name: None }) {
                Ok(d) => d,
                Err(e) => { crate::serial_println!("[wifi] {}: no interface ({})", name, e); return; }
            }
        }
    };
    let mut sta = Station::new(caps.clone(), random);
    let mut adhoc: Option<Ibss> = None;
    let mut rx = Vec::new();
    let mut watchdog = now_ms() + WATCHDOG_MS;
    loop {
        let irqs = IRQS.load(Ordering::Acquire);
        if STOPPING.load(Ordering::Acquire) || dev.shared.lock().stop {
            if let Some(i) = &mut adhoc { i.leave(); act(&mut i.acts, radio, &dev, &mut Vec::new()); }
            sta.disconnect(now_ms());
            act(&mut sta.acts, radio, &dev, &mut Vec::new());
            publish(&dev, &sta, adhoc.as_ref());
            return;
        }
        radio.poll(&mut rx);
        let mut to_stack = Vec::new();
        for f in rx.drain(..) {
            match &mut adhoc {
                Some(i) => { i.rx(now_ms(), &f); act(&mut i.acts, radio, &dev, &mut to_stack); }
                None => { sta.rx(now_ms(), &f); act(&mut sta.acts, radio, &dev, &mut to_stack); }
            }
        }
        loop {
            let Some(c) = dev.shared.lock().cmds.pop_front() else { break };
            if matches!(c, Cmd::JoinIbss(_) | Cmd::LeaveIbss | Cmd::Reset) {
                if let Some(mut i) = adhoc.take() { i.leave(); act(&mut i.acts, radio, &dev, &mut to_stack); }
            }
            match c {
                Cmd::Scan if adhoc.is_none() => sta.start_scan(now_ms()),
                Cmd::Connect(n) if adhoc.is_none() => sta.connect(now_ms(), n),
                Cmd::Scan | Cmd::Connect(_) => {}
                Cmd::Disconnect | Cmd::LeaveIbss | Cmd::Reset => sta.disconnect(now_ms()),
                Cmd::JoinIbss(p) => {
                    sta.disconnect(now_ms());
                    act(&mut sta.acts, radio, &dev, &mut to_stack);
                    adhoc = Some(Ibss::join(&caps, now_ms(), p, random));
                }
            }
            act(&mut sta.acts, radio, &dev, &mut to_stack);
            if let Some(i) = &mut adhoc { act(&mut i.acts, radio, &dev, &mut to_stack); }
        }
        if now_ms() >= sta.deadline() {
            sta.tick(now_ms());
            act(&mut sta.acts, radio, &dev, &mut to_stack);
        }
        if let Some(i) = &mut adhoc {
            if now_ms() >= i.deadline() { i.tick(now_ms()); act(&mut i.acts, radio, &dev, &mut to_stack); }
        }
        let mut full = false;
        while adhoc.is_some() || sta.ready() {
            if !radio.room() { full = true; break; }
            let Some(f) = dev.shared.lock().tx.pop_front() else { break };
            match &mut adhoc {
                Some(i) => { i.tx_eth(&f); act(&mut i.acts, radio, &dev, &mut to_stack); }
                None => { sta.tx_eth(now_ms(), &f); act(&mut sta.acts, radio, &dev, &mut to_stack); }
            }
        }
        if now_ms() >= watchdog {
            radio.watchdog();
            let (c, r) = (core::mem::take(&mut sta.counts), radio.trace());
            if TRACE.load(Ordering::Relaxed) && sta.ready() {
                crate::serial_println!("[wifi] {}s {:?} {}", now_ms() / 1000, c, r);
            }
            watchdog = now_ms() + WATCHDOG_MS;
        }
        let ready = adhoc.is_some() || sta.ready();
        let was = publish(&dev, &sta, adhoc.as_ref());
        if !to_stack.is_empty() || was != ready {
            dev.shared.lock().rx.extend(to_stack);
            net::irq_wake();
        }
        // A full ring: the hardware frees entries without telling us.
        let deadline = adhoc.as_ref().map_or(u64::MAX, |i| i.deadline()).min(sta.deadline()).min(watchdog);
        let until = if full { now_ms() + 1 } else { deadline };
        let ready = ready && !full;
        let _ = wait_on(&[&WQ], WaitOpts::PLAIN.timeout_ns(until.saturating_sub(now_ms()).max(1) * 1_000_000), || {
            IRQS.load(Ordering::Acquire) != irqs || { let s = dev.shared.lock(); s.stop || !s.cmds.is_empty() || ready && !s.tx.is_empty() }
        });
    }
}

/// Do what the station or the ad-hoc network decided.
fn act(acts: &mut VecDeque<Act>, radio: &mut dyn Radio, dev: &Dev, to_stack: &mut Vec<Vec<u8>>) {
    while let Some(a) = acts.pop_front() {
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

/// Refresh what /dev/wifiN shows. Returns whether the station (or ad-hoc member) was
/// ready before.
fn publish(dev: &Dev, sta: &Station, adhoc: Option<&Ibss>) -> bool {
    let mut st = Status { state: sta.state() as u32, scanning: sta.scanning() as u32, ..Status::default() };
    fn put(to: &mut [u8], from: &[u8]) { let n = from.len().min(to.len() - 1); to[..n].copy_from_slice(&from[..n]); }
    put(&mut st.ifname, dev.ifname.as_bytes());
    put(&mut st.driver, dev.driver.as_bytes());
    put(&mut st.error, sta.error.as_deref().unwrap_or("").as_bytes());
    if let Some(n) = sta.wanted() { st.ssid_len = n.ssid.len() as u32; st.ssid[..n.ssid.len()].copy_from_slice(&n.ssid); }
    if let Some(b) = sta.current() { st.bssid = b.bssid; st.signal = b.signal as i32; st.channel = b.channel.0 as u32; }
    st.ready = (sta.ready() || adhoc.is_some()) as u32;
    if let Some(i) = adhoc {
        st.ssid_len = i.ssid.len() as u32;
        st.ssid = [0; 32];
        st.ssid[..i.ssid.len()].copy_from_slice(&i.ssid);
        st.bssid = i.bssid;
        st.channel = i.channel.0 as u32;
    }
    let mut s = dev.shared.lock();
    let was = s.status.ready != 0;
    s.status = st;
    if s.scans != sta.scans {
        s.scans = sta.scans;
        s.networks = sta.networks().to_vec();
        drop(s);
        SCAN_WQ.wake_all();
        nl80211::scan_done(dev);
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
    DEVS.lock().get(minor as usize).cloned().flatten().map(|d| d as Arc<dyn FileOps>).ok_or(ENXIO)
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
    let d = DEVS.lock().get(n)?.clone()?;
    let s = d.shared.lock();
    let st = [State::Idle, State::Searching, State::Authenticating, State::Associating, State::Handshake, State::Connected];
    Some((s.carrier, st[s.status.state as usize]))
}
