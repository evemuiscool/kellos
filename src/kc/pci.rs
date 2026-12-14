//! PCI devices, drivers, interrupts and DMA for C.
//!
//! Every PCI function gets one `struct pci_dev` the first time C asks for devices
//! (BARs sized then, before any driver touches the device); they are never freed, so
//! C may keep pointers. Drivers bind by ID table in `pci_register_driver`.
//!
//! Interrupts: every vector a C driver uses is handled by `c_irq_entry`, which looks
//! up the C handlers registered for the vector being delivered (`request_irq`).
use crate::dma::{self, DmaDevice, Direction};
use crate::interrupts::{self, IrqSource};
use crate::msi::{self, Msi, MsiX};
use crate::pci::{self, Bar, Device};
use crate::sync::{Mutex, SpinLock};
use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_uint, c_ulong, c_void};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const EINVAL: c_int = 22;
const ENOSPC: c_int = 28;
const EBUSY: c_int = 16;

#[repr(C)]
pub struct CDevice {
    pub dma_mask: u64,
    pub coherent_dma_mask: u64,
    pub driver_data: *mut c_void,
    pub name: *const c_char,
    pub rk: *mut PdevState,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CResource { pub start: u64, pub end: u64, pub flags: c_ulong }

#[repr(C)]
pub struct CPciDev {
    pub dev: CDevice,
    pub vendor: u16,
    pub device: u16,
    pub subsystem_vendor: u16,
    pub subsystem_device: u16,
    pub class: u32,
    pub revision: u8,
    pub hdr_type: u8,
    pub bus_number: u8,
    pub devfn: u8,
    pub domain: u16,
    pub pin: u8,
    pub irq_line: u8,
    pub irq: c_uint,
    pub resource: [CResource; 7],
    pub driver: *const CPciDriver,
    pub rk: *mut PdevState,
}

#[repr(C)]
pub struct CPciDeviceId {
    pub vendor: u32,
    pub device: u32,
    pub subvendor: u32,
    pub subdevice: u32,
    pub class: u32,
    pub class_mask: u32,
    pub driver_data: c_ulong,
}

#[repr(C)]
pub struct CPciDriver {
    pub name: *const c_char,
    pub id_table: *const CPciDeviceId,
    pub probe: Option<unsafe extern "C" fn(*mut CPciDev, *const CPciDeviceId) -> c_int>,
    pub remove: Option<unsafe extern "C" fn(*mut CPciDev)>,
    pub rk: *mut c_void,
}

enum Irqs { None, Msi(Msi), MsiX(MsiX), Intx { line: u8 } }

/// Kernel-side state of one C `pci_dev`.
pub struct PdevState {
    pub dev: Device,
    irqs: Mutex<(Irqs, Vec<u8>)>,
}

struct DevPtr(*mut CPciDev);
unsafe impl Send for DevPtr {}

/// Every function, in scan order. Mutex: held across binding (probe may sleep).
static DEVICES: Mutex<Option<Vec<DevPtr>>> = Mutex::new(None);

const IORESOURCE_IO: c_ulong = 0x100;
const IORESOURCE_MEM: c_ulong = 0x200;
const IORESOURCE_PREFETCH: c_ulong = 0x2000;
const IORESOURCE_MEM_64: c_ulong = 0x10_0000;

fn make(d: Device) -> *mut CPciDev {
    let mut res = [CResource { start: 0, end: 0, flags: 0 }; 7];
    for n in 0..6u8 {
        res[n as usize] = match d.bar_info(n) {
            Some(Bar::Memory { addr, size, prefetchable, is64 }) if size != 0 => CResource {
                start: addr, end: addr + size - 1,
                // Low bits as Linux keeps them (the BAR register's own type bits, which
                // NVIDIA's glue tests): 0x4 = 64-bit, 0x8 = prefetchable.
                flags: IORESOURCE_MEM | if prefetchable { IORESOURCE_PREFETCH | 0x8 } else { 0 } | if is64 { IORESOURCE_MEM_64 | 0x4 } else { 0 },
            },
            Some(Bar::Io { port, size }) if size != 0 => CResource { start: port as u64, end: (port + size - 1) as u64, flags: IORESOURCE_IO | 0x1 },
            _ => CResource { start: 0, end: 0, flags: 0 },
        };
    }
    let name: &'static mut str = format!("0000:{:02x}:{:02x}.{}\0", d.bus, d.dev, d.func).leak();
    let subsys = if d.header_type() == 0 { d.read(0x2C) } else { 0 };
    let st = Box::into_raw(Box::new(PdevState { dev: d, irqs: Mutex::new((Irqs::None, Vec::new())) }));
    Box::into_raw(Box::new(CPciDev {
        dev: CDevice { dma_mask: u32::MAX as u64, coherent_dma_mask: u32::MAX as u64, driver_data: core::ptr::null_mut(), name: name.as_ptr() as *const c_char, rk: st },
        vendor: d.vendor, device: d.device,
        subsystem_vendor: subsys as u16, subsystem_device: (subsys >> 16) as u16,
        class: d.read(0x08) >> 8, revision: d.read8(0x08), hdr_type: d.read8(0x0E),
        bus_number: d.bus, devfn: d.dev << 3 | d.func, domain: 0,
        pin: d.irq_pin(), irq_line: d.irq_line(), irq: 0,
        resource: res, driver: core::ptr::null(), rk: st,
    }))
}

fn with_devices<R>(f: impl FnOnce(&[DevPtr]) -> R) -> R {
    let mut g = DEVICES.lock();
    let v = g.get_or_insert_with(|| pci::scan().into_iter().map(|d| DevPtr(make(d))).collect());
    f(v)
}

/// All C `pci_dev`s (made on first use).
pub fn devices() -> Vec<*mut CPciDev> { with_devices(|v| v.iter().map(|p| p.0).collect()) }

/// Whether a C driver is bound to a PCI function of `vendor` (e.g. NVIDIA's 0x10de).
/// Doesn't make the `pci_dev`s if C never asked for them (then nothing is bound).
pub fn driver_bound(vendor: u16) -> bool {
    DEVICES.lock().as_ref().is_some_and(|v| v.iter().any(|d| unsafe { (*d.0).vendor == vendor && !(*d.0).driver.is_null() }))
}

unsafe fn state<'a>(p: *const CPciDev) -> &'a PdevState { unsafe { &*(*p).rk } }

fn id_matches(id: &CPciDeviceId, p: &CPciDev) -> bool {
    let any = |want: u32, have: u16| want == u32::MAX || want == have as u32;
    any(id.vendor, p.vendor) && any(id.device, p.device) && any(id.subvendor, p.subsystem_vendor)
        && any(id.subdevice, p.subsystem_device) && (id.class ^ p.class) & id.class_mask == 0
}

fn id_end(id: &CPciDeviceId) -> bool { id.vendor == 0 && id.device == 0 && id.class_mask == 0 && id.subvendor == 0 }

unsafe fn find_id(drv: *const CPciDriver, p: &CPciDev) -> Option<*const CPciDeviceId> {
    let mut id = unsafe { (*drv).id_table };
    if id.is_null() { return None; }
    loop {
        let i = unsafe { &*id };
        if id_end(i) { return None; }
        if id_matches(i, p) { return Some(id); }
        id = unsafe { id.add(1) };
    }
}

#[no_mangle]
unsafe extern "C" fn pci_register_driver(drv: *mut CPciDriver) -> c_int {
    crate::sync::percpu::might_sleep();
    let name = unsafe { super::cstr((*drv).name) };
    with_devices(|devs| {
        for d in devs {
            let p = unsafe { &mut *d.0 };
            if !p.driver.is_null() { continue; }
            let Some(id) = (unsafe { find_id(drv, p) }) else { continue };
            let Some(probe) = (unsafe { (*drv).probe }) else { continue };
            p.driver = drv;
            let r = unsafe { probe(p, id) };
            if r < 0 {
                p.driver = core::ptr::null();
                crate::serial_println!("[kc] {}: probe of {} failed: errno {}", name, unsafe { super::cstr(p.dev.name) }, -r);
            }
        }
    });
    0
}

#[no_mangle]
unsafe extern "C" fn pci_unregister_driver(drv: *mut CPciDriver) {
    with_devices(|devs| {
        for d in devs {
            let p = unsafe { &mut *d.0 };
            if p.driver != drv as *const _ { continue; }
            if let Some(remove) = unsafe { (*drv).remove } { unsafe { remove(p) }; }
            p.driver = core::ptr::null();
            p.dev.driver_data = core::ptr::null_mut();
        }
    });
}

unsafe fn next_after(from: *mut CPciDev, mut pred: impl FnMut(&CPciDev) -> bool) -> *mut CPciDev {
    with_devices(|devs| {
        let start = if from.is_null() { 0 } else { devs.iter().position(|d| d.0 == from).map_or(devs.len(), |i| i + 1) };
        devs[start..].iter().find(|d| pred(unsafe { &*d.0 })).map_or(core::ptr::null_mut(), |d| d.0)
    })
}

#[no_mangle]
unsafe extern "C" fn pci_get_device(vendor: c_uint, device: c_uint, from: *mut CPciDev) -> *mut CPciDev {
    unsafe { next_after(from, |p| (vendor == u32::MAX || vendor == p.vendor as u32) && (device == u32::MAX || device == p.device as u32)) }
}

#[no_mangle]
unsafe extern "C" fn pci_get_class(class: c_uint, from: *mut CPciDev) -> *mut CPciDev {
    unsafe { next_after(from, |p| p.class == class) }
}

#[no_mangle]
unsafe extern "C" fn pci_get_domain_bus_and_slot(domain: c_int, bus: c_uint, devfn: c_uint) -> *mut CPciDev {
    if domain != 0 { return core::ptr::null_mut(); }
    unsafe { next_after(core::ptr::null_mut(), |p| p.bus_number as u32 == bus && p.devfn as u32 == devfn) }
}

// ---------------- config space ----------------

fn cfg_ok(where_: c_int, width: c_int) -> bool {
    where_ >= 0 && (where_ as u32) + width as u32 <= pci::config_space_size() as u32 && where_ % width == 0
}

macro_rules! cfg_read {
    ($name:ident, $t:ty, $w:expr, $get:ident) => {
        #[no_mangle]
        unsafe extern "C" fn $name(p: *const CPciDev, where_: c_int, val: *mut $t) -> c_int {
            if !cfg_ok(where_, $w) { unsafe { *val = <$t>::MAX }; return -EINVAL; }
            unsafe { *val = state(p).dev.$get(where_ as u16) };
            0
        }
    };
}
cfg_read!(pci_read_config_byte, u8, 1, read8);
cfg_read!(pci_read_config_word, u16, 2, read16);
cfg_read!(pci_read_config_dword, u32, 4, read);

macro_rules! cfg_write {
    ($name:ident, $t:ty, $w:expr) => {
        #[no_mangle]
        unsafe extern "C" fn $name(p: *const CPciDev, where_: c_int, val: $t) -> c_int {
            if !cfg_ok(where_, $w) { return -EINVAL; }
            let d = unsafe { state(p) }.dev;
            pci::write_sized(d.bus, d.dev, d.func, where_ as u16, val as u32, $w);
            0
        }
    };
}
cfg_write!(pci_write_config_byte, u8, 1);
cfg_write!(pci_write_config_word, u16, 2);
cfg_write!(pci_write_config_dword, u32, 4);

#[no_mangle]
unsafe extern "C" fn pci_find_capability(p: *mut CPciDev, cap: c_int) -> c_int {
    unsafe { state(p) }.dev.find_capability(cap as u8).map_or(0, |o| o as c_int)
}

#[no_mangle]
unsafe extern "C" fn pci_find_ext_capability(p: *mut CPciDev, cap: c_int) -> c_int {
    unsafe { state(p) }.dev.extended_capabilities().into_iter().find(|&(id, _, _)| id as c_int == cap).map_or(0, |(_, _, o)| o as c_int)
}

#[no_mangle]
unsafe extern "C" fn pci_enable_device(p: *mut CPciDev) -> c_int {
    let d = unsafe { state(p) }.dev;
    let mut cmd = d.command();
    for r in unsafe { &(&(*p).resource)[..6] } {
        if r.flags & IORESOURCE_IO != 0 { cmd |= pci::CMD_IO; }
        if r.flags & IORESOURCE_MEM != 0 { cmd |= pci::CMD_MEM; }
    }
    d.set_command(cmd);
    0
}

#[no_mangle]
unsafe extern "C" fn pci_disable_device(p: *mut CPciDev) {
    let d = unsafe { state(p) }.dev;
    d.set_command(d.command() & !pci::CMD_BUS_MASTER);
}

#[no_mangle]
unsafe extern "C" fn pci_set_master(p: *mut CPciDev) {
    let d = unsafe { state(p) }.dev;
    d.set_command(d.command() | pci::CMD_BUS_MASTER);
}

#[no_mangle]
unsafe extern "C" fn pci_clear_master(p: *mut CPciDev) { unsafe { pci_disable_device(p) } }

unsafe fn iomap(p: *mut CPciDev, bar: c_int, maxlen: c_ulong, cache: u32) -> *mut c_void {
    if !(0..6).contains(&bar) { return core::ptr::null_mut(); }
    let r = unsafe { (*p).resource[bar as usize] };
    if r.flags & IORESOURCE_MEM == 0 || r.end == 0 { return core::ptr::null_mut(); }
    let mut len = r.end - r.start + 1;
    if maxlen != 0 && (maxlen as u64) < len { len = maxlen as u64; }
    super::mem::rk_ioremap(r.start, len as usize, cache)
}

#[no_mangle]
unsafe extern "C" fn pci_iomap(p: *mut CPciDev, bar: c_int, maxlen: c_ulong) -> *mut c_void { unsafe { iomap(p, bar, maxlen, 2) } }

#[no_mangle]
unsafe extern "C" fn pci_iomap_wc(p: *mut CPciDev, bar: c_int, maxlen: c_ulong) -> *mut c_void { unsafe { iomap(p, bar, maxlen, 1) } }

#[no_mangle]
unsafe extern "C" fn pci_iounmap(_p: *mut CPciDev, addr: *mut c_void) { super::mem::rk_iounmap(addr) }

// ---------------- interrupts ----------------

type CHandler = unsafe extern "C" fn(c_int, *mut c_void) -> c_int;
const SHARE: usize = 4;

#[derive(Clone, Copy)]
struct Action { handler: CHandler, dev_id: usize, shared: bool }

static ACTIONS: [SpinLock<[Option<Action>; SHARE]>; 256] = [const { SpinLock::new([None; SHARE]) }; 256];
static DISABLED: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];
/// Handlers of a vector running right now (free_irq/synchronize_irq wait for 0).
static RUNNING: [AtomicU32; 256] = [const { AtomicU32::new(0) }; 256];
/// C handler invocations per vector (tests).
pub static HANDLED: [AtomicU32; 256] = [const { AtomicU32::new(0) }; 256];
/// Devices using each legacy line for INTx (the line is freed with the last).
static INTX_USERS: SpinLock<[u8; 256]> = SpinLock::new([0; 256]);

fn c_irq_entry() -> u8 {
    let v = interrupts::current_vector() as usize;
    if DISABLED[v].load(Ordering::Acquire) { return interrupts::IRQ_NONE; }
    RUNNING[v].fetch_add(1, Ordering::AcqRel);
    let actions = *ACTIONS[v].lock();
    for a in actions.iter().flatten() {
        if unsafe { (a.handler)(v as c_int, a.dev_id as *mut c_void) } != 0 {
            HANDLED[v].fetch_add(1, Ordering::Relaxed);
        }
    }
    RUNNING[v].fetch_sub(1, Ordering::AcqRel);
    interrupts::IRQ_RESCHEDULE // a handler may have woken someone: check on the way out
}

#[no_mangle]
unsafe extern "C" fn pci_alloc_irq_vectors(p: *mut CPciDev, min: c_uint, max: c_uint, flags: c_uint) -> c_int {
    if min == 0 || max < min { return -EINVAL; }
    let st = unsafe { state(p) };
    let mut g = st.irqs.lock();
    if !matches!(g.0, Irqs::None) { return -EBUSY; }
    let d = st.dev;
    let mut why = "no interrupt type allowed";
    if flags & 4 != 0 && d.find_capability(pci::CAP_MSIX).is_some() {
        match msi::enable_msix(&d, max.min(2048) as u16, c_irq_entry) {
            Ok(x) if x.vectors.len() as u32 >= min => { g.1 = x.vectors.clone(); g.0 = Irqs::MsiX(x); }
            Ok(x) => x.disable(),
            Err(e) => why = e,
        }
    }
    if matches!(g.0, Irqs::None) && flags & 2 != 0 && d.find_capability(pci::CAP_MSI).is_some() {
        match msi::enable_msi(&d, max.min(32) as u8, c_irq_entry) {
            Ok(m) if m.count as u32 >= min => { g.1 = (m.vector..m.vector + m.count).collect(); g.0 = Irqs::Msi(m); }
            Ok(m) => m.disable(),
            Err(e) => why = e,
        }
    }
    if matches!(g.0, Irqs::None) && flags & 1 != 0 && min == 1 {
        let (pin, line) = (d.irq_pin(), d.irq_line());
        if pin == 0 || line == 0xFF { why = "no INTx line"; } else {
            match interrupts::request_irq(IrqSource::PciIntx(line), c_irq_entry) {
                Ok(vector) => {
                    INTX_USERS.lock()[line as usize] += 1;
                    d.set_intx_disabled(false);
                    g.1 = alloc::vec![vector];
                    g.0 = Irqs::Intx { line };
                }
                Err(e) => why = e,
            }
        }
    }
    if matches!(g.0, Irqs::None) {
        crate::serial_println!("[kc] {}: no interrupt vectors: {}", unsafe { super::cstr((*p).dev.name) }, why);
        return -ENOSPC;
    }
    unsafe { (*p).irq = g.1[0] as c_uint };
    g.1.len() as c_int
}

#[no_mangle]
unsafe extern "C" fn pci_free_irq_vectors(p: *mut CPciDev) {
    let st = unsafe { state(p) };
    let mut g = st.irqs.lock();
    for &v in &g.1 {
        let leftover = ACTIONS[v as usize].lock().iter().any(|a| a.is_some());
        assert!(!leftover, "pci_free_irq_vectors: vector {:#x} still has handlers (free_irq first)", v);
    }
    match core::mem::replace(&mut g.0, Irqs::None) {
        Irqs::None => {}
        Irqs::Msi(m) => m.disable(),
        Irqs::MsiX(x) => x.disable(),
        Irqs::Intx { line, .. } => {
            let last = { let mut u = INTX_USERS.lock(); u[line as usize] -= 1; u[line as usize] == 0 };
            st.dev.set_intx_disabled(true);
            if last { interrupts::free_irq(IrqSource::PciIntx(line), c_irq_entry); }
        }
    }
    g.1.clear();
    unsafe { (*p).irq = 0 };
}

#[no_mangle]
unsafe extern "C" fn pci_irq_vector(p: *mut CPciDev, nr: c_uint) -> c_int {
    let g = unsafe { state(p) }.irqs.lock();
    g.1.get(nr as usize).map_or(-EINVAL, |&v| v as c_int)
}

#[no_mangle]
unsafe extern "C" fn pci_dev_msi_enabled(p: *mut CPciDev) -> bool {
    matches!(unsafe { state(p) }.irqs.lock().0, Irqs::Msi(_) | Irqs::MsiX(_))
}

const IRQF_SHARED: c_ulong = 0x80;

#[no_mangle]
unsafe extern "C" fn request_irq(irq: c_uint, handler: Option<CHandler>, flags: c_ulong, _name: *const c_char, dev_id: *mut c_void) -> c_int {
    let Some(handler) = handler else { return -EINVAL };
    if !(interrupts::ALLOC_FIRST as c_uint..=interrupts::ALLOC_LAST as c_uint).contains(&irq)
        && !(interrupts::PIC_1_OFFSET as c_uint..interrupts::PIC_1_OFFSET as c_uint + 16).contains(&irq) {
        return -EINVAL;
    }
    let shared = flags & IRQF_SHARED != 0;
    {
        let mut a = ACTIONS[irq as usize].lock();
        if a.iter().flatten().any(|x| !x.shared || !shared) { return -EBUSY; }
        let Some(slot) = a.iter_mut().find(|s| s.is_none()) else { return -ENOSPC };
        *slot = Some(Action { handler, dev_id: dev_id as usize, shared });
    }
    // MSI vectors already point here; an INTx vector may be shared with Rust drivers.
    if interrupts::set_handler(irq as u8, c_irq_entry).is_err() {
        unsafe { free_irq(irq, dev_id) };
        return -EBUSY;
    }
    0
}

#[no_mangle]
unsafe extern "C" fn synchronize_irq(irq: c_uint) {
    if irq >= 256 { return; }
    if crate::sync::percpu::in_irq() && interrupts::current_vector() as c_uint == irq {
        panic!("synchronize_irq/free_irq({:#x}) from that interrupt's own handler", irq);
    }
    while RUNNING[irq as usize].load(Ordering::Acquire) != 0 { crate::sync::cpu_relax(); }
}

#[no_mangle]
unsafe extern "C" fn free_irq(irq: c_uint, dev_id: *mut c_void) {
    if irq >= 256 { return; }
    let found = {
        let mut a = ACTIONS[irq as usize].lock();
        let i = a.iter().position(|x| x.is_some_and(|x| x.dev_id == dev_id as usize));
        if let Some(i) = i { a[i] = None; }
        i.is_some()
    };
    if !found { crate::serial_println!("[kc] free_irq({:#x}, {:p}): not requested", irq, dev_id); return; }
    unsafe { synchronize_irq(irq) };
}

#[no_mangle]
unsafe extern "C" fn disable_irq(irq: c_uint) {
    if irq >= 256 { return; }
    DISABLED[irq as usize].store(true, Ordering::Release);
    unsafe { synchronize_irq(irq) };
}

#[no_mangle]
unsafe extern "C" fn enable_irq(irq: c_uint) {
    if irq < 256 { DISABLED[irq as usize].store(false, Ordering::Release); }
}

// ---------------- DMA ----------------

/// The DMA view of a C `struct device` with mask `mask`.
unsafe fn dma_dev(d: *const CDevice, mask: u64) -> DmaDevice {
    let pci = unsafe { (*d).rk.as_ref() }.map(|s| s.dev);
    let mut dd = DmaDevice::new("C device", pci);
    dd.dma_mask = mask;
    dd
}

fn direction(dir: c_int) -> Direction {
    match dir { 1 => Direction::ToDevice, 2 => Direction::FromDevice, _ => Direction::Bidirectional }
}

#[no_mangle]
unsafe extern "C" fn dma_alloc_coherent(d: *mut CDevice, size: usize, handle: *mut u64, _gfp: c_uint) -> *mut c_void {
    let mask = unsafe { (*d).coherent_dma_mask };
    let dd = unsafe { dma_dev(d, mask) };
    match dma::dma_alloc_coherent(&dd, size, mask <= u32::MAX as u64) {
        Ok((virt, bus)) => { unsafe { *handle = bus }; virt as *mut c_void }
        Err(e) => {
            crate::serial_println!("[kc] dma_alloc_coherent({}, mask {:#x}): {:?}", size, mask, e);
            unsafe { *handle = u64::MAX };
            core::ptr::null_mut()
        }
    }
}

#[no_mangle]
unsafe extern "C" fn dma_free_coherent(d: *mut CDevice, size: usize, cpu: *mut c_void, handle: u64) {
    if cpu.is_null() { return; }
    let dd = unsafe { dma_dev(d, (*d).coherent_dma_mask) };
    dma::dma_free_coherent(&dd, cpu as u64, handle, size);
}

#[no_mangle]
unsafe extern "C" fn dma_map_single(d: *mut CDevice, ptr: *mut c_void, size: usize, dir: c_int) -> u64 {
    let dd = unsafe { dma_dev(d, (*d).dma_mask) };
    dma::dma_map_single(&dd, ptr as u64, size, direction(dir)).unwrap_or(u64::MAX)
}

#[no_mangle]
unsafe extern "C" fn dma_unmap_single(d: *mut CDevice, addr: u64, size: usize, dir: c_int) {
    let dd = unsafe { dma_dev(d, (*d).dma_mask) };
    dma::dma_unmap_single(&dd, addr, size, direction(dir));
}
