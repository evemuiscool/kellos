//! TAP devices (/dev/net/tun, misc 10:200): TUNSETIFF on an open /dev/net/tun makes an
//! Ethernet interface (`tapN`, or the name asked for) whose wire is the file. A frame
//! written to the file is received by the stack, a frame the stack sends is read from
//! it. The interface goes away when the file is closed (no TUNSETPERSIST).
//!
//! syzkaller injects packets this way (its `syz_tun`). IFF_TUN (IP packets without an
//! Ethernet header), IFF_VNET_HDR and multiqueue are refused (EINVAL); IFF_NAPI is taken
//! and changes nothing.
use crate::net::{self, iface::Iface, ns::Ns, NetDevice};
use crate::sync::{wait_on, SpinLockNoIrq, WaitError, WaitOpts, WaitQueue};
use crate::syscall::errno::*;
use crate::syscall::{read_user, write_user};
use crate::vfs::file::{File, FileOps, PollState, PollWait};
use crate::vfs::Result;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

pub const MISC_MAJOR: u32 = 10;
pub const TUN_MINOR: u32 = 200;

const IFF_TUN: u16 = 0x0001;
const IFF_TAP: u16 = 0x0002;
const IFF_NAPI: u16 = 0x0010;
const IFF_NO_PI: u16 = 0x1000;
const IFF_ONE_QUEUE: u16 = 0x2000;
const IFF_TUN_EXCL: u16 = 0x8000;
/// The flags TUNSETIFF takes (and TUNGETFEATURES reports).
const FEATURES: u16 = IFF_TAP | IFF_NAPI | IFF_NO_PI | IFF_ONE_QUEUE | IFF_TUN_EXCL;

// _IOW / _IOR('T', nr, int)
const TUNSETIFF: u64 = 0x400454ca;
const TUNSETPERSIST: u64 = 0x400454cb;
const TUNGETFEATURES: u64 = 0x800454cf;
const TUNGETIFF: u64 = 0x800454d2;

/// struct ifreq: the name, then (here) the flags.
type IfReq = [u8; 40];
const ETH_HLEN: usize = 14;
/// struct tun_pi (flags, protocol) before each frame unless IFF_NO_PI.
const PI_LEN: usize = 4;
/// tun_pi flag: the frame didn't fit the reader's buffer.
const TUN_PKT_STRIP: u16 = 0x0001;
/// Frames waiting in each direction, at most.
const QUEUE_MAX: usize = 1000;
/// The biggest frame written: an Ethernet header and up to 64 KiB of payload. Like
/// Linux's, the stack gets frames bigger than its MTU.
const FRAME_MAX: usize = ETH_HLEN + 65535;

/// The wire between the interface and the file.
struct Wire {
    /// Written by the user, for the stack to receive.
    rx: VecDeque<Vec<u8>>,
    /// Sent by the stack, for the user to read.
    tx: VecDeque<Vec<u8>>,
}

struct Shared {
    wire: SpinLockNoIrq<Wire>,
    /// Readers waiting for `tx`.
    wq: Arc<WaitQueue>,
}

/// The interface's side.
struct TapDev {
    shared: Arc<Shared>,
    mac: [u8; 6],
}

impl NetDevice for TapDev {
    fn name(&self) -> String { String::from("tun") }
    fn kind(&self) -> Option<&'static str> { Some("tun") }
    fn mac(&self) -> [u8; 6] { self.mac }
    fn link_up(&self) -> bool { true }
    fn irq_desc(&self) -> String { String::from("no IRQ (TAP)") }
    fn send(&mut self, frame: &[u8]) -> bool {
        {
            let mut w = self.shared.wire.lock();
            if w.tx.len() >= QUEUE_MAX { return false; }
            w.tx.push_back(frame.to_vec());
        }
        self.shared.wq.wake_all();
        true
    }
    fn recv(&mut self) -> Option<Vec<u8>> { self.shared.wire.lock().rx.pop_front() }
    fn set_mac(&mut self, mac: [u8; 6]) -> bool { self.mac = mac; true }
}

/// The interface a file is attached to.
struct Attached {
    index: u32,
    name: String,
    flags: u16,
    shared: Arc<Shared>,
}

/// One open /dev/net/tun: nothing until TUNSETIFF.
struct TunFile {
    /// Where the interface is made: the network namespace the file was opened in.
    ns: Ns,
    dev: SpinLockNoIrq<Option<Attached>>,
}

/// Register the misc major (10) and make /dev/net/tun (200) and /dev/rfkill (242,
/// net/wifi/rfkill.rs). /dev/hwrng (183) is made by virtio/rng.rs if there is a device.
pub fn init() {
    let _ = crate::vfs::chrdev::register(MISC_MAJOR, "misc", open);
    let _ = crate::vfs::devfs::add_char_node("net/tun", 0o666, MISC_MAJOR, TUN_MINOR);
    let _ = crate::vfs::devfs::add_char_node("rfkill", 0o664, MISC_MAJOR, crate::net::wifi::rfkill::MINOR);
}

fn open(minor: u32) -> Result<Arc<dyn FileOps>> {
    match minor {
        TUN_MINOR => Ok(Arc::new(TunFile { ns: net::ns::current(), dev: SpinLockNoIrq::new(None) })),
        crate::net::wifi::rfkill::MINOR => crate::net::wifi::rfkill::open(),
        crate::drivers::virtio::rng::HWRNG_MINOR => crate::drivers::virtio::rng::open(),
        crate::net::vsock::DEV_MINOR => crate::net::vsock::open(),
        _ => Err(ENODEV),
    }
}

/// Make the interface: `want` is a name, a template with one "%d", or empty ("tap%d").
fn create(n: &mut net::Net, want: &str, shared: &Arc<Shared>) -> core::result::Result<(u32, String), i64> {
    let template = if want.is_empty() { "tap%d" } else { want };
    let name = match template.matches("%d").count() {
        0 => {
            if n.iface_by_name(template).is_some() { return Err(EBUSY); }
            String::from(template)
        }
        1 => (0..1000).map(|k| template.replacen("%d", &format!("{}", k), 1))
            .find(|c| n.iface_by_name(c).is_none()).ok_or(ENFILE)?,
        _ => return Err(EINVAL),
    };
    if !net::iface::valid_name(&name) { return Err(EINVAL); }
    let index = net::iface::next_index();
    let mac = net::iface::random_mac(); // as Linux gives a TAP
    let dev = TapDev { shared: shared.clone(), mac };
    // Down until someone brings it up, and configured by hand (no DHCP client).
    n.ifaces.push(Iface::new(index, name.clone(), Some(Box::new(dev))));
    n.changed();
    crate::serial_println!("[net] {}: TAP device, {}", name, net::fmt_mac(mac));
    Ok((index, name))
}

impl TunFile {
    fn attached(&self) -> Result<(Arc<Shared>, u16)> {
        self.dev.lock().as_ref().map(|a| (a.shared.clone(), a.flags)).ok_or(EBADFD)
    }

    fn set_iff(&self, arg: u64) -> Result<u64> {
        let mut ifr: IfReq = read_user(arg)?;
        let flags = u16::from_ne_bytes([ifr[16], ifr[17]]);
        if flags & !FEATURES != 0 || flags & (IFF_TUN | IFF_TAP) != IFF_TAP { return Err(EINVAL); }
        let end = ifr[..16].iter().position(|&b| b == 0).unwrap_or(16);
        let want = core::str::from_utf8(&ifr[..end]).map_err(|_| EINVAL)?;
        if !net::ns::capable(&self.ns, crate::cred::CAP_NET_ADMIN) { return Err(EPERM); }
        let name = {
            let mut dev = self.dev.lock();
            if dev.is_some() { return Err(EINVAL); }
            let shared = Arc::new(Shared {
                wire: SpinLockNoIrq::new(Wire { rx: VecDeque::new(), tx: VecDeque::new() }),
                wq: WaitQueue::new_arc(),
            });
            let (index, name) = net::ns::with(&self.ns, |n| create(n, want, &shared))?;
            *dev = Some(Attached { index, name: name.clone(), flags, shared });
            name
        };
        // The name chosen goes back (for a template).
        ifr[..16].fill(0);
        ifr[..name.len()].copy_from_slice(name.as_bytes());
        write_user(arg, ifr)?;
        Ok(0)
    }

    fn get_iff(&self, arg: u64) -> Result<u64> {
        let (index, flags) = self.dev.lock().as_ref().map(|a| (a.index, a.flags)).ok_or(EBADFD)?;
        // Its name now (it may have been renamed).
        let name = net::ns::each(|n| n.iface(index).map(|i| i.name.clone())).unwrap_or_default();
        let mut ifr: IfReq = [0; 40];
        ifr[..name.len()].copy_from_slice(name.as_bytes());
        ifr[16..18].copy_from_slice(&flags.to_ne_bytes());
        write_user(arg, ifr)?;
        Ok(0)
    }
}

impl FileOps for TunFile {
    fn read(&self, f: &File, buf: &mut [u8], _pos: &mut u64) -> Result<usize> {
        let (shared, flags) = self.attached()?;
        let pi = if flags & IFF_NO_PI == 0 { PI_LEN } else { 0 };
        if buf.len() < pi { return Err(EINVAL); }
        loop {
            let frame = shared.wire.lock().tx.pop_front();
            if let Some(fr) = frame {
                // `buf` may be user memory: written with no lock held.
                let k = fr.len().min(buf.len() - pi);
                if pi != 0 {
                    let strip = if k < fr.len() { TUN_PKT_STRIP } else { 0 };
                    buf[..2].copy_from_slice(&strip.to_ne_bytes());
                    buf[2..4].copy_from_slice(if fr.len() >= ETH_HLEN { &fr[12..14] } else { &[0u8, 0][..] });
                }
                buf[pi..pi + k].copy_from_slice(&fr[..k]);
                return Ok(pi + k);
            }
            if f.nonblock() { return Err(EAGAIN); }
            if let Err(WaitError::Interrupted) = wait_on(&[&shared.wq], WaitOpts::INTERRUPTIBLE, || !shared.wire.lock().tx.is_empty()) {
                return Err(ERESTARTSYS);
            }
        }
    }

    fn write(&self, _f: &File, buf: &[u8], _pos: &mut u64) -> Result<usize> {
        let (shared, flags) = self.attached()?;
        let pi = if flags & IFF_NO_PI == 0 { PI_LEN } else { 0 };
        if buf.len() < pi + ETH_HLEN || buf.len() > pi + FRAME_MAX { return Err(EINVAL); }
        let frame = buf[pi..].to_vec(); // user memory: copied with no lock held
        {
            let mut w = shared.wire.lock();
            // A full queue drops the frame, like a full backlog on Linux.
            if w.rx.len() >= QUEUE_MAX { return Ok(buf.len()); }
            w.rx.push_back(frame);
        }
        // Received now, in the writer's context (like Linux's tun_get_user): what the
        // frame causes (a reply to read, a socket woken) is there when write returns.
        net::poll();
        Ok(buf.len())
    }

    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> Result<u64> {
        match cmd {
            TUNSETIFF => self.set_iff(arg),
            TUNGETIFF => self.get_iff(arg),
            TUNGETFEATURES => { write_user(arg, FEATURES as u32)?; Ok(0) }
            // Not persistent is what every TAP is.
            TUNSETPERSIST if arg == 0 => Ok(0),
            _ => Err(EINVAL),
        }
    }

    fn poll(&self, _f: &File) -> PollState {
        match self.dev.lock().as_ref() {
            Some(a) => (!a.shared.wire.lock().tx.is_empty(), true, false),
            None => (false, false, true), // Linux: EPOLLERR until TUNSETIFF
        }
    }

    fn poll_queues(&self, _f: &File) -> Vec<PollWait> {
        self.dev.lock().as_ref().map(|a| alloc::vec![PollWait::Shared(a.shared.wq.clone())]).unwrap_or_default()
    }

    fn release(&self, _f: &File) {
        let Some(a) = self.dev.lock().take() else { return };
        net::ns::each(|n| -> Option<()> { n.remove_iface(a.index); None }); // wherever it was moved to
        crate::serial_println!("[net] {}: TAP device closed", a.name);
        a.shared.wq.wake_all();
    }

    fn seekable(&self) -> bool { false }
}
