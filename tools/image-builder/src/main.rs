//! image-builder: kernel ELF -> bootable disk images (bootloader 0.11).
//!
//!   image-builder <kernel-elf> [--uefi <out.img>] [--bios <out.img>] [--ramdisk <file>]
//!                 [--quiet] [--fb <W>x<H>]
//!
//! `--quiet` turns the bootloader's own serial log off (test runs), the framebuffer
//! log stays on. `--fb` asks the bootloader for a framebuffer at least W x H (the
//! largest such mode the firmware offers); without it the firmware's mode is kept.
use bootloader::{BiosBoot, BootConfig, UefiBoot};
use std::path::PathBuf;

fn main() {
    let mut args = std::env::args().skip(1);
    let kernel = PathBuf::from(args.next().expect("usage: image-builder <kernel> [--uefi out] [--bios out] [--ramdisk file] [--quiet]"));
    let (mut uefi, mut bios, mut ramdisk, mut quiet, mut fb) = (None, None, None, false, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--uefi" => uefi = Some(PathBuf::from(args.next().expect("--uefi needs a path"))),
            "--bios" => bios = Some(PathBuf::from(args.next().expect("--bios needs a path"))),
            "--ramdisk" => ramdisk = Some(PathBuf::from(args.next().expect("--ramdisk needs a path"))),
            "--quiet" => quiet = true,
            "--fb" => {
                let v = args.next().expect("--fb needs WxH");
                let (w, h) = v.split_once('x').expect("--fb needs WxH");
                fb = Some((w.parse::<u64>().expect("--fb: bad width"), h.parse::<u64>().expect("--fb: bad height")));
            }
            other => panic!("unknown argument {other}"),
        }
    }
    let mut config = BootConfig::default();
    config.serial_logging = !quiet;
    config.log_level = bootloader_boot_config::LevelFilter::Info;
    if let Some((w, h)) = fb {
        config.frame_buffer.minimum_framebuffer_width = Some(w);
        config.frame_buffer.minimum_framebuffer_height = Some(h);
    }
    if let Some(out) = uefi {
        let mut b = UefiBoot::new(&kernel);
        b.set_boot_config(&config);
        if let Some(r) = &ramdisk { b.set_ramdisk(r); }
        b.create_disk_image(&out).expect("creating the UEFI image failed");
    }
    if let Some(out) = bios {
        let mut b = BiosBoot::new(&kernel);
        b.set_boot_config(&config);
        if let Some(r) = &ramdisk { b.set_ramdisk(r); }
        b.create_disk_image(&out).expect("creating the BIOS image failed");
    }
}
