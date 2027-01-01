//! Virtio devices without MSI-X, on shared interrupt lines.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

include!("virtio/common.rs");

#[test_case]
fn no_msix() {
    let d = pci::find_all(virtio::BLOCK);
    assert!(d.len() == 3 && d.iter().all(|d| d.find_capability(kellos::pci::CAP_MSIX).is_none()), "{:x?}", d);
}
