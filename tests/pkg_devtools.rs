//! The developer tools as packages (kpkg's recipes/{curl,make,cmake,ninja,pkgconf}.sh),
//! with the gcc package: installed from a signed repository over HTTPS (tools/runner.sh
//! pkg_devtools*), then curl against the test server, and C and C++ projects built
//! with make, cmake + make, cmake + ninja, and pkg-config + libcurl.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::drivers::usb;
use kellos::process::{self, exited};
use kellos::vfs::{self, mount};
use kellos::{entry_point, ext2, net, persist, programs, serial_println, tty, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    serial_println!("[test] usb: {}", usb::init());
    serial_println!("[test] net: {:?}", net::init());
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn sh(script: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn_foreground("/bin/sh", &["sh"]).unwrap();
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    serial_println!("{}", out.escape_ascii());
    (st, String::from_utf8_lossy(&out).into())
}

fn expect(out: &str, wants: &[&str]) {
    for w in wants { assert!(out.contains(w), "missing {:?} in:\n{}", w, out); }
}

const PROFILE: &str = "set -e\n. /etc/profile\ncd /root\n";

fn run(script: &str) -> (i32, String) {
    let mut s = String::from(PROFILE);
    s.push_str(script);
    sh(&s)
}

#[test_case]
fn a_install() {
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    let (st, out) = sh("kpkg install gcc curl make cmake ninja pkgconf || exit 1\n\
        kpkg list\nls -l /usr/local/bin/cmake /opt/gcc/bin/cc\nexit 0\n");
    expect(&out, &["installed curl 8.", "installed make 4.", "installed cmake 4.", "installed ninja 1.",
                   "installed pkgconf 3.", "installed gcc 14."]);
    assert_eq!(st, exited(0), "{}", out);
}

/// curl over TLS: the test server with its CA, and refused without it.
#[test_case]
fn b_curl() {
    let (st, out) = run("curl --version\n\
        curl -sS --cacert /etc/kpkg/ca/test.pem https://10.0.2.100/v/index.json | head -c 30; echo\n\
        set +e; curl -sS https://10.0.2.100/v/index.json >/dev/null 2>&1; echo \"untrusted rc=$?\"\nexit 0\n");
    expect(&out, &["curl 8.", "OpenSSL/3.", "zlib/", "{", "untrusted rc=60"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// make with a Makefile (cc), and pkgconf.
#[test_case]
fn c_make_and_pkgconf() {
    let (st, out) = run("rm -rf mk && mkdir mk && cd mk\n\
        printf '#include <stdio.h>\\nint main(void) { puts(\"made by make\"); return 0; }\\n' > hello.c\n\
        printf 'hello: hello.c\\n\\t$(CC) -O2 -o $@ $<\\n' > Makefile\n\
        make --version | head -1\nmake\n./hello\n\
        pkg-config --version\npkg-config --modversion libcurl\nexit 0\n");
    expect(&out, &["GNU Make 4.", "made by make", "3.0.", "8."]);
    assert_eq!(st, exited(0), "{}", out);
}

/// cmake: a C++ program and a shared library, with Ninja and with Unix Makefiles.
#[test_case]
fn d_cmake() {
    let (st, out) = run("rm -rf cm && mkdir -p cm && cd cm\n\
        cat > CMakeLists.txt <<'EOF'\n\
cmake_minimum_required(VERSION 3.20)\n\
project(kgreet CXX)\n\
add_library(kgreet SHARED kgreet.cpp)\n\
add_executable(hello main.cpp)\n\
target_link_libraries(hello kgreet)\n\
EOF\n\
        printf '#include <string>\\nstd::string kgreet() { return std::string(\"built by cmake\"); }\\n' > kgreet.cpp\n\
        printf '#include <iostream>\\n#include <string>\\nstd::string kgreet();\\nint main() { std::cout << kgreet() << std::endl; }\\n' > main.cpp\n\
        cmake --version | head -1\n\
        cmake -S . -B b-ninja -G Ninja >/dev/null\ncmake --build b-ninja\n./b-ninja/hello\n\
        grep CMAKE_SYSTEM_NAME b-ninja/CMakeCache.txt || grep -r 'CMAKE_SYSTEM_NAME ' b-ninja/CMakeFiles/*/CMakeSystem.cmake\n\
        cmake -S . -B b-make >/dev/null\ncmake --build b-make\n./b-make/hello\n\
        readelf -n b-make/hello | grep -c Kellos\nexit 0\n");
    expect(&out, &["cmake version 4.", "built by cmake", "kellos"]);
    assert_eq!(out.matches("built by cmake").count() >= 2, true, "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

/// A program using libcurl, built with pkg-config's flags, fetches from the test server.
#[test_case]
fn e_libcurl() {
    let (st, out) = run("rm -rf lc && mkdir lc && cd lc\n\
        cat > get.c <<'EOF'\n\
#include <curl/curl.h>\n\
#include <stdio.h>\n\
int main(void) {\n\
CURL *c = curl_easy_init();\n\
curl_easy_setopt(c, CURLOPT_URL, \"https://10.0.2.100/v/index.json\");\n\
curl_easy_setopt(c, CURLOPT_CAINFO, \"/etc/kpkg/ca/test.pem\");\n\
curl_easy_setopt(c, CURLOPT_NOBODY, 1L);\n\
CURLcode r = curl_easy_perform(c);\n\
long code = 0; curl_easy_getinfo(c, CURLINFO_RESPONSE_CODE, &code);\n\
printf(\"libcurl %s: %s, HTTP %ld\\n\", curl_version_info(CURLVERSION_NOW)->version, curl_easy_strerror(r), code);\n\
return r != CURLE_OK;\n\
}\n\
EOF\n\
        cc -O2 $(pkg-config --cflags libcurl) get.c -o get $(pkg-config --static --libs libcurl)\n./get\nexit 0\n");
    expect(&out, &["libcurl 8.", "No error, HTTP 200"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn f_remove() {
    let (st, out) = sh("kpkg remove curl make cmake ninja pkgconf gcc || exit 1\n\
        [ ! -e /opt/cmake ] && [ ! -e /usr/local/bin/curl ] && [ ! -e /usr/local/lib/pkgconfig/libcurl.pc ] && echo tools-gone\nexit 0\n");
    expect(&out, &["removed cmake", "tools-gone"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
    mount::shutdown();
    assert!(!mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "still mounted after shutdown");
    serial_println!("[test] unmounted; the runner checks the data partition with e2fsck");
}
