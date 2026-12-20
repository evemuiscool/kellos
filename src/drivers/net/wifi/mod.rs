//! WiFi cards, one driver per chipset family. They only move frames and set registers,
//! as `crate::net::wifi::Radio`s; scanning, joining and encryption are in net/wifi.
//!
//! - realtek: 802.11n PCIe cards (RTL8192EE)
use crate::net::wifi::{add_radio, Radio};
use crate::pci::{self, Device};
use alloc::boxed::Box;

pub mod realtek;

/// The driver for a card, if we have one.
fn driver(dev: Device) -> Option<Box<dyn Radio>> {
    match (dev.vendor, dev.device) {
        (0x10EC, 0x818B) => Some(Box::new(realtek::rtl8192ee::Rtl8192ee::new(dev))),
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
