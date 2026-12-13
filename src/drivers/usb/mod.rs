//! USB: xHCI host controllers (xhci.rs), HID boot keyboards and mice (hid.rs; mice
//! become /dev/input/eventN) and mass storage (xhci/storage.rs: USB sticks become block
//! devices "usb0", "usb1", ...).
//!
//! - `handoff_all` (platform init, before the PS/2 probe): take every xHCI controller
//!   from the firmware.
//! - `init` (boot, after the heap and PCI): start every controller and enumerate what's
//!   plugged in. Never hangs: every wait is bounded, and no controller means nothing to do.
//! - `run` (kernel task): root-port hot-plug, and events if interrupts don't arrive.
//! - `/proc/usb` lists the devices.
pub mod hid;
pub mod xhci;

use crate::pci::{self, Device};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;
use crate::sync::SpinLock;
use crate::sync::mutex::Mutex;

/// xHCI controllers found by `handoff_all`: (PCI function, mapped MMIO base).
static FOUND: SpinLock<Vec<(Device, u64)>> = SpinLock::new(Vec::new());
static CONTROLLERS: SpinLock<Vec<Arc<Mutex<xhci::Xhci>>>> = SpinLock::new(Vec::new());

/// Bumped by every xHCI interrupt; `EVENT_WQ` is woken with it. A task waiting for a
/// transfer under a controller lock sleeps on these instead of spinning.
pub(crate) static IRQ_SEQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub(crate) static EVENT_WQ: crate::sync::waitqueue::WaitQueue = crate::sync::waitqueue::WaitQueue::new();

fn is_xhci(d: &Device) -> bool { d.read(0x08) >> 8 == 0x0C_03_30 }

/// Find xHCI controllers, map them and do the BIOS/OS handoff. Idempotent.
pub fn handoff_all() {
    static DONE: spin::Once<()> = spin::Once::new();
    DONE.call_once(|| {
        for d in pci::scan().into_iter().filter(is_xhci) {
            let Some(pci::Bar::Memory { addr, size, .. }) = d.bar_info(0) else {
                crate::serial_println!("[xhci] {:02x}:{:02x}.{}: BAR0 is not MMIO, skipped", d.bus, d.dev, d.func);
                continue;
            };
            let base = match crate::vmm::ioremap(addr, size.max(0x1000), crate::pat::CacheType::Uncached) {
                Ok(b) => b,
                Err(e) => { crate::serial_println!("[xhci] ioremap failed: {}", e); continue; }
            };
            d.enable_bus_master();
            let r = xhci::handoff(base);
            crate::serial_println!("[xhci] {:02x}:{:02x}.{} {:04x}:{:04x}: BIOS handoff: {}", d.bus, d.dev, d.func, d.vendor, d.device, r);
            x86_64::instructions::interrupts::without_interrupts(|| FOUND.lock().push((d, base)));
        }
    });
}

/// MSI-X, MSI or INTx for a controller; one handler serves all of them.
pub(crate) fn setup_irq(d: &Device) -> String {
    if let Ok(x) = crate::msi::enable_msix(d, 1, irq_handler) {
        let s = alloc::format!("MSI-X vector {:#x}", x.vectors[0]);
        core::mem::forget(x);
        return s;
    }
    if let Ok(m) = crate::msi::enable_msi(d, 1, irq_handler) {
        return alloc::format!("MSI vector {:#x}", m.vector);
    }
    use crate::interrupts::{request_irq, IrqSource};
    match request_irq(IrqSource::PciIntx(d.irq_line()), irq_handler) {
        Ok(v) => alloc::format!("INTx line {} (vector {:#x})", d.irq_line(), v),
        Err(e) => alloc::format!("no interrupt ({}): polled", e),
    }
}

/// Interrupt-acknowledge registers of the running controllers (the handler can't take
/// the controller locks: their owners may be enumerating with interrupts on).
static ACK_REGS: SpinLock<Vec<(u64, u64)>> = SpinLock::new(Vec::new());

/// Top half: acknowledge (interrupter IP, USBSTS.EINT; needed for INTx) and hand the
/// event ring to the workqueue.
fn irq_handler() -> u8 {
    xhci::IRQS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    for &(iman, sts) in ACK_REGS.lock().iter() {
        unsafe {
            core::ptr::write_volatile(iman as *mut u32, core::ptr::read_volatile(iman as *const u32) | 1); // IP: RW1C
            core::ptr::write_volatile(sts as *mut u32, 1 << 3); // EINT: RW1C
        }
    }
    IRQ_SEQ.fetch_add(1, core::sync::atomic::Ordering::Release);
    EVENT_WQ.wake_all();
    event_work().queue();
    crate::interrupts::IRQ_NONE
}

/// Bottom half (process context): drain the event rings (HID reports become key
/// presses here), and deal with port changes.
fn event_work() -> &'static crate::workqueue::Work {
    static W: spin::Once<crate::workqueue::Work> = spin::Once::new();
    W.call_once(|| crate::workqueue::Work::new("xhci-events", service))
}

fn service() {
    let list = CONTROLLERS.lock().clone();
    for c in &list {
        {
            let mut x = c.lock();
            x.poll();
            if x.port_events != 0 { x.handle_port_changes(); }
        }
        register_disks(c);
    }
}

/// Mass-storage devices the controller brought up become block devices. Outside the
/// controller lock: registering reads the partition table through it.
fn register_disks(c: &Arc<Mutex<xhci::Xhci>>) {
    static NEXT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    let slots = core::mem::take(&mut c.lock().new_disks);
    for slot in slots {
        let Some((sectors, model)) = c.lock().disk_info(slot) else { continue };
        let name = alloc::format!("usb{}", NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed));
        crate::block::register(Arc::new(xhci::UsbDisk { ctrl: c.clone(), slot, name, sectors, model }));
    }
}

/// Tests only (tests/usbstick_panic.rs): take the first controller's lock and never
/// release it, as code that panicked inside the driver would have.
pub fn hold_a_controller_lock_for_tests() {
    let c = x86_64::instructions::interrupts::without_interrupts(|| CONTROLLERS.lock().first().cloned());
    if let Some(c) = c { core::mem::forget(c.lock()); }
}

/// Panic path: break the controller locks (the other CPUs are stopped) so the log can
/// still be written to a USB stick.
pub unsafe fn force_unlock() {
    unsafe {
        if CONTROLLERS.is_locked() { CONTROLLERS.force_unlock(); }
        for c in CONTROLLERS.lock().iter() { if c.is_locked() { c.unlock_raw(); } }
    }
}

/// Start every controller found by `handoff_all` and enumerate its devices. Returns
/// a summary for the boot log. Idempotent.
pub fn init() -> String {
    handoff_all();
    static DONE: spin::Once<String> = spin::Once::new();
    DONE.call_once(|| {
        let found = x86_64::instructions::interrupts::without_interrupts(|| FOUND.lock().clone());
        if found.is_empty() {
            crate::hw::skipped("xhci", "no USB 3 (xHCI) controller");
            return String::from("no xHCI controller");
        }
        for (i, (d, base)) in found.into_iter().enumerate() {
            match xhci::Xhci::init(d, i, base) {
                Ok(x) => {
                    let c = Arc::new(Mutex::new(x));
                    x86_64::instructions::interrupts::without_interrupts(|| CONTROLLERS.lock().push(c.clone()));
                    let regs = c.lock().ack_regs();
                    ACK_REGS.lock().push(regs);
                    c.lock().scan_ports();
                    register_disks(&c);
                }
                Err(e) => crate::serial_println!("[xhci] {}: {:04x}:{:04x} not started: {}", i, d.vendor, d.device, e),
            }
        }
        summary()
    }).clone()
}

pub fn summary() -> String {
    let list = x86_64::instructions::interrupts::without_interrupts(|| CONTROLLERS.lock().clone());
    let (mut devs, mut kbds, mut mice, mut disks) = (0, 0, 0, 0);
    for c in &list {
        let x = c.lock();
        let d = x.devices();
        devs += d.len();
        kbds += x.keyboards();
        mice += x.mice();
        disks += d.iter().filter(|i| x.disk_info(i.slot).is_some()).count();
    }
    alloc::format!("{} xHCI controller(s), {} device(s), {} keyboard(s), {} mouse(s), {} disk(s)", list.len(), devs, kbds, mice, disks)
}

/// Keyboards currently attached (all controllers).
pub fn keyboards() -> usize {
    let list = x86_64::instructions::interrupts::without_interrupts(|| CONTROLLERS.lock().clone());
    list.iter().map(|c| c.lock().keyboards()).sum()
}

/// Mice currently attached (all controllers).
pub fn mice() -> usize {
    let list = x86_64::instructions::interrupts::without_interrupts(|| CONTROLLERS.lock().clone());
    list.iter().map(|c| c.lock().mice()).sum()
}

/// /proc/usb
pub fn describe() -> String {
    let mut s = String::new();
    let list = x86_64::instructions::interrupts::without_interrupts(|| CONTROLLERS.lock().clone());
    if list.is_empty() { s.push_str("no xHCI controller\n"); }
    for c in &list {
        let x = c.lock();
        let _ = writeln!(s, "xhci{}: {:04x}:{:04x}, {} root ports, {}", x.index, x.pci.vendor, x.pci.device, x.max_ports, x.irq);
        for d in x.devices() {
            let _ = writeln!(s, "  slot {:>2}  port {} route {:#07x}  {:<5} speed  {}{}", d.slot, d.port, d.route, d.speed, d.desc,
                if d.hub_ports > 0 { alloc::format!(" ({} ports)", d.hub_ports) } else { String::new() });
        }
    }
    s
}

/// Hot-plug on root ports, and a safety net for lost interrupts: delayed work every
/// 250 ms.
pub fn start_background() {
    static WORK: spin::Once<crate::workqueue::DelayedWork> = spin::Once::new();
    let w = WORK.call_once(|| crate::workqueue::DelayedWork::new("usb-poll", || {
        service();
        WORK.get().unwrap().queue(250);
    }));
    w.queue(250);
}
