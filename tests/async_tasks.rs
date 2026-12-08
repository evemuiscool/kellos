//! Integration tests for the async executor and timer.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::{rc::Rc, vec::Vec};
use bootloader::{entry_point, BootInfo};
use core::cell::RefCell;
use core::panic::PanicInfo;
use rust_os::task::executor::{spawn, Executor};
use rust_os::task::timer::{sleep_ms, ticks};
use rust_os::task::{yield_now, Task};
use x86_64::VirtAddr;

entry_point!(main);

fn main(boot_info: &'static BootInfo) -> ! {
    rust_os::init();
    let mut mapper = unsafe { rust_os::memory::init(VirtAddr::new(boot_info.physical_memory_offset)) };
    let mut frames = unsafe { rust_os::memory::BootInfoFrameAllocator::init(&boot_info.memory_map) };
    rust_os::allocator::init_heap(&mut mapper, &mut frames).expect("heap init failed");
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

#[test_case]
fn tasks_run_to_completion() {
    let out = Rc::new(RefCell::new(0));
    let mut ex = Executor::new();
    for i in 1..=10 {
        let out = out.clone();
        ex.spawn(Task::new("add", async move { *out.borrow_mut() += i; }));
    }
    ex.run_until_done();
    assert_eq!(*out.borrow(), 55);
    assert_eq!(ex.task_count(), 0);
}

#[test_case]
fn yield_interleaves_tasks() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut ex = Executor::new();
    for name in ['a', 'b'] {
        let log = log.clone();
        ex.spawn(Task::new("yield", async move {
            for _ in 0..3 { log.borrow_mut().push(name); yield_now().await; }
        }));
    }
    ex.run_until_done();
    assert_eq!(*log.borrow(), ['a', 'b', 'a', 'b', 'a', 'b']);
}

#[test_case]
fn sleep_waits_for_timer_and_orders_wakeups() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut ex = Executor::new();
    let start = ticks();
    for (ms, tag) in [(300u64, 3), (100, 1), (200, 2)] {
        let log = log.clone();
        ex.spawn(Task::new("sleeper", async move { sleep_ms(ms).await; log.borrow_mut().push(tag); }));
    }
    ex.run_until_done();
    assert_eq!(*log.borrow(), [1, 2, 3]);
    assert!(ticks() - start >= 5, "300 ms should be >= 5 PIT ticks"); // 300ms * 18.2Hz
}

#[test_case]
fn tasks_can_spawn_tasks() {
    let out = Rc::new(RefCell::new(0));
    let mut ex = Executor::new();
    let o = out.clone();
    ex.spawn(Task::new("parent", async move {
        let o2 = o.clone();
        spawn(Task::new("child", async move { *o2.borrow_mut() += 100; }));
        *o.borrow_mut() += 1;
    }));
    ex.run_until_done();
    assert_eq!(*out.borrow(), 101);
}
