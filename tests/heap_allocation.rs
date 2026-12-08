//! Integration tests for the kernel heap.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::{boxed::Box, vec::Vec};
use bootloader::{entry_point, BootInfo};
use core::panic::PanicInfo;
use rust_os::allocator::{self, HEAP_SIZE};
use x86_64::VirtAddr;

entry_point!(main);

fn main(boot_info: &'static BootInfo) -> ! {
    rust_os::init();
    let mut mapper = unsafe { rust_os::memory::init(VirtAddr::new(boot_info.physical_memory_offset)) };
    let mut frames = unsafe { rust_os::memory::BootInfoFrameAllocator::init(&boot_info.memory_map) };
    allocator::init_heap(&mut mapper, &mut frames).expect("heap init failed");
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
