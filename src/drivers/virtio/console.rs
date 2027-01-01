//! virtio-console (virtio 1.2 section 5.3): terminals and byte channels to the host.
//!
//! - A console port (QEMU: `-device virtconsole`) is a terminal, /dev/hvc0, hvc1, ...
//!   with the line discipline of a pty (pty.rs) whose other end is the host.
//! - Any other port (`-device virtserialport,name=org.example.thing`) is a plain
//!   channel for programs (the QEMU guest agent, say): /dev/vportDpN, and
//!   /dev/virtio-ports/<name> if it has a name.
//!
//! One kernel thread per device moves the data, woken by the interrupt, by programs
//! writing and by programs making room. Input nobody takes stays in the device's queue,
//! so the host sees when it should wait.
use super::pci::{self, Transport};
use super::queue::{Buf, Queue};
use crate::dma::{self, BusAddr};
use crate::pty::{self, Pty};
use crate::sync::{SpinLockNoIrq, WaitOpts, WaitQueue};
use crate::syscall::errno::*;
use crate::vfs::file::{File, FileOps, PollState, PollWait};
use crate::vfs::{devfs, Result};
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

const F_SIZE: u64 = 1 << 0;
const F_MULTIPORT: u64 = 1 << 1;

/// Linux's major for /dev/hvcN.
pub const HVC_MAJOR: u32 = 229;
const MAX_PORTS: u32 = 32;

// Control messages.
const DEVICE_READY: u16 = 0;
const PORT_ADD: u16 = 1;
const PORT_REMOVE: u16 = 2;
const PORT_READY: u16 = 3;
const CONSOLE_PORT: u16 = 4;
const RESIZE: u16 = 5;
const PORT_OPEN: u16 = 6;
const PORT_NAME: u16 = 7;

const CTL_BUFS: u16 = 64;
const CTL_LEN: usize = 128;
const RX_BUFS: u16 = 4;
const RX_LEN: usize = 1024;
const TX_LEN: usize = 4096;
/// Input a port holds for its program.
const IN_MAX: usize = 64 * 1024;

static WQ: WaitQueue = WaitQueue::new();
static TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("virtio-console", || { WQ.wake_all(); });

fn irq() -> u8 {
    pci::IRQS.fetch_add(1, Ordering::Relaxed);
    TASKLET.schedule();
    crate::interrupts::IRQ_NONE
}

/// Receive buffers: `n` of `len` bytes, all with the device except while being read.
struct Rx { q: Queue, mem: (u64, BusAddr), len: usize, owner: Vec<u16> }

impl Rx {
    fn new(t: &Transport, index: u16, n: u16, len: usize) -> core::result::Result<Rx, &'static str> {
        let q = t.queue(index, n)?;
        let n = n.min(q.size());
        let mem = dma::dma_alloc_coherent(&t.dma, n as usize * len, false).map_err(|_| "no DMA memory")?;
        let mut rx = Rx { owner: alloc::vec![0; q.size() as usize], q, mem, len };
        for b in 0..n { rx.give(b); }
        Ok(rx)
    }
    fn give(&mut self, b: u16) {
        if let Some(h) = self.q.add(&[Buf::from_device(self.mem.1 + b as u64 * self.len as u64, self.len)]) { self.owner[h as usize] = b; }
    }
    fn next(&mut self) -> Option<Vec<u8>> {
        let (h, n) = self.q.pop()?;
        let b = self.owner[h as usize];
        let p = (self.mem.0 + b as u64 * self.len as u64) as *const u8;
        let v = unsafe { core::slice::from_raw_parts(p, (n as usize).min(self.len)) }.to_vec();
        self.give(b);
        self.q.kick();
        Some(v)
    }
}

#[derive(Clone)]
enum Kind { Unknown, Tty(Arc<Pty>), Raw }

struct PortState {
    rx: Rx,
    tx: Queue,
    tx_mem: (u64, BusAddr),
    /// The transmit buffer is with the device.
    tx_busy: bool,
    kind: Kind,
    /// Announced by the host (and not removed).
    present: bool,
    /// Something on the host is connected.
    host_open: bool,
    guest_open: bool,
    name: String,
    /// For the program: a raw port's input.
    input: VecDeque<u8>,
}

struct Port {
    id: u32,
    st: SpinLockNoIrq<PortState>,
    /// The program's side: readers, writers, pollers.
    wq: Arc<WaitQueue>,
}

struct Console {
    index: u32,
    t: Transport,
    ports: Vec<Port>,
    ctl: Option<(SpinLockNoIrq<Rx>, SpinLockNoIrq<(Queue, (u64, BusAddr))>)>,
    major: u32,
}

static CONSOLES: SpinLockNoIrq<Vec<Arc<Console>>> = SpinLockNoIrq::new(Vec::new());
/// The terminals: /dev/hvcN is entry N.
static TTYS: SpinLockNoIrq<Vec<Arc<Pty>>> = SpinLockNoIrq::new(Vec::new());

pub fn init() {
    let found = pci::find_all(super::CONSOLE);
    if found.is_empty() { return; }
    let _ = crate::vfs::chrdev::register(HVC_MAJOR, "hvc", |n| pty_of(n).map(|p| pty::slave_of(&p)).ok_or(ENODEV));
    let Some(major) = crate::vfs::chrdev::free_major(254, 234) else { return };
    let _ = crate::vfs::chrdev::register(major, "virtio-portsdev", open_port);
    for (i, d) in found.into_iter().enumerate() {
        match attach(d, i as u32, major) {
            Ok(c) => {
                crate::serial_println!("[virtio] console {} ({}){}", i, c.t.describe(), if c.ctl.is_some() { ", several ports" } else { "" });
                let c = Arc::new(c);
                CONSOLES.lock().push(c.clone());
                if c.ctl.is_some() {
                    c.control(0, DEVICE_READY, 1);
                } else {
                    c.ports[0].st.lock().present = true;
                    c.ports[0].st.lock().host_open = true;
                    c.make_tty(&c.ports[0]);
                    if c.t.has(F_SIZE) { c.resize(&c.ports[0], c.t.cfg16(0), c.t.cfg16(2)); }
                }
                crate::kthread::spawn("virtio-console", move || c.run());
            }
            Err(e) => pci::failed("console", &d, e),
        }
    }
}

/// The terminal behind /dev/hvc`n`.
pub fn pty_of(n: u32) -> Option<Arc<Pty>> { TTYS.lock().get(n as usize).cloned() }

fn attach(d: crate::pci::Device, index: u32, major: u32) -> core::result::Result<Console, &'static str> {
    let mut t = Transport::open(d, "virtio-console", F_SIZE | F_MULTIPORT)?;
    t.enable_irq(irq);
    let multi = t.has(F_MULTIPORT);
    let n = if multi { t.cfg32(4).clamp(1, MAX_PORTS) } else { 1 };
    let mut ports = Vec::new();
    for id in 0..n {
        // Port 0 has queues 0 and 1; 2 and 3 are the control queues; port 1 has 4 and 5.
        let q = if id == 0 { 0 } else { 2 + 2 * id as u16 };
        let rx = Rx::new(&t, q, RX_BUFS, RX_LEN)?;
        let tx = t.queue(q + 1, RX_BUFS)?;
        let tx_mem = dma::dma_alloc_coherent(&t.dma, TX_LEN, false).map_err(|_| "no DMA memory")?;
        ports.push(Port {
            id,
            st: SpinLockNoIrq::new(PortState {
                rx, tx, tx_mem, tx_busy: false, kind: Kind::Unknown, present: false, host_open: false,
                guest_open: false, name: String::new(), input: VecDeque::new(),
            }),
            wq: WaitQueue::new_arc(),
        });
    }
    let ctl = if multi {
        let rx = Rx::new(&t, 2, CTL_BUFS, CTL_LEN)?;
        let tx = t.queue(3, 16)?;
        let mem = dma::dma_alloc_coherent(&t.dma, 64, false).map_err(|_| "no DMA memory")?;
        Some((SpinLockNoIrq::new(rx), SpinLockNoIrq::new((tx, mem))))
    } else { None };
    t.driver_ok();
    for p in &ports { p.st.lock().rx.q.kick(); }
    if let Some((rx, _)) = &ctl { rx.lock().q.kick(); }
    Ok(Console { index, t, ports, ctl, major })
}

impl PortState {
    /// Collect the transmit buffer if the device is done with it. True if it is free.
    fn tx_free(&mut self) -> bool {
        if self.tx_busy && self.tx.pop().is_some() { self.tx_busy = false; }
        !self.tx_busy && !self.tx.is_broken()
    }

    /// Send `data` (at most `TX_LEN` bytes); `tx_free` said there is room.
    fn send(&mut self, data: &[u8]) {
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), self.tx_mem.0 as *mut u8, data.len()) };
        self.tx_busy = self.tx.add(&[Buf::to_device(self.tx_mem.1, data.len())]).is_some();
        self.tx.kick();
    }

    /// May a received buffer be taken now?
    fn room(&self) -> bool {
        match &self.kind {
            Kind::Tty(p) => p.input_room() >= RX_LEN,
            Kind::Raw => self.input.len() + RX_LEN <= IN_MAX,
            Kind::Unknown => false,
        }
    }

    /// Is there something for the thread to do?
    fn wants(&self) -> bool {
        (self.rx.q.has_used() && self.room()) || (self.tx_busy && self.tx.has_used())
            || (!self.tx_busy && !self.tx.is_broken() && matches!(&self.kind, Kind::Tty(p) if p.has_output()))
    }
}

impl Console {
    fn run(self: Arc<Self>) -> i32 {
        loop {
            while let Some(m) = self.ctl.as_ref().and_then(|(rx, _)| rx.lock().next()) { self.message(&m); }
            for p in &self.ports { self.service(p); }
            // A terminal's output queue wakes its `mq`; everything else ours.
            let mqs: Vec<Arc<WaitQueue>> = self.ports.iter().filter_map(|p| match &p.st.lock().kind {
                Kind::Tty(t) => Some(t.host_queue()),
                _ => None,
            }).collect();
            let mut wqs: Vec<&WaitQueue> = alloc::vec![&WQ];
            wqs.extend(mqs.iter().map(|q| &**q));
            let _ = crate::sync::wait_on(&wqs, WaitOpts::PLAIN.timeout_ns(5_000_000_000), || {
                self.ctl.as_ref().is_some_and(|(rx, _)| rx.lock().q.has_used()) || self.ports.iter().any(|p| p.st.lock().wants())
            });
        }
    }

    /// Move a port's data both ways, as far as it goes.
    fn service(&self, p: &Port) {
        loop {
            let (kind, data) = {
                let mut st = p.st.lock();
                let data = if st.room() { st.rx.next() } else { None };
                if let (Kind::Raw, Some(d)) = (&st.kind, &data) { if st.guest_open { let d = d.clone(); st.input.extend(d); } }
                (st.kind.clone(), data)
            };
            let Some(d) = data else { break };
            // (The terminal may signal processes and wake readers: no lock held.)
            if let Kind::Tty(t) = kind { t.host_input(&d); }
        }
        {
            let mut st = p.st.lock();
            while st.tx_free() {
                let Kind::Tty(t) = &st.kind else { break };
                let mut b = [0u8; 512];
                let n = t.clone().host_take(&mut b);
                if n == 0 { break; }
                st.send(&b[..n]);
            }
            if let Kind::Tty(t) = &st.kind { let t = t.clone(); drop(st); t.wake_writers(); }
        }
        p.wq.wake_all();
    }

    /// A control message to the host.
    fn control(&self, port: u32, event: u16, value: u16) {
        let Some((_, tx)) = &self.ctl else { return };
        let mut g = tx.lock();
        let (q, (v, bus)) = &mut *g;
        unsafe { core::ptr::write_volatile(*v as *mut u64, port as u64 | (event as u64) << 32 | (value as u64) << 48) };
        let _ = q.exec(&[Buf::to_device(*bus, 8)], false, 1000);
    }

    /// A control message from the host.
    fn message(&self, m: &[u8]) {
        if m.len() < 8 { return; }
        let id = u32::from_le_bytes(m[..4].try_into().unwrap());
        let (event, value) = (u16::from_le_bytes([m[4], m[5]]), u16::from_le_bytes([m[6], m[7]]));
        let Some(p) = self.ports.get(id as usize) else {
            if event == PORT_ADD { self.control(id, PORT_READY, 0); } // refused
            return;
        };
        match event {
            PORT_ADD => {
                p.st.lock().present = true;
                self.control(id, PORT_READY, 1);
            }
            PORT_REMOVE => self.remove(p),
            CONSOLE_PORT if value != 0 => {
                self.make_tty(p);
                // A console is open from the start: what it prints is wanted.
                self.control(id, PORT_OPEN, 1);
            }
            RESIZE if m.len() >= 12 => self.resize(p, u16::from_le_bytes([m[8], m[9]]), u16::from_le_bytes([m[10], m[11]])),
            PORT_OPEN => {
                // The first we hear of a port that isn't a console.
                self.make_raw(p);
                p.st.lock().host_open = value != 0;
                p.wq.wake_all();
            }
            PORT_NAME => {
                let end = m[8..].iter().position(|&b| b == 0).map_or(m.len(), |n| 8 + n);
                let name: String = String::from_utf8_lossy(&m[8..end]).chars().map(|c| if c == '/' || c.is_control() { '_' } else { c }).collect();
                self.make_raw(p);
                let mut st = p.st.lock();
                if matches!(st.kind, Kind::Raw) && st.name.is_empty() && !name.is_empty() && name != "." && name != ".." {
                    st.name = name.clone();
                    drop(st);
                    let _ = devfs::add_char_node(&alloc::format!("virtio-ports/{}", name), 0o600, self.major, self.minor(p));
                    crate::serial_println!("[virtio] console port {}: \"{}\"", p.id, name);
                }
            }
            _ => {}
        }
    }

    fn minor(&self, p: &Port) -> u32 { self.index * MAX_PORTS + p.id }

    fn make_tty(&self, p: &Port) {
        let mut ttys = TTYS.lock();
        let mut st = p.st.lock();
        if !matches!(st.kind, Kind::Unknown) { return; }
        let n = ttys.len() as u32;
        let t = Pty::for_host(n);
        ttys.push(t.clone());
        st.kind = Kind::Tty(t);
        drop(st);
        drop(ttys);
        let _ = devfs::add_char_node(&alloc::format!("hvc{}", n), 0o600, HVC_MAJOR, n);
    }

    fn make_raw(&self, p: &Port) {
        {
            let mut st = p.st.lock();
            if !matches!(st.kind, Kind::Unknown) { return; }
            st.kind = Kind::Raw;
        }
        let _ = devfs::add_char_node(&alloc::format!("vport{}p{}", self.index, p.id), 0o600, self.major, self.minor(p));
    }

    fn resize(&self, p: &Port, cols: u16, rows: u16) {
        let kind = p.st.lock().kind.clone();
        if let Kind::Tty(t) = kind { if cols != 0 && rows != 0 { t.resize(rows, cols); } }
    }

    /// Unplugged. A terminal stays (silent); a raw port's nodes go, its program sees a
    /// hang-up.
    fn remove(&self, p: &Port) {
        let name = {
            let mut st = p.st.lock();
            (st.present, st.host_open) = (false, false);
            if !matches!(st.kind, Kind::Raw) { return; }
            st.kind = Kind::Unknown;
            core::mem::take(&mut st.name)
        };
        devfs::remove_node(&alloc::format!("vport{}p{}", self.index, p.id));
        if !name.is_empty() { devfs::remove_node(&alloc::format!("virtio-ports/{}", name)); }
        p.wq.wake_all();
    }
}

/// An open /dev/vportDpN.
struct PortFile {
    c: Arc<Console>,
    port: usize,
    /// `open` succeeded (a file refused with EBUSY is released too).
    opened: AtomicBool,
}

fn open_port(minor: u32) -> Result<Arc<dyn FileOps>> {
    let c = CONSOLES.lock().get((minor / MAX_PORTS) as usize).cloned().ok_or(ENODEV)?;
    let port = (minor % MAX_PORTS) as usize;
    let p = c.ports.get(port).ok_or(ENODEV)?;
    if !p.st.lock().present { return Err(ENODEV); }
    Ok(Arc::new(PortFile { c, port, opened: AtomicBool::new(false) }))
}

impl PortFile { fn port(&self) -> &Port { &self.c.ports[self.port] } }

impl FileOps for PortFile {
    fn open(&self, _f: &File) -> Result<()> {
        {
            let mut st = self.port().st.lock();
            if st.guest_open { return Err(EBUSY); } // one program at a time, as on Linux
            st.guest_open = true;
        }
        self.opened.store(true, Ordering::Relaxed);
        self.c.control(self.port as u32, PORT_OPEN, 1);
        Ok(())
    }
    fn release(&self, _f: &File) {
        if !self.opened.load(Ordering::Relaxed) { return; }
        self.c.control(self.port as u32, PORT_OPEN, 0);
        let mut st = self.port().st.lock();
        st.guest_open = false;
        st.input.clear();
    }
    /// End of file while nothing on the host is connected.
    fn read(&self, f: &File, out: &mut [u8], _pos: &mut u64) -> Result<usize> {
        if out.is_empty() { return Ok(0); }
        let p = self.port();
        loop {
            let (got, connected) = {
                let mut st = p.st.lock();
                let n = out.len().min(st.input.len());
                (st.input.drain(..n).collect::<Vec<u8>>(), st.host_open)
            };
            if !got.is_empty() {
                out[..got.len()].copy_from_slice(&got);
                WQ.wake_all(); // room for more
                return Ok(got.len());
            }
            if !connected { return Ok(0); }
            if f.nonblock() { return Err(EAGAIN); }
            p.wq.wait_event_interruptible(|| { let s = p.st.lock(); !s.input.is_empty() || !s.host_open }).map_err(|_| ERESTARTSYS)?;
        }
    }
    fn write(&self, f: &File, data: &[u8], _pos: &mut u64) -> Result<usize> {
        let p = self.port();
        let mut done = 0;
        while done < data.len() {
            let chunk = data[done..data.len().min(done + TX_LEN)].to_vec();
            {
                let mut st = p.st.lock();
                if !st.present { return Err(ENODEV); }
                if st.host_open && st.tx_free() {
                    st.send(&chunk);
                    done += chunk.len();
                    continue;
                }
            }
            if f.nonblock() { return if done > 0 { Ok(done) } else { Err(EAGAIN) }; }
            let r = p.wq.wait_event_interruptible(|| { let mut s = p.st.lock(); !s.present || (s.host_open && s.tx_free()) });
            if r.is_err() { return if done > 0 { Ok(done) } else { Err(ERESTARTSYS) }; }
        }
        Ok(done)
    }
    fn poll(&self, _f: &File) -> PollState {
        let mut st = self.port().st.lock();
        let free = st.tx_free();
        (!st.input.is_empty() || !st.host_open, st.host_open && free, !st.host_open)
    }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> { alloc::vec![PollWait::Shared(self.port().wq.clone())] }
    fn seekable(&self) -> bool { false }
}
