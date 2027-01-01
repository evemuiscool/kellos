//! Virtio: the devices hypervisors (QEMU/KVM, cloud hosts, VirtualBox) offer a guest in
//! place of emulated hardware. OASIS Virtual I/O Device (VIRTIO) 1.2.
//!
//! - pci.rs: finding devices and talking to them over PCI: the modern transport
//!   (capabilities pointing at registers in memory BARs) and the legacy one (virtio 0.9.5:
//!   registers in an I/O port BAR), feature negotiation, interrupts.
//! - queue.rs: split virtqueues, the rings all data goes through.
//! - Drivers: blk.rs and scsi.rs (disks, on the common part in disk.rs), net.rs,
//!   rng.rs, console.rs (/dev/hvc0 and named ports), input.rs, balloon.rs, gpu.rs (a 2D
//!   framebuffer).
//!
//! Disks are found by `block::probe`, network cards by `net::init`, both early in boot;
//! the rest by `init_early` (no scheduler needed) and `init` (drivers with threads).
//!
//! The host is trusted with the guest's memory, but not to be free of bugs: indexes and
//! lengths it writes are checked before use (queue.rs), so a confused device stops
//! working instead of corrupting the kernel.
pub mod balloon;
pub mod blk;
pub mod console;
pub mod disk;
pub mod gpu;
pub mod input;
pub mod net;
pub mod p9;
pub mod pci;
pub mod queue;
pub mod rng;
pub mod scsi;
pub mod sound;
pub mod vsock;

/// Device types (virtio 1.2 section 5).
pub const NET: u16 = 1;
pub const BLOCK: u16 = 2;
pub const CONSOLE: u16 = 3;
pub const ENTROPY: u16 = 4;
pub const BALLOON: u16 = 5;
pub const SCSI: u16 = 8;
pub const P9: u16 = 9;
pub const GPU: u16 = 16;
pub const INPUT: u16 = 18;
pub const VSOCK: u16 = 19;
pub const SOUND: u16 = 25;

/// Devices that need no scheduler: the entropy source, as early as possible.
pub fn init_early() {
    static DONE: spin::Once<()> = spin::Once::new();
    DONE.call_once(rng::init);
}

/// The drivers with threads and device nodes. After `process::init`. Idempotent.
pub fn init() {
    static DONE: spin::Once<()> = spin::Once::new();
    init_early();
    DONE.call_once(|| {
        gpu::init();
        input::init();
        console::init();
        balloon::init();
        p9::init();
        vsock::init();
        crate::p9fs::register();
        rng::start_background();
    });
}
