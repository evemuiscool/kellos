//! The same virtio devices in their legacy form (0.9.5, registers in I/O ports).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

include!("virtio/common.rs");

#[test_case]
fn all_legacy() {
    let d = pci::find_all(virtio::BLOCK);
    assert!(d.len() == 3 && d.iter().all(|d| d.device == 0x1001), "{:x?}", d);
}
