//! Virtio devices, modern ones (virtio 1.x). See tests/virtio/common.rs.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

include!("virtio/common.rs");

#[test_case]
fn all_modern_with_msix() {
    let d = pci::find_all(virtio::BLOCK);
    assert!(d.len() == 3 && d.iter().all(|d| d.device == 0x1042), "{:x?}", d);
}
