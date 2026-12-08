//! Integration tests for the kernel heap.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::{boxed::Box, vec::Vec};
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use rust_os::allocator::{self, HEAP_INITIAL as HEAP_SIZE};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::memory::init(boot_info);
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

#[test_case]
fn simple_allocation() {
    let a = Box::new(41);
    let b = Box::new(13);
    assert_eq!(*a, 41);
    assert_eq!(*b, 13);
}

#[test_case]
fn large_vec() {
    let n = 1000u64;
    let v: Vec<u64> = (0..n).collect();
    assert_eq!(v.iter().sum::<u64>(), (n - 1) * n / 2);
}

#[test_case]
fn freed_memory_is_reused() {
    // Allocating far more than the heap's size in total only works if frees are reused.
    for i in 0..HEAP_SIZE / 4 {
        let x = Box::new(i);
        assert_eq!(*x, i);
    }
}

#[test_case]
fn reuse_with_long_lived_allocation() {
    let long_lived = Box::new(1);
    for i in 0..HEAP_SIZE / 4 {
        let x = Box::new(i);
        assert_eq!(*x, i);
    }
    assert_eq!(*long_lived, 1);
}

#[test_case]
fn big_allocation_uses_fallback_and_is_freed() {
    // 256 KiB is larger than any size class, so it goes to the linked-list fallback.
    for _ in 0..16 {
        let v: Vec<u8> = alloc::vec![0xAB; 256 * 1024];
        assert!(v.iter().all(|&b| b == 0xAB));
    }
}

#[test_case]
fn alignment_is_respected() {
    #[allow(dead_code)]
    #[repr(align(4096))]
    struct Page([u8; 4096]);
    let p = Box::new(Page([0; 4096]));
    assert_eq!(&*p as *const Page as usize % 4096, 0);
}

#[test_case]
fn heap_grows_far_beyond_64_mib_and_memory_is_reused() {
    let size0 = allocator::heap_size();
    let free0 = rust_os::frame::free_frames();
    // 160 x 1 MiB = 160 MiB live at once (the old fixed heap was 64 MiB).
    let mut v: Vec<Vec<u8>> = Vec::new();
    for i in 0..160 {
        let mut b = alloc::vec![0u8; 1 << 20];
        b[0] = i as u8;
        b[(1 << 20) - 1] = i as u8;
        v.push(b);
    }
    assert!(allocator::heap_size() >= size0 + (150 << 20), "heap did not grow: {} MiB", allocator::heap_size() >> 20);
    assert!(allocator::heap_grows() > 0);
    for (i, b) in v.iter().enumerate() { assert_eq!((b[0], b[(1 << 20) - 1]), (i as u8, i as u8)); }
    let grown = allocator::heap_size();
    drop(v);
    // Freed heap memory is reused: doing it again doesn't grow the heap further.
    let v: Vec<Vec<u8>> = (0..160).map(|_| alloc::vec![1u8; 1 << 20]).collect();
    assert_eq!(allocator::heap_size(), grown, "freed heap memory was not reused");
    drop(v);
    // One big allocation (bigger than any single growth step so far).
    let big: Vec<u64> = alloc::vec![7; 48 << 20 >> 3];
    assert_eq!(big[big.len() - 1], 7);
    drop(big);
    // The heap's growth came out of the frame allocator.
    let taken = (free0 - rust_os::frame::free_frames()) as usize * 4096;
    assert!(taken >= allocator::heap_size() - size0, "{} bytes of frames for {} bytes of heap", taken, allocator::heap_size() - size0);
}

#[test_case]
fn heap_growth_from_small_size_classes() {
    // Millions of small blocks: the size-class path must grow the heap too.
    let mut v: Vec<alloc::boxed::Box<[u64; 4]>> = Vec::with_capacity(2_000_000);
    for i in 0..2_000_000u64 { v.push(alloc::boxed::Box::new([i; 4])); }
    assert_eq!(v[1_999_999][3], 1_999_999);
}
