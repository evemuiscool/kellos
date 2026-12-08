//! PCIe ECAM on QEMU's q35 machine (tools/runner.sh adds `-machine q35` and a PCIe root
//! port for this test only). No disk or network checks here: on q35 the IDE drives
//! hang off AHCI, which the ATA PIO driver doesn't support.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use rust_os::pci::{self, Bar};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

#[test_case]
fn running_on_q35_with_mcfg() {
    let a = rust_os::acpi::get().expect("ACPI");
    let m = a.mcfg.first().expect("q35 has an MCFG table");
    // SeaBIOS puts q35's ECAM at 0xB000_0000, OVMF at 0xE000_0000.
    assert!(m.base == 0xB000_0000 || m.base == 0xE000_0000, "MCFG base {:#x}", m.base);
    let e = pci::ecam().expect("ECAM not in use");
    assert_eq!(e.phys, m.base);
    assert_eq!(pci::config_space_size(), 4096);
    assert!(rust_os::interrupts::apic_mode());
    // q35 host bridge
    assert!(pci::find(0x8086, 0x29C0).is_some());
}

/// ECAM and the legacy port mechanism agree on the first 256 bytes of every function.
#[test_case]
fn ecam_matches_port_io() {
    let e = pci::ecam().unwrap();
    let devs = pci::scan();
    assert!(devs.len() >= 5, "only {} functions", devs.len());
    for d in &devs {
        for off in (0..256u16).step_by(4) {
            let (a, b) = (e.read32(d.bus, d.dev, d.func, off), pci::port_read32(d.bus, d.dev, d.func, off));
            // Status (0x06) can gain RW1C bits between the two reads; compare the command half.
            let mask = if off == 4 { 0xFFFF } else { 0xFFFF_FFFF };
            assert_eq!(a & mask, b & mask, "{:02x}:{:02x}.{} off {:#x}", d.bus, d.dev, d.func, off);
        }
    }
}

/// Extended config space (0x100..0x1000) is reachable through ECAM only, and the
/// extended-capability list of the PCIe root port can be walked.
#[test_case]
fn extended_config_space_reachable() {
    let rp = pci::find(0x1B36, 0x000C).expect("no pcie-root-port (added by tools/runner.sh)");
    assert!(rp.find_capability(pci::CAP_PCIE).is_some());
    assert_eq!(pci::port_read32(rp.bus, rp.dev, rp.func, 0x100), 0xFFFF_FFFF, "port I/O stops at 256");
    assert_ne!(rp.read(0x100), 0xFFFF_FFFF);
    let ext = rp.extended_capabilities();
    // QEMU's root port has an Advanced Error Reporting capability (ID 1) at 0x100.
    assert!(ext.iter().any(|&(id, _, off)| id == 0x0001 && off >= 0x100), "{:?}", ext);
    for &(_, _, off) in &ext { assert!((0x100..0x1000).contains(&off)); }
    // A write through ECAM to extended space lands: the AER uncorrectable error mask
    // register (+0x08) is RW; set and restore it.
    let aer = ext.iter().find(|c| c.0 == 1).unwrap().2;
    let old = rp.read(aer + 8);
    rp.write(aer + 8, old ^ (1 << 4)); // Data Link Protocol Error mask bit
    assert_eq!(rp.read(aer + 8), old ^ (1 << 4));
    rp.write(aer + 8, old);
    assert_eq!(rp.read(aer + 8), old);
}

/// 64-bit BAR handling and sizing also work through ECAM.
#[test_case]
fn bar_sizing_through_ecam() {
    let nvme = pci::find(0x1B36, 0x0010).expect("nvme");
    let before = (nvme.bar(0), nvme.bar(1), nvme.command());
    let b = nvme.bar_info(0).unwrap();
    assert!(matches!(b, Bar::Memory { is64: true, size, .. } if size >= 0x2000 && size.is_power_of_two()), "{:?}", b);
    assert_eq!((nvme.bar(0), nvme.bar(1), nvme.command()), before, "sizing must restore BAR and command");
    assert_eq!(nvme.bar_info(1), None);
}
