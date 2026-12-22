//! The random number generator (src/random.rs): its cipher against the published
//! vectors, that it is seeded by the end of boot, that output doesn't repeat, and what
//! programs see (user/c/randtest.c).
//! KELLOS_KVM=1 runs it with the host's CPU, which has RDRAND; QEMU's own has not.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::net::wifi::crypto::sha256;
use kellos::process::{self, exited};
use kellos::{entry_point, programs, random, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    // Before anything else has run: seeded already.
    assert!(random::ready());
    kellos::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn hex(b: &[u8]) -> String { b.iter().map(|b| alloc::format!("{:02x}", b)).collect() }

/// RFC 8439, 2.3.2.
#[test_case]
fn chacha20_vector() {
    let key = core::array::from_fn(|i| i as u8);
    let b = random::chacha20_block(&key, 1, [0x0900_0000, 0x4a00_0000, 0]);
    assert_eq!(hex(&b), "10f1e7e4d13b5915500fdd1fa32071c4c7d1f4c733c068030422aa9ac3d46c4e\
                         d2826446079faa0914c2d705d98b02a2b5129cd1de164eb9cbd083e8a2503c4e");
}

/// FIPS 180-2's one and two block messages.
#[test_case]
fn sha256_vectors() {
    assert_eq!(hex(&sha256(&[b"abc"])), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!(hex(&sha256(&[b"abcdbcdecdefdefgefghfghighij", b"hijkijkljklmklmnlmnomnopnopq"])),
               "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
}

#[test_case]
fn values_do_not_repeat() {
    let mut seen = BTreeSet::new();
    for _ in 0..20_000 { assert!(seen.insert(random::u64())); }
    // Blocks of one long request, and of the next.
    let mut b = vec![0u8; 1 << 16];
    for _ in 0..2 {
        random::fill(&mut b);
        for c in b.chunks_exact(8) { assert!(seen.insert(u64::from_le_bytes(c.try_into().unwrap()))); }
    }
}

/// Every length is filled to its end, and each byte value turns up about as often as
/// the others (chi-squared, 255 degrees of freedom: outside 150..400 is one in millions).
#[test_case]
fn lengths_and_distribution() {
    for n in 0..200 {
        let (mut a, mut any) = (vec![0u8; n], vec![0u8; n]);
        for _ in 0..12 { random::fill(&mut a); for (x, y) in any.iter_mut().zip(&a) { *x |= y; } }
        assert!(any.iter().all(|&x| x != 0), "length {}", n);
    }
    let mut b = vec![0u8; 1 << 18];
    random::fill(&mut b);
    let mut count = [0i64; 256];
    for x in b { count[x as usize] += 1; }
    let chi = count.iter().map(|c| (c - 1024) * (c - 1024)).sum::<i64>() / 1024;
    assert!((150..400).contains(&chi), "chi-squared {}", chi);
}

/// Mixing the same thing in twice doesn't bring the same output back.
#[test_case]
fn mixing_in_known_data() {
    random::mix(&[0; 64]);
    let a = random::u64();
    random::mix(&[0; 64]);
    assert_ne!(a, random::u64());
}

fn run() -> String {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn_foreground("/usr/bin/randtest", &["randtest"]).expect("spawn randtest");
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    let out = String::from_utf8_lossy(&out).into_owned();
    assert_eq!(st, exited(0), "randtest: {}", out);
    assert!(out.contains("randtest: ok"), "{}", out);
    out
}

/// Also that two runs of a program get different AT_RANDOM bytes (stack canaries).
#[test_case]
fn programs() { assert_ne!(run(), run()); }
