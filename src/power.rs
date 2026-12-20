//! Power off, restart and halt, on real hardware as well as under QEMU.
//!
//! Orderly shutdown (`request`), run by a kernel thread so the process that asked can
//! be killed along with the rest:
//! 1. stop restarting the login shell (`shutting_down`);
//! 2. SIGTERM to every user process; after 1 s SIGHUP to session leaders (shells, which
//!    ignore SIGTERM); up to 5 s in all for them to exit (Firefox writes its session
//!    out), then SIGKILL to what's left;
//! 3. write everything back and unmount (`vfs::mount::shutdown`), flush the USB log and
//!    the serial port;
//! 4. power off / restart / halt (`act`).
//!
//! Who asks: BusyBox `poweroff`, `reboot` and `halt` without `-f` signal init (pid 1:
//! SIGUSR2, SIGTERM, SIGUSR1). Init here is the kernel, so `kill(1, ...)` with one of
//! those comes to `request` (syscall.rs). The GUI's Shut down / Restart run them.
//! reboot(2) itself (`-f`, or any program calling it) stays immediate, like Linux:
//! sync, unmount, act.
//!
//! Power off is ACPI S5: SLP_TYPa/b from the `\_S5_` package (found by scanning the
//! DSDT and SSDTs' AML: it's a plain Name with a constant Package on nearly every
//! machine), written with SLP_EN to PM1a/PM1b_CNT; on hardware-reduced ACPI to the
//! sleep control register. ACPI mode is enabled first (SMI_CMD <- ACPI_ENABLE) if the
//! firmware left SCI_EN off. Restart tries the FADT reset register, then port 0xCF9
//! (full reset), the 8042's reset line, and finally a triple fault.
use crate::serial_println;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use x86_64::instructions::port::Port;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action { PowerOff, Restart, Halt }

const SIGHUP: u8 = 1;

static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static REQUESTED: AtomicU8 = AtomicU8::new(0);

/// An orderly shutdown has started: init stops restarting the login shell.
pub fn shutting_down() -> bool { SHUTTING_DOWN.load(Ordering::Relaxed) }

/// Start an orderly shutdown (once; later requests are ignored).
pub fn request(action: Action) {
    if SHUTTING_DOWN.swap(true, Ordering::SeqCst) { return; }
    REQUESTED.store(action as u8, Ordering::Relaxed);
    crate::kthread::spawn("shutdown", move || { orderly(action); 0 });
}

fn orderly(action: Action) {
    let what = match action { Action::PowerOff => "power off", Action::Restart => "restart", Action::Halt => "halt" };
    serial_println!("[shutdown] {}: asking every process to exit (SIGTERM)", what);
    crate::process::signal_where(crate::process::SIGTERM, |p| p.is_user());
    // Interactive shells ignore SIGTERM. Hang their terminals up instead, as Linux does
    // when a terminal goes away: SIGHUP to session leaders (they pass it on to their
    // jobs). A second after SIGTERM, so programs that handle SIGTERM (Firefox saving
    // its session) get it first.
    if !wait_for_exit(1000) {
        let init = crate::process::INIT_PID.load(Ordering::Relaxed);
        crate::process::signal_where(SIGHUP, |p| p.is_user() && (p.sid == p.tgid || (p.sid == 0 && p.tgid == init)));
    }
    if !wait_for_exit(4000) {
        serial_println!("[shutdown] {} process(es) still running: SIGKILL", crate::process::user_process_count());
        crate::process::signal_where(crate::process::SIGKILL, |p| p.is_user());
        if !wait_for_exit(2000) {
            serial_println!("[shutdown] {} process(es) didn't exit; going on", crate::process::user_process_count());
        }
    }
    finish(action);
}

/// Wait up to `ms` for every user process to be gone. True if they are.
fn wait_for_exit(ms: u64) -> bool {
    let mut waited = 0;
    while crate::process::user_process_count() > 0 {
        if waited >= ms { return false; }
        crate::timer::msleep(50);
        waited += 50;
    }
    true
}

/// Sync, unmount, flush the logs, then `act`. Also reboot(2)'s path.
pub fn finish(action: Action) -> ! {
    serial_println!("[shutdown] syncing and unmounting filesystems");
    crate::vfs::mount::shutdown();
    crate::net::wifi::stop();
    serial_println!("[shutdown] {}", match action {
        Action::PowerOff => "powering off",
        Action::Restart => "restarting",
        Action::Halt => "system halted",
    });
    crate::logdisk::flush();
    crate::serial::flush();
    act(action)
}

/// The hardware part: never returns.
pub fn act(action: Action) -> ! {
    x86_64::instructions::interrupts::disable();
    crate::smp::stop_others();
    match action {
        Action::PowerOff => {
            let r = acpi_poweroff();
            serial_println!("[shutdown] ACPI power off failed: {}", r.err().unwrap_or("?"));
            if crate::block::under_hypervisor() { crate::exit_qemu(crate::QemuExitCode::Success); }
            serial_println!("[shutdown] system halted: it is safe to turn the machine off");
        }
        Action::Restart => restart(),
        Action::Halt => {}
    }
    crate::serial::flush();
    loop { x86_64::instructions::interrupts::disable(); x86_64::instructions::hlt(); }
}

// ---------------- the FADT's power registers ----------------

/// An ACPI Generic Address Structure: system memory (0), I/O (1) or PCI config (2).
#[derive(Debug, Clone, Copy, Default)]
struct Gas { space: u8, width: u8, addr: u64 }

impl Gas {
    fn at(t: &[u8], o: usize) -> Option<Gas> {
        if t.len() < o + 12 { return None; }
        let addr = u64::from_le_bytes(t[o + 4..o + 12].try_into().unwrap());
        if addr == 0 { return None; }
        Some(Gas { space: t[o], width: t[o + 1], addr })
    }
    fn io(port: u32) -> Option<Gas> { if port == 0 { None } else { Some(Gas { space: 1, width: 16, addr: port as u64 }) } }

    fn read16(&self) -> u16 {
        match self.space {
            1 => unsafe { Port::<u16>::new(self.addr as u16).read() },
            0 => unsafe { core::ptr::read_volatile((crate::memory::phys_offset() + self.addr) as *const u16) },
            _ => 0,
        }
    }
    fn write(&self, v: u64, bytes: u8) {
        match (self.space, bytes) {
            (1, 1) => unsafe { Port::<u8>::new(self.addr as u16).write(v as u8) },
            (1, 2) => unsafe { Port::<u16>::new(self.addr as u16).write(v as u16) },
            (1, _) => unsafe { Port::<u32>::new(self.addr as u16).write(v as u32) },
            (0, 1) => unsafe { core::ptr::write_volatile((crate::memory::phys_offset() + self.addr) as *mut u8, v as u8) },
            (0, 2) => unsafe { core::ptr::write_volatile((crate::memory::phys_offset() + self.addr) as *mut u16, v as u16) },
            (0, _) => unsafe { core::ptr::write_volatile((crate::memory::phys_offset() + self.addr) as *mut u32, v as u32) },
            (2, _) => {
                // PCI config space of bus 0: device in bits 32..47, function 16..31,
                // register 0..15 (ACPI 6.5 table 5.1). Legacy mechanism #1.
                let (dev, func, reg) = ((self.addr >> 32) & 0x1F, (self.addr >> 16) & 7, self.addr & 0xFF);
                let a = 0x8000_0000u32 | (dev as u32) << 11 | (func as u32) << 8 | (reg as u32 & 0xFC);
                unsafe {
                    Port::<u32>::new(0xCF8).write(a);
                    Port::<u8>::new(0xCFC + (reg as u16 & 3)).write(v as u8);
                }
            }
            _ => {}
        }
    }
}

struct PowerRegs {
    flags: u32,
    smi_cmd: u32,
    acpi_enable: u8,
    pm1a_evt: Option<Gas>,
    pm1b_evt: Option<Gas>,
    pm1a_cnt: Option<Gas>,
    pm1b_cnt: Option<Gas>,
    reset: Option<(Gas, u8)>,
    sleep_control: Option<Gas>,
    dsdt: u64,
}

const FLAG_RESET_REG_SUP: u32 = 1 << 10;
const FLAG_HW_REDUCED: u32 = 1 << 20;

fn regs() -> Option<PowerRegs> {
    let t = crate::acpi::table(b"FACP")?;
    let u32_at = |o: usize| if t.len() >= o + 4 { u32::from_le_bytes(t[o..o + 4].try_into().unwrap()) } else { 0 };
    let u64_at = |o: usize| if t.len() >= o + 8 { u64::from_le_bytes(t[o..o + 8].try_into().unwrap()) } else { 0 };
    let flags = u32_at(112);
    // The 64-bit X_ fields (ACPI 2.0+) win when present, like Linux.
    let pick = |x: usize, legacy: usize| Gas::at(t, x).or_else(|| Gas::io(u32_at(legacy)));
    let pm1b_evt_legacy = u32_at(60);
    let dsdt = match u64_at(140) { 0 => u32_at(40) as u64, x => x };
    Some(PowerRegs {
        flags,
        smi_cmd: u32_at(48),
        acpi_enable: t.get(52).copied().unwrap_or(0),
        pm1a_evt: pick(148, 56),
        pm1b_evt: Gas::at(t, 160).or_else(|| Gas::io(pm1b_evt_legacy)),
        pm1a_cnt: pick(172, 64),
        pm1b_cnt: pick(184, 68),
        reset: if flags & FLAG_RESET_REG_SUP != 0 { Gas::at(t, 116).map(|g| (g, t.get(128).copied().unwrap_or(0))) } else { None },
        sleep_control: if t.len() >= 256 { Gas::at(t, 244) } else { None },
        dsdt,
    })
}

// ---------------- \_S5_ ----------------

/// SLP_TYPa and SLP_TYPb for S5, from the DSDT or an SSDT.
pub fn s5() -> Option<(u8, u8)> {
    let r = regs()?;
    let mut tables: Vec<&'static [u8]> = Vec::new();
    if r.dsdt != 0 {
        if let Some(t) = crate::acpi::table_at(r.dsdt) { tables.push(t); }
    }
    if let Some(a) = crate::acpi::get() {
        for &(sig, addr) in &a.tables {
            if &sig == b"SSDT" { if let Some(t) = crate::acpi::table_at(addr) { tables.push(t); } }
        }
    }
    tables.iter().find_map(|t| find_s5(&t[36.min(t.len())..]))
}

/// Find `Name(_S5_, Package() { a, b, ... })` in AML and return (a, b).
pub fn find_s5(aml: &[u8]) -> Option<(u8, u8)> {
    let mut i = 0;
    while i + 4 <= aml.len() {
        if &aml[i..i + 4] != b"_S5_" { i += 1; continue; }
        // NameOp, optionally with a root prefix: 08 _S5_ or 08 5C _S5_.
        let named = (i >= 1 && aml[i - 1] == 0x08) || (i >= 2 && aml[i - 1] == 0x5C && aml[i - 2] == 0x08);
        if named {
            if let Some(v) = parse_s5_package(&aml[i + 4..]) { return Some(v); }
        }
        i += 4;
    }
    None
}

fn parse_s5_package(b: &[u8]) -> Option<(u8, u8)> {
    if *b.first()? != 0x12 { return None; } // PackageOp
    let lead = *b.get(1)?;
    let mut p = 2 + (lead >> 6) as usize; // PkgLength: bits 7..6 count the extra bytes
    let _count = *b.get(p)?;
    p += 1;
    let mut int = || -> Option<u8> {
        let op = *b.get(p)?;
        p += 1;
        Some(match op {
            0x00 => 0,                                    // ZeroOp
            0x01 => 1,                                    // OneOp
            0x0A => { p += 1; *b.get(p - 1)? }            // BytePrefix
            0x0B => { p += 2; *b.get(p - 2)? }            // WordPrefix (low byte)
            0x0C => { p += 4; *b.get(p - 4)? }            // DWordPrefix (low byte)
            _ => return None,
        })
    };
    let a = int()?;
    let bb = int().unwrap_or(a);
    Some((a & 7, bb & 7))
}

// ---------------- doing it ----------------

const SCI_EN: u16 = 1;
const SLP_EN: u16 = 1 << 13;
const WAK_STS: u16 = 1 << 15;

fn acpi_poweroff() -> Result<(), &'static str> {
    let r = regs().ok_or("no FADT")?;
    let (a, b) = s5().ok_or("no \\_S5_ package in the DSDT/SSDTs")?;
    serial_println!("[shutdown] ACPI S5: SLP_TYPa {} SLP_TYPb {}", a, b);
    crate::serial::flush();
    if r.flags & FLAG_HW_REDUCED != 0 {
        let sc = r.sleep_control.ok_or("hardware-reduced ACPI without a sleep control register")?;
        sc.write(((a as u64 & 7) << 2) | 1 << 5, 1);
    } else {
        let cnt_a = r.pm1a_cnt.ok_or("no PM1a control register")?;
        if cnt_a.read16() & SCI_EN == 0 && r.smi_cmd != 0 && r.acpi_enable != 0 {
            // The firmware is still in legacy (SMM) mode: hand ACPI to the OS.
            unsafe { Port::<u8>::new(r.smi_cmd as u16).write(r.acpi_enable) };
            let end = crate::time::tsc_deadline_ms(3000);
            while cnt_a.read16() & SCI_EN == 0 && !crate::time::tsc_passed(end) { core::hint::spin_loop(); }
        }
        // Clear a stale wake status, as Linux does before sleeping.
        if let Some(e) = r.pm1a_evt { e.write(WAK_STS as u64, 2); }
        if let Some(e) = r.pm1b_evt { e.write(WAK_STS as u64, 2); }
        let val = |g: &Gas, typ: u8| (g.read16() & !(7 << 10) & !SLP_EN) | (typ as u16 & 7) << 10;
        let va = val(&cnt_a, a);
        let vb = r.pm1b_cnt.as_ref().map(|g| val(g, b));
        // Type first, then type + enable (some chipsets want two writes).
        cnt_a.write(va as u64, 2);
        if let (Some(g), Some(v)) = (r.pm1b_cnt.as_ref(), vb) { g.write(v as u64, 2); }
        cnt_a.write((va | SLP_EN) as u64, 2);
        if let (Some(g), Some(v)) = (r.pm1b_cnt.as_ref(), vb) { g.write((v | SLP_EN) as u64, 2); }
    }
    // The machine should be off within a moment.
    let end = crate::time::tsc_deadline_ms(3000);
    while !crate::time::tsc_passed(end) { core::hint::spin_loop(); }
    Err("still running 3 s after writing SLP_EN")
}

fn restart() {
    let wait = |ms| { let end = crate::time::tsc_deadline_ms(ms); while !crate::time::tsc_passed(end) { core::hint::spin_loop(); } };
    if let Some((g, v)) = regs().and_then(|r| r.reset) {
        serial_println!("[shutdown] ACPI reset register ({:?} space {}), value {:#x}", g.addr as *const u8, g.space, v);
        crate::serial::flush();
        g.write(v as u64, 1);
        wait(500);
    }
    // PCI reset control (Intel and AMD chipsets): system reset, then full reset (power cycle).
    unsafe {
        Port::<u8>::new(0xCF9).write(0x02);
        wait(1);
        Port::<u8>::new(0xCF9).write(0x0E);
    }
    wait(500);
    // The keyboard controller's reset line (once its input buffer is empty).
    unsafe {
        let mut status = Port::<u8>::new(0x64);
        for _ in 0..100_000 { if status.read() & 2 == 0 { break; } }
        status.write(0xFE);
    }
    wait(500);
    // Triple fault: no IDT, then an exception.
    serial_println!("[shutdown] reset by triple fault");
    crate::serial::flush();
    unsafe {
        let idt = x86_64::structures::DescriptorTablePointer { limit: 0, base: x86_64::VirtAddr::new(0) };
        x86_64::instructions::tables::lidt(&idt);
        core::arch::asm!("int3", options(noreturn));
    }
}

#[test_case]
fn s5_package_forms() {
    // Name(\_S5_, Package(0x04) { 0x05, 0x05, Zero, Zero })
    assert_eq!(find_s5(&[0x08, 0x5C, b'_', b'S', b'5', b'_', 0x12, 0x0A, 0x04, 0x0A, 0x05, 0x0A, 0x05, 0x00, 0x00]), Some((5, 5)));
    // Name(_S5_, Package(0x02) { Zero, Zero }) (QEMU)
    assert_eq!(find_s5(&[0x08, b'_', b'S', b'5', b'_', 0x12, 0x04, 0x02, 0x00, 0x00]), Some((0, 0)));
    // Two-byte PkgLength, One and a byte
    assert_eq!(find_s5(&[0x08, b'_', b'S', b'5', b'_', 0x12, 0x40, 0x00, 0x04, 0x01, 0x0A, 0x07]), Some((1, 7)));
    // A method's use of the name (no NameOp) is skipped.
    assert_eq!(find_s5(&[0x70, b'_', b'S', b'5', b'_', 0x60]), None);
}
