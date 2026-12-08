//! Block devices: the `BlockDevice` trait every disk driver implements (ATA PIO/DMA,
//! AHCI, ...), and the list of disks found at boot. Filesystems only see the trait.
//!
//! Safety policy for real hardware: the machine's own disks may hold another OS, so
//! drivers for real disks (AHCI, NVMe) register them read-only unless
//! `real_disk_writes_allowed()`: under a hypervisor (QEMU images are scratch copies)
//! or when the kernel was built with the `real-disk-writes` feature (off by default).
//! The check is in this layer: `write` on a read-only device fails before any driver
//! code runs.
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

pub const SECTOR: usize = 512;

pub trait BlockDevice: Send + Sync {
    /// Short name for logs and /proc ("ata0s", "ahci0p1", ...).
    fn name(&self) -> String;
    /// Size in 512-byte sectors.
    fn sectors(&self) -> u64;
    /// Read `buf.len() / 512` sectors starting at `lba`.
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str>;
    /// The driver's write path. Callers use `write` (which checks `read_only`).
    fn write_sectors(&self, lba: u64, data: &[u8]) -> Result<(), &'static str>;
    /// Writes refused (see the module docs).
    fn read_only(&self) -> bool { false }
    /// Model string from IDENTIFY, if the device has one.
    fn model(&self) -> String { String::new() }
}

impl dyn BlockDevice {
    /// Write `data.len() / 512` sectors at `lba`, unless the device is read-only.
    pub fn write(&self, lba: u64, data: &[u8]) -> Result<(), &'static str> {
        if self.read_only() { return Err("device is read-only"); }
        check(self, lba, data.len())?;
        self.write_sectors(lba, data)
    }

    /// Read with bounds/size checks.
    pub fn read_checked(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        check(self, lba, buf.len())?;
        self.read(lba, buf)
    }
}

fn check(d: &dyn BlockDevice, lba: u64, len: usize) -> Result<(), &'static str> {
    if len % SECTOR != 0 { return Err("length is not a multiple of 512"); }
    let end = lba.checked_add((len / SECTOR) as u64).ok_or("LBA overflow")?;
    if end > d.sectors() { return Err("access past the end of the device"); }
    Ok(())
}

/// CPUID.1:ECX bit 31: we run under a hypervisor.
pub fn under_hypervisor() -> bool { core::arch::x86_64::__cpuid(1).ecx >> 31 & 1 == 1 }

/// May drivers of real disks (AHCI, NVMe) write? See the module docs.
pub fn real_disk_writes_allowed() -> bool { cfg!(feature = "real-disk-writes") || under_hypervisor() }

static DEVICES: Mutex<Vec<Arc<dyn BlockDevice>>> = Mutex::new(Vec::new());

pub fn register(d: Arc<dyn BlockDevice>) {
    crate::serial_println!("[block] {}: {} MiB{}{}", d.name(), d.sectors() * SECTOR as u64 >> 20,
        if d.model().is_empty() { String::new() } else { alloc::format!(" \"{}\"", d.model()) },
        if d.read_only() { " (read-only)" } else { "" });
    x86_64::instructions::interrupts::without_interrupts(|| DEVICES.lock().push(d));
}

pub fn devices() -> Vec<Arc<dyn BlockDevice>> {
    x86_64::instructions::interrupts::without_interrupts(|| DEVICES.lock().clone())
}

/// Find every disk: AHCI controllers, then the legacy IDE primary slave (the ATA
/// driver's only position, where QEMU's i440fx puts `-drive if=ide,index=1`).
/// Idempotent.
pub fn probe() {
    static DONE: spin::Once<()> = spin::Once::new();
    DONE.call_once(|| {
        crate::ahci::probe();
        match crate::ata::Ata::primary_slave() {
            Some(d) => register(Arc::new(d)),
            None => crate::serial_println!("[block] no legacy IDE disk (primary slave)"),
        }
    });
}
