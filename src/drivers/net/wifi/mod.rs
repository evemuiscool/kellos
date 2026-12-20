//! WiFi cards, one driver per chipset family. They only move frames and set registers,
//! as `crate::net::wifi::Radio`s; scanning, joining and encryption are in net/wifi.
//!
//! - intel: 802.11ax PCIe cards (AX200, AX210), with what 802.11n has; never run on one
//! - realtek: 802.11n PCIe cards (RTL8192EE)
use crate::net::wifi::{add_radio, Radio};
use crate::pci::{self, Device};
use crate::time::{monotonic_ns, udelay};
use crate::timer::msleep;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

pub mod intel;
pub mod realtek;

/// The driver for a card, if we have one.
fn driver(dev: Device) -> Option<Box<dyn Radio>> {
    match (dev.vendor, dev.device) {
        (0x10EC, 0x818B) => Some(Box::new(realtek::rtl8192ee::Rtl8192ee::new(dev))),
        (0x8086, 0x2723 | 0x2725) => Some(Box::new(intel::Intel::new(dev))),
        _ => None,
    }
}

/// Hand every WiFi card we can drive to its own thread, which starts it: this doesn't
/// wait for that. Returns how many there are. After the filesystems are mounted (the
/// drivers load firmware).
pub fn init() -> usize {
    let mut n = 0;
    for dev in pci::scan() {
        // Network controllers that aren't Ethernet.
        if dev.class != 0x02 || dev.subclass == 0 { continue; }
        match driver(dev) {
            Some(radio) => { add_radio(radio); n += 1; }
            None => crate::serial_println!("[wifi] {:02x}:{:02x}.{}: no driver for [{:04x}:{:04x}]", dev.bus, dev.dev, dev.func, dev.vendor, dev.device),
        }
    }
    n
}

// ---------------- what the drivers share ----------------

/// Wait for `done`, at most about `us` microseconds. Sleeps when it takes long.
pub fn wait_us(us: u64, mut done: impl FnMut() -> bool) -> bool {
    let start = monotonic_ns();
    loop {
        let waited = (monotonic_ns() - start) / 1000;
        if done() { return true; }
        if waited > us { return false; }
        if waited > 2000 { msleep(1) } else { udelay(5) }
    }
}

/// Turn ASPM off: these cards hang now and then when the link sleeps.
pub fn disable_aspm(dev: &crate::pci::Device) {
    if let Some(cap) = dev.find_capability(0x10) { dev.write16(cap + 0x10, dev.read16(cap + 0x10) & !3); }
}

pub fn load_firmware(name: &str) -> Result<Vec<u8>, String> {
    crate::kc::firmware::request(name).map_err(|_| format!("firmware {name} is missing"))
}
