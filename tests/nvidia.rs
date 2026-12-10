//! NVIDIA's resource manager (nv-kernel.o from tools/build-nvidia.sh) running on our
//! glue (csrc/nvidia/). Only meaningful in a kernel built with
//! RUSTOS_NVIDIA=target/nvidia/nv-kernel.o; otherwise every test passes as skipped.
//! QEMU has no NVIDIA GPU: this covers what RM does without one: its core init, and
//! the control device /dev/nvidiactl, driven from user space by user/c/nvctl.c the way
//! NVIDIA's libraries start (version check, RM client, build-version control call),
//! and NVKMS (nvidia-modeset) through /dev/nvidia-modeset, driven by user/c/nvkms.c
//! (and user/c/nvscan.c, which sets a mode on bare metal).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use core::panic::PanicInfo;
use rust_os::process;
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use rust_os::{kc, programs, serial_println, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    let _ = rust_os::ext2::init(); // the test disk: glibc + nvidia-smi, when installed
    process::init();
    kc::init(); // runs nvidia_init_module -> rm_init_rm(), /dev/nvidiactl
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

#[cfg(rustos_nvidia)]
mod nv {
    use alloc::string::String;
    use alloc::vec::Vec;
    use rust_os::process::{self, exited};
    use rust_os::{serial_println, tty};

    extern "C" {
        pub static rk_nv_rm_state: i32;
        pub fn rk_nv_glue_selftest() -> i32;
    }

    pub const VERSION: &str = env!("RUSTOS_NVIDIA_VERSION");

    pub fn run(argv: &[&str]) -> (i32, String) {
        x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
        let pid = process::spawn_foreground(argv[0], argv).expect("spawn");
        let st = process::wait_blocking(pid);
        let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
        (st, String::from_utf8_lossy(&out).into_owned())
    }

    pub fn nvctl() {
        let (st, out) = run(&["/usr/bin/nvctl", VERSION]);
        serial_println!("{}", out.trim_end());
        assert_eq!(st, exited(0), "nvctl:\n{}", out);
        assert!(out.contains(&alloc::format!("nvctl: RM {}, 0 cards, 0 GPUs attached", VERSION)), "{}", out);
    }

    #[cfg(rustos_nvidia_modeset)]
    extern "C" {
        pub static rk_nvkms_state: i32;
    }

    #[cfg(rustos_nvidia_modeset)]
    pub fn nvkms() {
        let (st, out) = run(&["/usr/bin/nvkms", VERSION]);
        serial_println!("{}", out.trim_end());
        assert_eq!(st, exited(0), "nvkms:\n{}", out);
        assert!(out.contains("nvkms: no GPU (ALLOC_DEVICE status"), "{}", out);
        // ...and the same line in the kernel log, through /dev/kmsg.
        assert!(log().lines().any(|l| l.ends_with("] nvkms: no GPU (ALLOC_DEVICE status 4)")), "{}", log());
    }

    /// user/c/nvscan.c: with no GPU it stops before touching NVKMS or RM.
    #[cfg(rustos_nvidia_modeset)]
    pub fn nvscan() {
        let (st, out) = run(&["/usr/bin/nvscan", VERSION]);
        serial_println!("{}", out.trim_end());
        assert_eq!(st, exited(0), "nvscan:\n{}", out);
        assert!(out.contains("nvscan: no GPU"), "{}", out);
        assert_eq!(run(&["/usr/bin/nvscan"]).0, exited(2), "nvscan without a version must print its usage");
        assert_eq!(run(&["/usr/bin/nvscan", VERSION, "12x"]).0, exited(2), "a bad size must be refused");
    }

    /// NVIDIA's own nvidia-smi + NVML (tools/install-nvidia-smi.sh), when on the test disk.
    pub fn nvidia_smi() -> Option<(i32, String)> {
        use alloc::string::ToString;
        let have = rust_os::ext2::with(|fs| fs.walk(&["bin".to_string(), "nvidia-smi".to_string()]).map(|_| ())).is_ok();
        if !have {
            serial_println!("(skipped: run tools/install-nvidia-smi.sh target/test-disk.img)");
            return None;
        }
        let (st, out) = run(&["/bin/sh", "-c", "RUSTOS_STRACE=1 exec /disk/bin/nvidia-smi"]);
        serial_println!("nvidia-smi status {:#x}:\n{}", st, out.trim_end());
        Some((st, out))
    }

    /// The Vulkan loader + NVIDIA's ICD + vulkaninfo (tools/install-vulkan.sh), when on
    /// the test disk. QEMU has no NVIDIA GPU, so this only shows how far the driver gets.
    pub fn vulkaninfo() -> Option<(i32, String)> {
        use alloc::string::ToString;
        let have = rust_os::ext2::with(|fs| fs.walk(&["bin".to_string(), "vulkaninfo".to_string()]).map(|_| ())).is_ok();
        if !have {
            serial_println!("(skipped: run tools/install-vulkan.sh target/test-disk.img)");
            return None;
        }
        let (st, out) = run(&["/bin/sh", "-c", "RUSTOS_STRACE=2 VK_LOADER_DEBUG=error,warn,info,driver exec /disk/bin/vulkaninfo --summary 2>&1"]);
        serial_println!("vulkaninfo status {:#x}:\n{}", st, out.trim_end());
        Some((st, out))
    }

    /// user/vulkan/vkdisplay (tools/install-vulkan.sh): VK_KHR_display straight to the
    /// monitor. QEMU has no NVIDIA GPU, so it must find none and say so, not crash.
    pub fn vkdisplay() -> Option<(i32, String)> {
        use alloc::string::ToString;
        let have = rust_os::ext2::with(|fs| fs.walk(&["bin".to_string(), "vkdisplay".to_string()]).map(|_| ())).is_ok();
        if !have {
            serial_println!("(skipped: run tools/install-vulkan.sh target/test-disk.img)");
            return None;
        }
        let (st, out) = run(&["/bin/sh", "-c", "exec /disk/bin/vkdisplay 1 2>&1"]);
        serial_println!("vkdisplay status {:#x}:\n{}", st, out.trim_end());
        Some((st, out))
    }

    /// user/vulkan/vkscene (tools/install-vulkan.sh): the 3D scene. Same as vkdisplay:
    /// with no GPU in QEMU it must say why and exit 1.
    pub fn vkscene() -> Option<(i32, String)> {
        use alloc::string::ToString;
        let have = rust_os::ext2::with(|fs| fs.walk(&["bin".to_string(), "vkscene".to_string()]).map(|_| ())).is_ok();
        if !have {
            serial_println!("(skipped: run tools/install-vulkan.sh target/test-disk.img)");
            return None;
        }
        let (st, out) = run(&["/bin/sh", "-c", "exec /disk/bin/vkscene 1 2>&1"]);
        serial_println!("vkscene status {:#x}:\n{}", st, out.trim_end());
        Some((st, out))
    }

    pub fn log() -> String { String::from_utf8_lossy(&rust_os::klog::snapshot()).into_owned() }
}

fn skipped() { serial_println!("(skipped: built without RUSTOS_NVIDIA)"); }

#[test_case]
fn rm_core_initialises() {
    #[cfg(rustos_nvidia)]
    assert_eq!(unsafe { nv::rk_nv_rm_state }, 1, "nvidia_init_module failed (see NVRM lines above)");
    #[cfg(not(rustos_nvidia))]
    skipped();
}

/// The capability tree exists before rm_init_rm, so RM's system capabilities register.
#[test_case]
fn rm_capabilities_register() {
    #[cfg(rustos_nvidia)]
    {
        let log = nv::log();
        assert!(!log.contains("Sys Cap creation failed"), "{}", log);
    }
    #[cfg(not(rustos_nvidia))]
    skipped();
}

/// Version check, GPU list, RM client, GET_BUILD_VERSION_V2 -> our pinned version.
#[test_case]
fn nvidiactl_from_user_space() {
    #[cfg(rustos_nvidia)]
    nv::nvctl();
    #[cfg(not(rustos_nvidia))]
    skipped();
}

/// Clients left allocated at exit are freed by close(), and opening again works:
/// repeated runs don't leak memory.
#[test_case]
fn nvidiactl_repeated_opens_do_not_leak() {
    #[cfg(rustos_nvidia)]
    {
        nv::nvctl(); // warm up RM's caches and the program's page cache
        let frames = rust_os::frame::free_frames();
        for _ in 0..5 { nv::nvctl(); }
        let after = rust_os::frame::free_frames();
        assert!(after + 64 >= frames, "5 runs of nvctl leaked {} frames", frames - after);
    }
    #[cfg(not(rustos_nvidia))]
    skipped();
}

/// The glue GPU bring-up runs on, without a GPU: RM's system memory (chunked and
/// contiguous, every cache type, kernel mappings across pages), DMA limits, the
/// kernel-thread queues, firmware lookup errors. Twice, to see it leaks nothing.
#[test_case]
fn glue_selftest() {
    #[cfg(rustos_nvidia)]
    {
        assert_eq!(unsafe { nv::rk_nv_glue_selftest() }, 0, "C self-test failed (see log)");
        let frames = rust_os::frame::free_frames();
        assert_eq!(unsafe { nv::rk_nv_glue_selftest() }, 0, "C self-test failed on the second run");
        let after = rust_os::frame::free_frames();
        assert!(after + 8 >= frames, "self-test leaked {} frames", frames - after);
    }
    #[cfg(not(rustos_nvidia))]
    skipped();
}

/// NVKMS (nv-modeset-kernel.o, csrc/nvidia-modeset) loads after RM and makes
/// /dev/nvidia-modeset (195:254).
#[test_case]
fn modeset_loads() {
    #[cfg(rustos_nvidia_modeset)]
    {
        assert_eq!(unsafe { nv::rk_nvkms_state }, 1, "nvidia-modeset failed to load (see log)");
        assert!(nv::log().contains("nvidia-modeset: loaded"), "{}", nv::log());
    }
    #[cfg(not(rustos_nvidia_modeset))]
    serial_println!("(skipped: built without nv-modeset-kernel.o)");
}

/// user/c/nvkms.c through /dev/nvidia-modeset: a wrong version and a short parameter
/// block are refused, and the real ALLOC_DEVICE reports no GPU (QEMU has none). The
/// device's files are NVKMS's, not RM's: nvctl still works alongside.
#[test_case]
fn modeset_from_user_space() {
    #[cfg(rustos_nvidia_modeset)]
    {
        nv::nvkms();
        nv::nvscan();
        nv::nvctl();
    }
    #[cfg(not(rustos_nvidia_modeset))]
    serial_println!("(skipped: built without nv-modeset-kernel.o)");
}

#[test_case]
fn modeset_repeated_opens_do_not_leak() {
    #[cfg(rustos_nvidia_modeset)]
    {
        nv::nvkms();
        let frames = rust_os::frame::free_frames();
        for _ in 0..5 { nv::nvkms(); }
        let after = rust_os::frame::free_frames();
        assert!(after + 64 >= frames, "5 runs of nvkms leaked {} frames", frames - after);
    }
    #[cfg(not(rustos_nvidia_modeset))]
    serial_println!("(skipped: built without nv-modeset-kernel.o)");
}

/// nvidia-uvm (RUSTOS_NVIDIA_UVM=1), compiled from NVIDIA's source against
/// csrc/nvidia-uvm: user/c/uvmtest.c through /dev/nvidia-uvm: UVM_INITIALIZE and
/// managed memory, whose pages UVM's CPU fault handler supplies (vm_insert_page),
/// split by munmap, write-protected by mprotect. No GPU needed.
#[test_case]
fn uvm_managed_memory() {
    #[cfg(rustos_nvidia_uvm)]
    {
        let (st, out) = nv::run(&["/usr/bin/uvmtest"]);
        serial_println!("{}", out.trim_end());
        assert_eq!(st, process::exited(0), "uvmtest:\n{}\nlog:\n{}", out, nv::log());
        assert!(out.contains("uvmtest: ok"), "{}", out);
    }
    #[cfg(not(rustos_nvidia_uvm))]
    serial_println!("(skipped: built without RUSTOS_NVIDIA_UVM=1)");
}

#[test_case]
fn uvm_repeated_runs_do_not_leak() {
    #[cfg(rustos_nvidia_uvm)]
    {
        assert_eq!(nv::run(&["/usr/bin/uvmtest"]).0, process::exited(0));
        let frames = rust_os::frame::free_frames();
        for _ in 0..5 { assert_eq!(nv::run(&["/usr/bin/uvmtest"]).0, process::exited(0)); }
        let after = rust_os::frame::free_frames();
        assert!(after + 64 >= frames, "5 runs of uvmtest leaked {} frames", frames.saturating_sub(after));
    }
    #[cfg(not(rustos_nvidia_uvm))]
    serial_println!("(skipped: built without RUSTOS_NVIDIA_UVM=1)");
}

/// user/c/uvmgpu.c (UVM_REGISTER_GPU, GPU VA space, migrations: bare metal) with no
/// GPU: it stops at opening one, cleanly.
#[test_case]
fn uvmgpu_without_a_gpu_fails_cleanly() {
    #[cfg(rustos_nvidia_uvm)]
    {
        let (st, out) = nv::run(&["/usr/bin/uvmgpu"]);
        serial_println!("{}", out.trim_end());
        assert_eq!(st, process::exited(1), "{}", out);
        assert!(out.contains("uvmgpu: FAIL open the GPU"), "{}", out);
    }
    #[cfg(not(rustos_nvidia_uvm))]
    serial_println!("(skipped: built without RUSTOS_NVIDIA_UVM=1)");
}

/// NVIDIA's closed libcuda (tools/install-cuda.sh) loads and initialises against our
/// nvidia + nvidia-uvm: user/cuda/cudatest.cu gets the driver's version, then finds no
/// device (QEMU has no GPU: see below). On bare metal it goes on to run kernels.
#[test_case]
fn cuda_initialises_without_a_gpu() {
    #[cfg(rustos_nvidia_uvm)]
    {
        use alloc::string::ToString;
        let have = rust_os::ext2::with(|fs| fs.walk(&["bin".to_string(), "cudatest".to_string()]).map(|_| ())).is_ok();
        if !have {
            serial_println!("(skipped: run tools/install-cuda.sh target/test-disk.img)");
            return;
        }
        let (st, out) = nv::run(&["/bin/sh", "-c", "RUSTOS_STRACE=1 exec /disk/bin/cudatest"]);
        serial_println!("cudatest status {:#x}:\n{}", st, out.trim_end());
        assert!(out.contains("cudatest: driver API 13"), "{}", out);
        // cuInit's last step here is a Confidential Computing capabilities query, which
        // RM refuses while no GPU is lockable (NV_ERR_INVALID_LOCK_STATE: Linux never
        // gets here with no GPU, nvidia.ko does not load), and libcuda then gives up
        // with cudaErrorUnknown (999). Anything else is a new failure on our side.
        assert!(out.contains("FAIL cudaGetDeviceCount(&count): unknown error (999)"), "{}\nlog:\n{}", out, nv::log());
        assert_eq!(st, process::exited(1), "{}", out);
    }
    #[cfg(not(rustos_nvidia_uvm))]
    serial_println!("(skipped: built without RUSTOS_NVIDIA_UVM=1)");
}

/// NVIDIA's closed nvidia-smi (glibc, NVML) against our driver. No GPU in QEMU.
#[test_case]
fn nvidia_smi_runs() {
    #[cfg(rustos_nvidia)]
    if let Some((st, out)) = nv::nvidia_smi() {
        let _ = (st, out);
    }
    #[cfg(not(rustos_nvidia))]
    skipped();
}

/// Exploratory: NVIDIA's Vulkan driver under the loader (no GPU in QEMU).
#[test_case]
fn vulkaninfo_runs() {
    #[cfg(rustos_nvidia)]
    if let Some((st, out)) = nv::vulkaninfo() {
        let _ = (st, out);
    }
    #[cfg(not(rustos_nvidia))]
    skipped();
}

#[test_case]
fn vkdisplay_without_gpu_fails_cleanly() {
    #[cfg(rustos_nvidia)]
    if let Some((st, out)) = nv::vkdisplay() {
        // exit(1) with a reason, not a signal: with no GPU NVIDIA's ICD refuses the
        // instance (VK_ERROR_INCOMPATIBLE_DRIVER) or there is no display to find.
        assert_eq!(st, process::exited(1), "{}", out);
        assert!(out.contains("FAIL "), "{}", out);
    }
    #[cfg(not(rustos_nvidia))]
    skipped();
}

#[test_case]
fn vkscene_without_gpu_fails_cleanly() {
    #[cfg(rustos_nvidia)]
    if let Some((st, out)) = nv::vkscene() {
        assert_eq!(st, process::exited(1), "{}", out);
        assert!(out.contains("FAIL "), "{}", out);
    }
    #[cfg(not(rustos_nvidia))]
    skipped();
}

#[test_case]
fn z_no_c_warnings() {
    assert_eq!(kc::WARNINGS.load(core::sync::atomic::Ordering::Relaxed), 0, "C code hit WARN_ON");
}
