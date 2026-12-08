//! PCI configuration space access (legacy I/O ports 0xCF8/0xCFC) and bus scan.
use alloc::vec::Vec;
use x86_64::instructions::port::Port;

#[derive(Debug, Clone, Copy)]
pub struct Device {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
}

fn addr(bus: u8, dev: u8, func: u8, off: u8) -> u32 {
    0x8000_0000 | (bus as u32) << 16 | (dev as u32) << 11 | (func as u32) << 8 | (off as u32 & 0xFC)
}

pub fn read32(bus: u8, dev: u8, func: u8, off: u8) -> u32 {
    unsafe {
        Port::<u32>::new(0xCF8).write(addr(bus, dev, func, off));
        Port::<u32>::new(0xCFC).read()
    }
}

pub fn write32(bus: u8, dev: u8, func: u8, off: u8, val: u32) {
    unsafe {
        Port::<u32>::new(0xCF8).write(addr(bus, dev, func, off));
        Port::<u32>::new(0xCFC).write(val);
    }
}

impl Device {
    pub fn read(&self, off: u8) -> u32 { read32(self.bus, self.dev, self.func, off) }
    pub fn write(&self, off: u8, v: u32) { write32(self.bus, self.dev, self.func, off, v) }
    pub fn bar(&self, n: u8) -> u32 { self.read(0x10 + 4 * n) }
    pub fn irq_line(&self) -> u8 { (self.read(0x3C) & 0xFF) as u8 }
    /// Enable memory-space decoding and bus mastering (DMA).
    pub fn enable_bus_master(&self) {
        let cmd = self.read(0x04);
        self.write(0x04, cmd | 0x2 | 0x4);
    }
}

pub fn scan() -> Vec<Device> {
    let mut out = Vec::new();
    for bus in 0..=255u8 {
        for dev in 0..32u8 {
            for func in 0..8u8 {
                let id = read32(bus, dev, func, 0);
                if id & 0xFFFF == 0xFFFF {
                    if func == 0 { break; }
                    continue;
                }
                let class = read32(bus, dev, func, 8);
                out.push(Device {
                    bus, dev, func, vendor: id as u16, device: (id >> 16) as u16,
                    class: (class >> 24) as u8, subclass: (class >> 16) as u8,
                });
                let header = (read32(bus, dev, func, 0x0C) >> 16) & 0xFF;
                if func == 0 && header & 0x80 == 0 { break; } // single-function device
            }
        }
    }
    out
}

pub fn find(vendor: u16, device: u16) -> Option<Device> {
    scan().into_iter().find(|d| d.vendor == vendor && d.device == device)
}
