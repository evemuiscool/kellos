#![cfg(test)]
#![allow(dead_code)]
extern crate alloc;
// Siblings, as in src/net/wifi/mod.rs, so that their `use super::` works.
#[path = "../../../src/net/wifi/ap.rs"]
mod ap;
#[path = "../../../src/net/wifi/crypto.rs"]
mod crypto;
#[path = "../../../src/net/wifi/frame.rs"]
mod frame;
#[path = "../../../src/net/wifi/ibss.rs"]
mod ibss;
#[path = "../../../src/net/wifi/station.rs"]
mod station;
#[path = "../../../src/net/wifi/wpa.rs"]
mod wpa;

mod crypto_tests;
mod ibss_tests;
mod station_tests;
mod intel;

// What the drivers use of the kernel.
mod net { pub mod wifi { pub(crate) use crate::{frame, station}; pub fn irq_wake() {} } }
mod time {
    pub fn monotonic_ns() -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64 + 1_000_000_000
    }
    pub fn udelay(us: u64) { std::thread::sleep(std::time::Duration::from_micros(us)) }
}
mod timer { pub fn msleep(ms: u64) { std::thread::sleep(std::time::Duration::from_millis(ms)) } }
mod dma {
    pub struct DmaDevice;
    /// Memory for the simulated card, at the same address for both sides.
    pub fn dma_alloc_coherent(_: &DmaDevice, len: usize, _: bool) -> Result<(u64, u64), ()> {
        let a = unsafe { std::alloc::alloc_zeroed(std::alloc::Layout::from_size_align(len.next_multiple_of(4096), 4096).unwrap()) } as u64;
        Ok((a, a))
    }
}
mod drivers { pub mod net { pub mod wifi {
    pub fn wait_us(us: u64, mut done: impl FnMut() -> bool) -> bool {
        let start = std::time::Instant::now();
        loop {
            let late = start.elapsed().as_micros() as u64 > us;
            if done() { return true; }
            if late { return false; }
            std::thread::sleep(std::time::Duration::from_micros(5));
        }
    }
} } }
#[macro_export]
macro_rules! serial_println { ($($a:tt)*) => { println!($($a)*) } }
