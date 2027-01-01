//! Virtio devices whose memory accesses an AMD IOMMU translates (ACCESS_PLATFORM).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

include!("virtio/common.rs");

#[test_case]
fn behind_the_iommu() {
    for d in pci::find_all(virtio::BLOCK) {
        assert!(kellos::iommu::domain_for(&d).is_some(), "no IOMMU in front of {:x?}", d);
    }
}
