//! Builds the user programs in `user/` and generates the table that embeds them
//! into the kernel image (see src/programs.rs).
use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let user = root.join("user");
    for p in ["build.sh", "c", "rust-hello/src", "rust-hello/Cargo.toml"] {
        println!("cargo:rerun-if-changed={}", user.join(p).display());
    }

    // Run with a clean environment: the outer cargo's CARGO_* / RUSTFLAGS variables
    // would otherwise leak into the nested build for a different target.
    let status = Command::new("bash")
        .arg(user.join("build.sh"))
        .env_clear()
        .env("PATH", env::var("PATH").unwrap_or_default())
        .env("HOME", env::var("HOME").unwrap_or_default())
        .status()
        .expect("failed to run user/build.sh");
    assert!(status.success(), "building user programs failed");

    // Disk images: disk.img is created once and then persists across runs;
    // target/test-disk.img is what the tests boot with (read-only snapshot).
    println!("cargo:rerun-if-changed={}", root.join("tools/mkdisk.sh").display());
    for (img, label) in [("disk.img", "rust-os"), ("target/test-disk.img", "test")] {
        let path = root.join(img);
        if !path.exists() {
            let ok = Command::new("bash")
                .arg(root.join("tools/mkdisk.sh"))
                .arg(&path)
                .arg(label)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok { println!("cargo:warning=could not create {} (need e2fsprogs: mkfs.ext2, debugfs)", img); }
        }
    }

    // Python (tools/build-python.sh) goes onto the test disk so tests/python.rs can run it.
    let py = root.join("third_party/python-root/bin/python3");
    println!("cargo:rerun-if-changed={}", py.display());
    let test_disk = root.join("target/test-disk.img");
    let stale = |img: &PathBuf| match (fs::metadata(&py).and_then(|m| m.modified()), fs::metadata(img).and_then(|m| m.modified())) {
        (Ok(p), Ok(i)) => p > i || fs::metadata(img).map(|m| m.len() < 256 << 20).unwrap_or(true),
        _ => false,
    };
    if py.exists() && stale(&test_disk) {
        let ok = Command::new("bash").arg(root.join("tools/install-python.sh")).arg(&test_disk)
            .status().map(|s| s.success()).unwrap_or(false);
        if !ok { println!("cargo:warning=could not install Python onto the test disk"); }
    }

    let mut names: Vec<String> = fs::read_dir(user.join("bin"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();

    let mut out = String::from("pub static PROGRAMS: &[(&str, &[u8])] = &[\n");
    for n in &names {
        let path = user.join("bin").join(n);
        out += &format!("    ({:?}, include_bytes!({:?})),\n", n, path.display().to_string());
    }
    // BusyBox (built separately by tools/build-busybox.sh, since it needs downloads).
    let bb = user.join("prebuilt/busybox");
    let applets = user.join("prebuilt/busybox.applets");
    println!("cargo:rerun-if-changed={}", bb.display());
    println!("cargo:rerun-if-changed={}", applets.display());
    let mut applet_list = String::new();
    if bb.exists() && applets.exists() {
        out += &format!("    (\"busybox\", include_bytes!({:?})),\n", bb.display().to_string());
        for a in fs::read_to_string(&applets).unwrap().lines().filter(|l| !l.is_empty()) {
            applet_list += &format!("{:?}, ", a);
        }
    } else {
        println!("cargo:warning=BusyBox not built (run tools/build-busybox.sh); /bin will only have rust-os's own programs");
    }
    // GNU bash (tools/build-bash.sh): the login shell when present.
    let bash = user.join("prebuilt/bash");
    println!("cargo:rerun-if-changed={}", bash.display());
    if bash.exists() {
        out += &format!("    (\"bash\", include_bytes!({:?})),\n", bash.display().to_string());
    }
    out += "];\n";
    out += &format!("/// BusyBox applets: each becomes /bin/<name> unless rust-os has its own program.\npub static BUSYBOX_APPLETS: &[&str] = &[{}];\n", applet_list);
    fs::write(PathBuf::from(env::var("OUT_DIR").unwrap()).join("programs.rs"), out).unwrap();
}
