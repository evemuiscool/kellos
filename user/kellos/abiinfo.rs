//! kellos_abi_info, the first Kellos-only system call (docs/abi.md), from Rust: through
//! std (std::os::kellos::abi::abi_info) and through the libc crate's Kellos port
//! (libc::kellos_abi_info, libc::SYS_kellos_abi_info). Built for x86_64-unknown-kellos
//! on the host by tools/build-dynamic.sh (as /usr/bin/rabiinfo, with KELLOS_RUSTC) and
//! natively on Kellos by tests/rustc.rs. Unstable APIs: RUSTC_BOOTSTRAP=1.
#![feature(kellos_abi, rustc_private)]
extern crate libc;

use std::os::kellos::abi::{abi_info, Features, Personality};
use std::os::kellos::fs::MetadataExt;

fn main() {
    let name = std::env::args().next().unwrap_or_default();
    let name = name.rsplit('/').next().unwrap_or("abiinfo").to_string();
    let i = abi_info().expect("kellos_abi_info");
    println!("{name} std abi_info: abi_version={} versions={:?} personality={:?} cpus={}",
             i.abi_version(), i.supported_versions(), i.personality(), i.cpus());
    println!("{name} std features={:?} linux_abi={}", i.features(), i.features().contains(Features::LINUX_ABI));
    println!("{name} std release={} build={}", i.release(), i.build_id());
    assert_eq!(i.personality(), Personality::Kellos);

    // The libc crate: the wrapper and the raw call by number.
    let mut raw: libc::kellos_abi_info = unsafe { std::mem::zeroed() };
    let n = unsafe { libc::kellos_abi_info(&mut raw, std::mem::size_of_val(&raw)) };
    let m = unsafe { libc::syscall(libc::SYS_kellos_abi_info, &mut raw as *mut _, 8usize) };
    println!("{name} libc kellos_abi_info={n} size={} syscall({})={m} same_features={}",
             raw.size, libc::SYS_kellos_abi_info, raw.features == i.features().bits());

    // Extension traits Kellos shares with Linux, through std::os::kellos.
    let md = std::fs::metadata("/").unwrap();
    println!("{name} std::os::kellos::fs st_ino(/)={} os={}", md.st_ino(), std::env::consts::OS);
}
