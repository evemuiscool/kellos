//! USB mass storage and the kernel log on the boot stick (src/drivers/usb/xhci/storage.rs,
//! src/logdisk.rs). QEMU's usb-storage on an xHCI controller, backed by
//! target/test-usbstick.img (tools/mktestdisks.sh): partition 1 "OTHER" filled with
//! 0xA5, 2 the log partition, 3 a "RUSTOS-LOG" with the wrong type GUID. After QEMU
//! exits, the runner reads the log back with tools/usblog.py and looks for the marker.
//! Tests run in name order, hence the letters.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use rust_os::block::{self, BlockDevice, BlockDriver, DiskKind, SECTOR};
use rust_os::drivers::usb;
use rust_os::{entry_point, logdisk, serial_println, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    serial_println!("[test] usb: {}", usb::init());
    rust_os::process::init(); // workers: the xHCI events and the log's flush work
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn stick() -> Arc<BlockDevice> { block::find("usb0").expect("no usb0: the USB stick was not found") }
fn part(n: u32) -> Arc<BlockDevice> { block::find(&alloc::format!("usb0-part{}", n)).expect("partition missing") }

#[test_case]
fn a_stick_enumerates_as_a_disk() {
    let d = stick();
    assert_eq!(d.kind(), DiskKind::Usb);
    assert_eq!(d.sectors(), 48 << 11, "48 MiB");
    assert!(d.model().contains("QEMU"), "model {:?}", d.model());
    for n in 1..=5 { part(n); }
    assert!(usb::describe().contains("mass storage"), "{}", usb::describe());
}

#[test_case]
fn b_reads_match_the_image() {
    // 300 sectors: more than one 64 KiB transfer, not a multiple of it.
    let p = part(1);
    let mut buf = vec![0u8; 300 * SECTOR];
    p.read(1000, &mut buf).unwrap();
    assert!(buf.iter().all(|&b| b == 0xA5));
    // The GPT header, through the whole disk.
    let mut s = vec![0u8; SECTOR];
    stick().read(1, &mut s).unwrap();
    assert_eq!(&s[0..8], b"EFI PART");
    // Past the end is refused before reaching the device.
    assert!(p.read(p.sectors() - 1, &mut vec![0u8; 2 * SECTOR]).is_err());
}

#[test_case]
fn c_writes_read_back() {
    // Under QEMU the stick is an image file: the whole disk is writable.
    let p = part(1);
    assert!(!p.read_only());
    let data: alloc::vec::Vec<u8> = (0..200 * SECTOR).map(|i| (i * 7 + i / 512) as u8).collect();
    p.write(4000, &data).unwrap();
    p.sync();
    let mut back = vec![0u8; data.len()];
    p.read(4000, &mut back).unwrap();
    assert!(back == data, "read back differs");
    let mut around = vec![0u8; SECTOR];
    p.read(3999, &mut around).unwrap();
    assert!(around.iter().all(|&b| b == 0xA5), "the sector before was touched");
}

/// The registered usb0, reporting itself as a USB disk again: lets `block::wrap`
/// apply the policy as on bare metal without unplugging anything.
struct Again(Arc<BlockDevice>);
impl BlockDriver for Again {
    fn name(&self) -> String { "usb-again".into() }
    fn sectors(&self) -> u64 { self.0.sectors() }
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str> { self.0.read(lba, buf) }
    fn write_sectors(&self, lba: u64, data: &[u8]) -> Result<(), &'static str> { self.0.write(lba, data) }
    fn kind(&self) -> DiskKind { DiskKind::Usb }
}

#[test_case]
fn d_on_bare_metal_only_the_log_partition_is_writable() {
    block::SIMULATE_BARE_METAL.store(true, Ordering::Relaxed);
    let (disk, parts) = block::wrap(Arc::new(Again(stick())));
    block::SIMULATE_BARE_METAL.store(false, Ordering::Relaxed);
    assert!(disk.read_only());
    assert_eq!(disk.write_windows(), &[(34816, 32768), (69632, 16384)], "log and data partitions");
    let (first, count) = disk.write_windows()[0];
    assert_eq!(parts.len(), 5);
    assert!(!parts[3].read_only(), "the data partition must be writable");
    assert!(parts[4].read_only(), "a RUSTOS-DATA with the wrong type must be read-only");
    assert!(parts[0].read_only(), "OTHER must be read-only");
    assert!(!parts[1].read_only(), "the log partition must be writable");
    assert!(parts[2].read_only(), "a RUSTOS-LOG with the wrong type must be read-only");

    let refused = block::WRITES_REFUSED.load(Ordering::Relaxed);
    let s = vec![0x5Au8; SECTOR];
    assert!(parts[0].write(0, &s).is_err());
    assert!(parts[2].write(0, &s).is_err());
    assert!(disk.write(first - 1, &s).is_err(), "just before the window");
    assert!(disk.write(first + count - 1, &vec![0u8; 2 * SECTOR]).is_err(), "straddling its end");
    assert!(disk.write(0, &s).is_err(), "the partition table");
    assert_eq!(block::WRITES_REFUSED.load(Ordering::Relaxed), refused + 5);
    // Inside: allowed, and it lands where it should.
    parts[1].write(count - 1, &s).unwrap();
    let mut back = vec![0u8; SECTOR];
    part(2).read(count - 1, &mut back).unwrap();
    assert_eq!(back, s);
    // Nothing reached OTHER.
    part(1).read(0, &mut back).unwrap();
    assert!(back.iter().all(|&b| b == 0xA5));
}

fn slot_header() -> (u64, u64, u32, u64) {
    // (boot, bytes, flags, first text sector) of the current slot, read off the device.
    let p = part(2);
    let mut sb = vec![0u8; SECTOR];
    p.read(0, &mut sb).unwrap();
    assert_eq!(&sb[0..8], b"RSLOGSB1");
    let per = u64::from_le_bytes(sb[16..24].try_into().unwrap());
    let boot = u64::from_le_bytes(sb[24..32].try_into().unwrap());
    let slot = 1 + (boot % 8) * per;
    let mut h = vec![0u8; SECTOR];
    p.read(slot, &mut h).unwrap();
    assert_eq!(&h[0..8], b"RSLOGBT1");
    assert_eq!(u64::from_le_bytes(h[8..16].try_into().unwrap()), boot);
    (boot, u64::from_le_bytes(h[16..24].try_into().unwrap()), u32::from_le_bytes(h[32..36].try_into().unwrap()), slot + 1)
}

fn slot_text() -> String {
    let (_, bytes, _, first) = slot_header();
    let mut buf = vec![0u8; (bytes as usize).div_ceil(SECTOR) * SECTOR];
    part(2).read(first, &mut buf).unwrap();
    buf.truncate(bytes as usize);
    String::from_utf8_lossy(&buf).into_owned()
}

#[test_case]
fn e_the_log_goes_to_the_stick() {
    let desc = logdisk::start().expect("log partition not found");
    serial_println!("{}", desc);
    assert!(desc.contains("usb0-part2") && desc.contains("boot #1") && desc.contains("formatted"), "{}", desc);
    serial_println!("usbstick: marker");
    logdisk::flush();
    let text = slot_text();
    // From the very start of the boot, up to the marker.
    assert!(text.contains("[test] usb:"), "boot messages missing");
    assert!(text.contains("usbstick: marker"));
    let (boot, bytes, flags, _) = slot_header();
    assert_eq!((boot, flags), (1, 0));
    assert_eq!(logdisk::status().unwrap().2, bytes);
    // Starting twice is refused, nothing is lost by it.
    assert!(logdisk::start_on(part(2)).is_err());
}

#[test_case]
fn f_the_flush_work_runs_by_itself() {
    let before = slot_header().1;
    serial_println!("usbstick: written by the 1 s flush");
    let t = rust_os::time::monotonic_ns();
    while slot_header().1 == before {
        assert!(rust_os::time::monotonic_ns() - t < 5_000_000_000, "no flush within 5 s");
        rust_os::timer::msleep(200);
    }
    assert!(slot_text().contains("usbstick: written by the 1 s flush"));
}

#[test_case]
fn g_overflow_and_full_slot_are_marked() {
    // More than the 128 KiB log ring between two flushes: the gap is marked. Written
    // straight into the ring (not the serial port) to keep the test output short.
    let line = "x".repeat(1023) + "\n";
    for _ in 0..200 { rust_os::klog::write(&line); }
    logdisk::flush();
    let (_, _, flags, _) = slot_header();
    assert_eq!(flags & logdisk::FLAG_LOST, logdisk::FLAG_LOST);
    assert!(slot_text().contains("bytes of log lost here]"));
    // Fill the slot (~2 MiB): it stops at the end, marked full, without error.
    let mut n = 0;
    while slot_header().2 & logdisk::FLAG_FULL == 0 {
        for _ in 0..100 { rust_os::klog::write(&line); }
        logdisk::flush();
        n += 1;
        assert!(n < 40, "slot never filled");
    }
    let (_, bytes, _, first) = slot_header();
    let (sb_per, _) = { let mut sb = vec![0u8; SECTOR]; part(2).read(0, &mut sb).unwrap(); (u64::from_le_bytes(sb[16..24].try_into().unwrap()), ()) };
    assert_eq!(bytes, (sb_per - 1) * SECTOR as u64, "a full slot holds exactly its capacity");
    let _ = first;
}
