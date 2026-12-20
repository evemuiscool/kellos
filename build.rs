//! Builds the user programs in `user/` and generates the table that embeds them
//! into the kernel image (see src/programs.rs).
use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    kellos_syscall_table(&root);
    compat_syscall_table(&root, "kellos32", 1088);
    compat_syscall_table(&root, "linux32", 512);
    kellos_build_id(&root);
    build_kernel_c(&root);
    let user = root.join("user");
    for p in ["build.sh", "c", "c32", "kellos", "rust-hello/src", "rust-hello/Cargo.toml"] {
        println!("cargo:rerun-if-changed={}", user.join(p).display());
    }

    // Run with a clean environment: the outer cargo's CARGO_* / RUSTFLAGS variables
    // would otherwise leak into the nested build for a different target.
    let status = Command::new("bash")
        .arg(user.join("build.sh"))
        .env_clear()
        .env("PATH", env::var("PATH").unwrap_or_default())
        .env("HOME", env::var("HOME").unwrap_or_default())
        // Where its cargo finds crates (offline, vendored, when Kellos builds itself).
        .envs(env::var("CARGO_HOME").ok().map(|h| ("CARGO_HOME", h)))
        .status()
        .expect("failed to run user/build.sh");
    assert!(status.success(), "building user programs failed");

    // Disk images: disk.img is created once and then persists across runs;
    // target/test-disk.img is what the tests boot with (read-only snapshot).
    println!("cargo:rerun-if-changed={}", root.join("tools/mkdisk.sh").display());
    for (img, label) in [("disk.img", "kellos"), ("target/test-disk.img", "test")] {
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

    // glibc and its test programs (tools/install-glibc.sh) go onto the test disk too, for
    // tests/dynlink.rs: redone when the script or the programs change, or the disk does.
    let glibc_inputs = [root.join("tools/install-glibc.sh"), user.join("glibc/ghello.c"), user.join("glibc/gxx.cc"), user.join("threads/threadtest.c")];
    for p in &glibc_inputs { println!("cargo:rerun-if-changed={}", p.display()); }
    let stamp = root.join("target/test-disk.glibc");
    let mtime = |p: &PathBuf| fs::metadata(p).and_then(|m| m.modified()).ok();
    let glibc_stale = match mtime(&stamp) {
        Some(t) => glibc_inputs.iter().chain([&test_disk]).any(|p| mtime(p).is_some_and(|m| m > t)),
        None => true,
    };
    if test_disk.exists() && glibc_stale && std::path::Path::new("/lib64/ld-linux-x86-64.so.2").exists() {
        let ok = Command::new("bash").arg(root.join("tools/install-glibc.sh")).arg(&test_disk)
            .args(["/usr/bin/ls", "/usr/bin/sort", "/usr/bin/stat"])
            .status().map(|s| s.success()).unwrap_or(false);
        if ok { let _ = fs::write(&stamp, b""); } else { println!("cargo:warning=could not install glibc onto the test disk"); }
    }

    // The same for 32-bit programs (tools/install-glibc32.sh, tests/compat32.rs), if the
    // host has the i386 libraries.
    let glibc32_inputs = [root.join("tools/install-glibc32.sh"), user.join("glibc/crt32.S"), user.join("glibc/g32test.c"),
                          user.join("glibc/ghello.c"), user.join("glibc/gxx.cc"), user.join("threads/threadtest.c")];
    for p in &glibc32_inputs { println!("cargo:rerun-if-changed={}", p.display()); }
    let stamp32 = root.join("target/test-disk.glibc32");
    let glibc32_stale = match mtime(&stamp32) {
        Some(t) => glibc32_inputs.iter().chain([&test_disk]).any(|p| mtime(p).is_some_and(|m| m > t)),
        None => true,
    };
    if test_disk.exists() && glibc32_stale && std::path::Path::new("/lib/i386-linux-gnu/libstdc++.so.6").exists() {
        let ok = Command::new("bash").arg(root.join("tools/install-glibc32.sh")).arg(&test_disk)
            .status().map(|s| s.success()).unwrap_or(false);
        if ok {
            // It wrote to the disk after the 64-bit stamp: don't install those again for it.
            let _ = fs::write(&stamp, b"");
            let _ = fs::write(&stamp32, b"");
        } else { println!("cargo:warning=could not install i386 glibc onto the test disk"); }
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
        println!("cargo:warning=BusyBox not built (run tools/build-busybox.sh); /bin will only have kellos's own programs");
    }
    // GNU bash (tools/build-bash.sh): the login shell when present.
    let bash = user.join("prebuilt/bash");
    println!("cargo:rerun-if-changed={}", bash.display());
    if bash.exists() {
        out += &format!("    (\"bash\", include_bytes!({:?})),\n", bash.display().to_string());
    }
    // Dropbear (tools/build-dropbear.sh): SSH client, server and tools in one binary, which
    // looks at the name it is run by (the links are added to ROOT_SYMLINKS below).
    let dropbear = user.join("prebuilt/dropbearmulti");
    let dropbear_license = user.join("prebuilt/dropbear.LICENSE");
    println!("cargo:rerun-if-changed={}", dropbear.display());
    println!("cargo:rerun-if-changed={}", dropbear_license.display());
    let have_dropbear = dropbear.exists() && dropbear_license.exists();
    if have_dropbear {
        out += &format!("    (\"dropbearmulti\", include_bytes!({:?})),\n", dropbear.display().to_string());
    }
    // Shell scripts (user/scripts, tracked in git): Kellos's own commands written in sh.
    let scripts = user.join("scripts");
    println!("cargo:rerun-if-changed={}", scripts.display());
    if let Ok(rd) = fs::read_dir(&scripts) {
        let mut s: Vec<PathBuf> = rd.map(|e| e.unwrap().path()).filter(|p| p.is_file()).collect();
        s.sort();
        for p in s {
            println!("cargo:rerun-if-changed={}", p.display());
            let n = p.file_name().unwrap().to_str().unwrap().to_string();
            out += &format!("    ({:?}, include_bytes!({:?})),\n", n, p.display().to_string());
        }
    }
    out += "];\n";
    // Shared libraries and dynamically linked programs (tools/build-dynamic.sh): a tree
    // that goes into the root filesystem as it is (lib/ld-musl-x86_64.so.1, usr/lib, ...).
    let dynroot = user.join("prebuilt/dynroot");
    println!("cargo:rerun-if-changed={}", dynroot.display());
    out += "/// Extra files for the root filesystem: (absolute path, mode, contents).\npub static ROOT_FILES: &[(&str, u32, &[u8])] = &[\n";
    // ... and the static disk tools (tools/build-disktools.sh), the same way.
    let disktools = user.join("prebuilt/disktools");
    println!("cargo:rerun-if-changed={}", disktools.display());
    // ... and kpkg with ldconfig (tools/build-kpkg.sh).
    let kpkg = user.join("prebuilt/kpkg");
    println!("cargo:rerun-if-changed={}", kpkg.display());
    if !kpkg.exists() { println!("cargo:warning=kpkg not built (run tools/build-kpkg.sh): no package manager in this image"); }
    let mut files = Vec::new();
    let mut links = Vec::new();
    for tree in [&dynroot, &disktools, &kpkg] {
        let mut f = Vec::new();
        collect_files(tree, &mut f);
        for p in f {
            let rel = p.strip_prefix(tree).unwrap().display().to_string();
            match fs::read_link(&p) {
                Ok(t) => links.push((rel, t.display().to_string())),
                Err(_) => files.push((p, rel)),
            }
        }
    }
    if have_dropbear {
        files.push((dropbear_license, "usr/lib/dropbear/LICENSE".to_string()));
        for n in ["dropbear", "ssh", "dbclient", "scp", "ssh-keygen", "dropbearkey", "dropbearconvert"] {
            links.push((format!("bin/{}", n), "dropbearmulti".to_string()));
        }
    }
    files.sort();
    links.sort();
    for (f, rel) in &files {
        println!("cargo:rerun-if-changed={}", f.display());
        let exec = fs::metadata(f).map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0).unwrap_or(false);
        out += &format!("    (\"/{}\", {:#o}, include_bytes!({:?})),\n", rel, if exec { 0o755 } else { 0o644 }, f.display().to_string());
    }
    out += "];\n";
    out += "/// Symbolic links for the root filesystem: (absolute path, target).\npub static ROOT_SYMLINKS: &[(&str, &str)] = &[\n";
    for (rel, t) in &links { out += &format!("    (\"/{}\", {:?}),\n", rel, t); }
    out += "];\n";
    out += &format!("/// BusyBox applets: each becomes /bin/<name> unless kellos has its own program.\npub static BUSYBOX_APPLETS: &[&str] = &[{}];\n", applet_list);
    fs::write(PathBuf::from(env::var("OUT_DIR").unwrap()).join("programs.rs"), out).unwrap();
}

/// The Kellos syscall table (src/abi.rs's `kellos::TABLE`) from src/abi/kellos.tbl, the
/// file the Kellos C library's syscall numbers come from too: lines of
/// `<kellos number> <name> <handler>` (handler = Linux number of the implementing handler).
fn kellos_syscall_table(root: &std::path::Path) {
    // 0..1024: calls shared with Linux, at their Linux numbers, handled by the Linux
    // handler of that number. 1024..: Kellos-only calls, each handled by the handler of
    // its own number (abi::kellos::KELLOS_ONLY_BASE; docs/abi.md, "Numbers").
    const NR_SYSCALLS: usize = 1088;
    const KELLOS_ONLY_BASE: usize = 1024;
    let tbl = root.join("src/abi/kellos.tbl");
    println!("cargo:rerun-if-changed={}", tbl.display());
    let mut table = vec![None; NR_SYSCALLS];
    for (i, line) in fs::read_to_string(&tbl).unwrap().lines().enumerate() {
        let f: Vec<&str> = line.split('#').next().unwrap().split_whitespace().collect();
        if f.is_empty() { continue; }
        let parsed = if f.len() == 3 { f[0].parse::<usize>().ok().zip(f[2].parse::<u16>().ok()) } else { None };
        let Some((nr, handler)) = parsed else { panic!("{}:{}: want '<number> <name> <handler>'", tbl.display(), i + 1) };
        assert!(nr < NR_SYSCALLS, "{}:{}: Kellos number {} out of range", tbl.display(), i + 1, nr);
        assert!(table[nr].is_none(), "{}:{}: Kellos number {} listed twice", tbl.display(), i + 1, nr);
        if nr >= KELLOS_ONLY_BASE {
            assert!(handler as usize == nr, "{}:{}: Kellos-only call {} must have handler {}", tbl.display(), i + 1, nr, nr);
        } else {
            assert!((handler as usize) < KELLOS_ONLY_BASE, "{}:{}: Kellos-only handler {} at a Linux-range number", tbl.display(), i + 1, handler);
        }
        table[nr] = Some((handler, f[1].to_string()));
    }
    let mut out = format!("/// Generated by build.rs from src/abi/kellos.tbl.\nstatic TABLE: [u16; {}] = [\n", NR_SYSCALLS);
    for (nr, e) in table.iter().enumerate() {
        out += &match e {
            Some((h, name)) => format!("    {}, // {} {}\n", h, nr, name),
            None => format!("    NONE, // {}\n", nr),
        };
    }
    out += "];\n";
    fs::write(PathBuf::from(env::var("OUT_DIR").unwrap()).join("kellos_syscalls.rs"), out).unwrap();
}

/// src/abi/<abi>.tbl -> `pub static TABLE: [Entry; nr]` for src/compat/<abi>.rs (the
/// format is described in the tables).
fn compat_syscall_table(root: &std::path::Path, abi: &str, nr_syscalls: usize) {
    let tbl = root.join(format!("src/abi/{abi}.tbl"));
    println!("cargo:rerun-if-changed={}", tbl.display());
    let mut table: Vec<Option<(String, String, String)>> = vec![None; nr_syscalls];
    for (i, line) in fs::read_to_string(&tbl).unwrap().lines().enumerate() {
        let at = || format!("{}:{}", tbl.display(), i + 1);
        let f: Vec<&str> = line.split('#').next().unwrap().split_whitespace().collect();
        if f.is_empty() { continue; }
        assert!(f.len() == 3 || f.len() == 4, "{}: want '<number> <name> <handler> [args]'", at());
        let nr: usize = f[0].parse().unwrap_or_else(|_| panic!("{}: bad number", at()));
        assert!(nr < nr_syscalls && table[nr].is_none(), "{}: number {} out of range or listed twice", at(), nr);
        let handler = if f[2] == "compat" { "COMPAT".to_string() } else {
            f[2].parse::<u16>().unwrap_or_else(|_| panic!("{}: bad handler", at())).to_string()
        };
        let sig = f.get(3).copied().unwrap_or("");
        let regs: usize = sig.chars().map(|c| match c { 'u' | 'i' | 'p' => 1, 'l' => 2, _ => panic!("{}: bad argument letter", at()) }).sum();
        assert!(regs <= 6, "{}: more than six registers", at());
        table[nr] = Some((handler, format!("{sig:u<6}"), f[1].to_string()));
    }
    let mut out = format!("/// Generated by build.rs from src/abi/{abi}.tbl.\npub static TABLE: [Entry; {nr_syscalls}] = [\n");
    for (nr, e) in table.iter().enumerate() {
        out += &match e {
            Some((h, sig, name)) => format!("    Entry {{ handler: {h}, sig: *b\"{sig}\" }}, // {nr} {name}\n"),
            None => format!("    Entry {{ handler: NONE, sig: *b\"uuuuuu\" }}, // {nr}\n"),
        };
    }
    out += "];\n";
    fs::write(PathBuf::from(env::var("OUT_DIR").unwrap()).join(format!("{abi}_syscalls.rs")), out).unwrap();
}

/// KELLOS_BUILD_ID (for kellos_abi_info): "<git commit>[-dirty] <profile>".
fn kellos_build_id(root: &std::path::Path) {
    let git = |args: &[&str]| Command::new("git").arg("-C").arg(root).args(args).output().ok()
        .filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let commit = git(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    let profile = env::var("PROFILE").unwrap_or_default();
    println!("cargo:rustc-env=KELLOS_BUILD_ID={}{} {}", commit, if dirty { "-dirty" } else { "" }, profile);
    // Rebuilt when HEAD moves (commit, checkout); a dirty tree is noticed when
    // something else makes cargo rerun this script.
    for p in ["HEAD", "logs/HEAD"] {
        if let Some(f) = git(&["rev-parse", "--git-path", p]) { println!("cargo:rerun-if-changed={}", root.join(f).display()); }
    }
}

fn collect_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let link = fs::symlink_metadata(&p).map(|m| m.file_type().is_symlink()).unwrap_or(false);
        if link { out.push(p) } else if p.is_dir() { collect_files(&p, out) } else if p.is_file() { out.push(p) }
    }
}

/// Kernel C (csrc/, see csrc/README.md): every .c in csrc/{lib,drivers,tests} plus the
/// prebuilt objects in `KELLOS_KC_OBJECTS` (space-separated paths, e.g. NVIDIA's
/// nv-kernel.o) go into libkc.a, linked in whole (init calls are found by section, so
/// nothing may be dropped for being unreferenced; unused functions are still removed
/// by --gc-sections). Flags match what Linux and NVIDIA build kernel objects with.
fn build_kernel_c(root: &std::path::Path) {
    let csrc = root.join("csrc");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("kc");
    let _ = fs::remove_dir_all(&out);
    fs::create_dir_all(&out).unwrap();
    println!("cargo:rerun-if-changed={}", csrc.display());
    println!("cargo:rerun-if-env-changed=KELLOS_KC_OBJECTS");
    println!("cargo:rerun-if-env-changed=KELLOS_KC_CFLAGS");

    let gcc_include = Command::new("gcc").arg("-print-file-name=include").output().expect("gcc not found (needed for csrc/)");
    let gcc_include = String::from_utf8(gcc_include.stdout).unwrap().trim().to_string();
    let mut flags: Vec<String> = [
        "-std=gnu11", "-O2", "-g", "-ffreestanding", "-nostdinc",
        // Code model and ABI of the kernel: top 2 GiB, no red zone, no FPU/SIMD registers.
        "-mcmodel=kernel", "-mno-red-zone", "-mgeneral-regs-only", "-mno-mmx", "-mno-sse", "-mno-sse2", "-mno-80387",
        "-fno-pic", "-fno-pie", "-fno-common", "-fno-strict-aliasing", "-fno-delete-null-pointer-checks",
        "-fno-omit-frame-pointer", "-fno-asynchronous-unwind-tables", "-fno-unwind-tables", "-fcf-protection=none",
        // Uncompressed debug info: rust-lld links these, and the native Kellos one has no
        // zlib (GNU as compresses by default on some systems, Kellos's included).
        "-gz=none",
        "-fno-stack-clash-protection",
        // Stack canaries against one global guard (the default is %fs:0x28, i.e. TLS).
        "-fstack-protector-strong", "-mstack-protector-guard=global",
        "-ffunction-sections", "-fdata-sections",
        "-Wall", "-Wextra", "-Wno-unused-parameter", "-Wno-sign-compare", "-Werror",
    ].iter().map(|s| s.to_string()).collect();
    flags.push(format!("-isystem{}", gcc_include));
    flags.push(format!("-I{}", csrc.join("include").display()));
    if let Ok(extra) = env::var("KELLOS_KC_CFLAGS") { flags.extend(extra.split_whitespace().map(String::from)); }

    // A coverage build for fuzzing (tools/build-kcov.sh passes --cfg kellos_kcov).
    println!("cargo::rustc-check-cfg=cfg(kellos_kcov)");
    if env::var_os("CARGO_CFG_KELLOS_KCOV").is_some() {
        flags.extend(["-DKELLOS_KCOV", "-fsanitize-coverage=trace-pc,trace-cmp"].map(String::from));
    }

    let mut objs = Vec::new();
    for dir in ["lib", "drivers", "tests"] {
        let Ok(rd) = fs::read_dir(csrc.join(dir)) else { continue };
        let mut srcs: Vec<PathBuf> = rd.map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "c")).collect();
        srcs.sort();
        for src in srcs {
            let obj = out.join(format!("{}-{}.o", dir, src.file_stem().unwrap().to_str().unwrap()));
            let st = Command::new("gcc").args(&flags).arg("-c").arg(&src).arg("-o").arg(&obj).status().expect("gcc");
            assert!(st.success(), "compiling {} failed", src.display());
            objs.push(obj);
        }
    }
    println!("cargo::rustc-check-cfg=cfg(kellos_nvidia)");
    println!("cargo:rerun-if-env-changed=KELLOS_NVIDIA");
    if let Some(nv) = env::var("KELLOS_NVIDIA").ok().filter(|s| !s.is_empty()) {
        objs.extend(build_nvidia_glue(root, &flags, &out, &PathBuf::from(nv)));
        println!("cargo:rustc-cfg=kellos_nvidia");
    }
    println!("cargo::rustc-check-cfg=cfg(kellos_amdgpu)");
    println!("cargo:rerun-if-env-changed=KELLOS_AMDGPU");
    if let Some(linux) = env::var("KELLOS_AMDGPU").ok().filter(|s| !s.is_empty()) {
        objs.extend(build_amdgpu_shim(&csrc, &flags, &out, &PathBuf::from(linux)));
        println!("cargo:rustc-cfg=kellos_amdgpu");
    }
    if let Ok(extra) = env::var("KELLOS_KC_OBJECTS") {
        for o in extra.split_whitespace() {
            let p = PathBuf::from(o);
            assert!(p.exists(), "KELLOS_KC_OBJECTS: {} does not exist", o);
            println!("cargo:rerun-if-changed={}", p.display());
            objs.push(p);
        }
    }
    let lib = out.join("libkc.a");
    let st = Command::new("ar").arg("rcs").arg(&lib).args(&objs).status().expect("ar");
    assert!(st.success(), "ar failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static:+whole-archive=kc");
}

/// Linux's amdgpu and DRM (`KELLOS_AMDGPU=target/amdgpu/linux.o`, built by
/// tools/build-amdgpu.sh with the Linux side of the glue in it) and the kellos side of
/// the glue, csrc/amdgpu/shim.c. Cfg kellos_amdgpu. Nothing is stubbed: a symbol
/// linux.o needs that neither side has is a link error.
fn build_amdgpu_shim(csrc: &std::path::Path, flags: &[String], out: &std::path::Path, linux: &std::path::Path) -> Vec<PathBuf> {
    assert!(linux.exists(), "KELLOS_AMDGPU: {} does not exist (run tools/build-amdgpu.sh)", linux.display());
    println!("cargo:rerun-if-changed={}", linux.display());
    let obj = out.join("amdgpu-shim.o");
    let st = Command::new("gcc").args(flags).arg("-c").arg(csrc.join("amdgpu/shim.c")).arg("-o").arg(&obj).status().expect("gcc");
    assert!(st.success(), "compiling csrc/amdgpu/shim.c failed");
    vec![obj, linux.to_path_buf()]
}

/// NVIDIA's resource manager core (`KELLOS_NVIDIA=target/nvidia/nv-kernel.o`, built by
/// tools/build-nvidia.sh) and our glue for it, csrc/nvidia/*.c, compiled against
/// NVIDIA's kernel-interface headers. Every symbol nv-kernel.o needs that the glue does
/// not define yet gets a weak stub that panics with its name; the list is written to
/// missing.txt next to nv-kernel.o (the glue to-do list).
///
/// If nv-modeset-kernel.o (NVKMS, the display core) is next to it, that and its glue,
/// csrc/nvidia-modeset/*.c, are linked too (cfg kellos_nvidia_modeset).
fn build_nvidia_glue(root: &std::path::Path, flags: &[String], out: &std::path::Path, nv: &std::path::Path) -> Vec<PathBuf> {
    assert!(nv.exists(), "KELLOS_NVIDIA: {} does not exist (run tools/build-nvidia.sh)", nv.display());
    println!("cargo:rerun-if-changed={}", nv.display());
    let glue = root.join("csrc/nvidia");
    // NVIDIA's headers: the copy in the tree, or the clone nv-kernel.o was built from when
    // that is another version (tools/build-nvidia.sh --from-source).
    let version = fs::read_to_string(nv.with_file_name("VERSION")).unwrap_or_default();
    let tree = root.join("third_party/nvidia");
    let same = fs::read_to_string(tree.join("VERSION")).is_ok_and(|v| v.trim() == version.trim());
    let kopen = if same { tree } else { root.join("third_party/nvidia-open") }.join("kernel-open");
    assert!(kopen.exists(), "{} missing (run tools/build-nvidia.sh)", kopen.display());
    let mut flags = flags.to_vec();
    flags.push(format!("-I{}", glue.join("include").display()));
    flags.push(format!("-I{}", kopen.join("common/inc").display()));
    flags.push(format!("-iquote{}", kopen.join("nvidia").display()));
    for d in ["-DNVRM", "-D__KERNEL__", "-DNV_KERNEL_INTERFACE_LAYER", "-DNVIDIA_UNDEF_LEGACY_BIT_MACROS"] {
        flags.push(d.to_string());
    }
    flags.push(format!("-DNV_VERSION_STRING=\"{}\"", version.trim()));
    println!("cargo:rustc-env=KELLOS_NVIDIA_VERSION={}", version.trim());
    println!("cargo:rerun-if-env-changed=KELLOS_NVIDIA_UVM");
    let uvm_enabled = env::var("KELLOS_NVIDIA_UVM").is_ok_and(|v| v == "1");
    // The glue's side of UVM (nv-uvm-interface.c): NVIDIA's nv_uvm_interface.c, or no-ops.
    flags.push(format!("-DKELLOS_NVIDIA_UVM={}", uvm_enabled as u8));

    let mut objs = Vec::new();
    let mut srcs: Vec<PathBuf> = fs::read_dir(&glue).unwrap().map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "c")).collect();
    srcs.sort();
    for src in srcs {
        let obj = out.join(format!("nvidia-{}.o", src.file_stem().unwrap().to_str().unwrap()));
        let st = Command::new("gcc").args(&flags).arg("-c").arg(&src).arg("-o").arg(&obj).status().expect("gcc");
        assert!(st.success(), "compiling {} failed", src.display());
        objs.push(obj);
    }

    // NVKMS: its glue sees NVIDIA's nvidia-modeset headers as well. Its objects come
    // after nvidia's, and it loads by late_initcall, after nvidia's module_init.
    let modeset = nv.with_file_name("nv-modeset-kernel.o");
    println!("cargo::rustc-check-cfg=cfg(kellos_nvidia_modeset)");
    println!("cargo:rerun-if-changed={}", modeset.display());
    let mut cores = vec![nv.to_path_buf()];
    if modeset.exists() {
        let mut mflags = flags.clone();
        mflags.push(format!("-I{}", kopen.join("nvidia-modeset").display()));
        let mut srcs: Vec<PathBuf> = fs::read_dir(root.join("csrc/nvidia-modeset")).unwrap().map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "c")).collect();
        srcs.sort();
        for src in srcs {
            let obj = out.join(format!("nvidia-modeset-{}.o", src.file_stem().unwrap().to_str().unwrap()));
            let st = Command::new("gcc").args(&mflags).arg("-c").arg(&src).arg("-o").arg(&obj).status().expect("gcc");
            assert!(st.success(), "compiling {} failed", src.display());
            objs.push(obj);
        }
        cores.push(modeset);
        println!("cargo:rustc-cfg=kellos_nvidia_modeset");
    }

    // nvidia-uvm (KELLOS_NVIDIA_UVM=1): compiled from NVIDIA's source by us, so its
    // undefined symbols get stubs like the prebuilt cores'.
    println!("cargo::rustc-check-cfg=cfg(kellos_nvidia_uvm)");
    if uvm_enabled {
        let uvm = build_nvidia_uvm(root, &flags, out, &kopen, version.trim());
        let all = out.join("nvidia-uvm-all.o");
        let st = Command::new("ld").arg("-r").arg("-o").arg(&all).args(&uvm).status().expect("ld");
        assert!(st.success(), "ld -r of nvidia-uvm failed");
        cores.push(all);
        println!("cargo:rustc-cfg=kellos_nvidia_uvm");
    }

    // Undefined in nv-kernel.o and not defined by the glue -> weak panicking stub.
    let syms = |args: &[&str], files: &[PathBuf]| -> std::collections::BTreeSet<String> {
        let o = Command::new("nm").args(args).args(files).output().expect("nm");
        String::from_utf8(o.stdout).unwrap().lines()
            .filter_map(|l| l.split_whitespace().last().map(String::from))
            .filter(|s| !s.ends_with(':') && !s.is_empty()).collect()
    };
    // Rust's compiler_builtins provides these (weakly: a weak stub could win).
    const BUILTINS: [&str; 5] = ["memcpy", "memmove", "memset", "memcmp", "bcmp"];
    let undefined = syms(&["-u"], &cores);
    let mut defined = syms(&["-g", "--defined-only"], &objs);
    defined.extend(syms(&["-g", "--defined-only"], &cores));
    let missing: Vec<&String> = undefined.iter()
        .filter(|s| !defined.contains(*s) && !BUILTINS.contains(&s.as_str())).collect();
    let mut asm = String::from("/* generated by build.rs: NVIDIA symbols the glue does not provide yet */\n");
    for s in &missing {
        asm += &format!(".section .text.nvstub.{s},\"ax\",@progbits\n.weak {s}\n.type {s},@function\n{s}:\n\
            \tleaq .Lnvstub_{s}(%rip), %rdi\n\tjmp rk_nv_unimplemented\n\
            .section .rodata.nvstub.{s},\"aMS\",@progbits,1\n.Lnvstub_{s}: .asciz \"{s}\"\n");
    }
    asm += ".section .note.GNU-stack,\"\",@progbits\n";
    let stub_s = out.join("nvidia-stubs.S");
    fs::write(&stub_s, asm).unwrap();
    let stub_o = out.join("nvidia-stubs.o");
    let st = Command::new("gcc").arg("-c").arg(&stub_s).arg("-o").arg(&stub_o).status().expect("gcc");
    assert!(st.success(), "assembling nvidia-stubs.S failed");
    let list: String = missing.iter().map(|s| format!("{s}\n")).collect();
    let _ = fs::write(nv.with_file_name("missing.txt"), list);

    objs.push(stub_o);
    objs.extend(cores);
    objs
}

/// nvidia-uvm: NVIDIA's kernel-open/nvidia-uvm/*.c (the list in its Kbuild file, less
/// nvstatus.c, which nv-kernel.o already has) compiled against our Linux API for it,
/// csrc/nvidia-uvm/include/uvm-os.h, plus our C half of that API (csrc/nvidia-uvm/*.c).
/// NVIDIA's code is compiled as NVIDIA's Kbuild does (warnings are not errors); ours
/// with the usual -Werror. About 100 files: compiled on all CPUs.
fn build_nvidia_uvm(root: &std::path::Path, flags: &[String], out: &std::path::Path, kopen: &std::path::Path, version: &str) -> Vec<PathBuf> {
    let ours = root.join("csrc/nvidia-uvm");
    let dir = kopen.join("nvidia-uvm");
    let kbuild = fs::read_to_string(dir.join("nvidia-uvm-sources.Kbuild")).expect("nvidia-uvm-sources.Kbuild");
    let mut jobs: Vec<(PathBuf, Vec<String>)> = Vec::new();
    let mut common: Vec<String> = flags.iter()
        .filter(|f| !f.starts_with("-I") && !f.starts_with("-iquote") && !f.starts_with("-DKELLOS_NVIDIA_UVM")).cloned().collect();
    common.splice(0..0, [format!("-I{}", ours.join("include").display())]);
    common.push(format!("-I{}", root.join("csrc/include").display()));
    common.push(format!("-I{}", kopen.join("common/inc").display()));
    common.push(format!("-I{}", dir.display()));
    for d in ["-D__KERNEL__", "-DMODULE", "-DNVRM", "-DNV_UVM_ENABLE", "-DNV_KERNEL_INTERFACE_LAYER", "-DNV_SPECTRE_V2=0",
              "-DNVIDIA_UVM_ENABLED", "-DNVIDIA_UNDEF_LEGACY_BIT_MACROS", "-DLinux", "-D__linux__"] {
        common.push(d.to_string());
    }
    common.push(format!("-DNV_VERSION_STRING=\"{}\"", version));
    let nvidia: Vec<String> = common.iter().filter(|f| *f != "-Werror" && *f != "-Wextra").cloned()
        .chain(["-Wno-unused-function", "-Wno-cast-qual", "-Wno-format-extra-args", "-Wno-unused-but-set-variable",
                "-Wno-unused-variable", "-Werror=undef"].iter().map(|s| s.to_string())).collect();
    for line in kbuild.lines() {
        let Some(f) = line.strip_prefix("NVIDIA_UVM_SOURCES += nvidia-uvm/") else { continue };
        if f.trim() == "nvstatus.c" { continue; }
        jobs.push((dir.join(f.trim()), nvidia.clone()));
    }
    let mut mine: Vec<PathBuf> = fs::read_dir(&ours).unwrap().map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "c")).collect();
    mine.sort();
    for src in mine { jobs.push((src, common.clone())); }
    println!("cargo:rerun-if-changed={}", dir.display());
    println!("cargo:rerun-if-changed={}", ours.display());

    let objs: Vec<PathBuf> = jobs.iter().map(|(src, _)| out.join(format!("uvm-{}.o", src.file_stem().unwrap().to_str().unwrap()))).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed = std::sync::Mutex::new(Vec::new());
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    std::thread::scope(|sc| {
        for _ in 0..cpus {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some((src, fl)) = jobs.get(i) else { break };
                let o = Command::new("gcc").args(fl).arg("-c").arg(src).arg("-o").arg(&objs[i]).output().expect("gcc");
                if !o.status.success() {
                    failed.lock().unwrap().push(format!("{}:\n{}", src.display(), String::from_utf8_lossy(&o.stderr)));
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    assert!(failed.is_empty(), "compiling nvidia-uvm failed:\n{}", failed.join("\n"));
    objs
}
