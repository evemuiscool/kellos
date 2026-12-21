//! The tools for building from source (kpkg's recipes/{perl,m4,autoconf,automake,libtool,
//! bison,flex,patch,diffutils}.sh), with gcc, make and pkgconf: installed from a signed
//! repository over HTTPS (tools/runner.sh pkg_buildtools*), then each tried, an
//! autotools project with a libtool library made from nothing, and GNU hello built from
//! its release tarball with ./configure && make.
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
const TOOLS: &str = "gcc make pkgconf curl perl m4 autoconf automake libtool bison flex patch diffutils";

fn run(script: &str) -> (i32, String) {
    let mut s = String::from(PROFILE);
    s.push_str(script);
    sh(&s)
}

#[test_case]
fn a_install() {
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    let (st, out) = sh(&alloc::format!("kpkg install {} || exit 1\nkpkg list\nexit 0\n", TOOLS));
    expect(&out, &["installed perl 5.", "installed m4 1.", "installed autoconf 2.", "installed automake 1.",
                   "installed libtool 2.", "installed bison 3.", "installed flex 2.", "installed patch 2.",
                   "installed diffutils 3.", "installed gcc 14."]);
    assert_eq!(st, exited(0), "{}", out);
}

/// Perl with its XS modules, and an XS module of our own built and installed (to
/// /usr/local, not the package's /opt/perl) with the gcc package.
#[test_case]
fn b_perl() {
    let (st, out) = run("perl -v | grep 'This is perl'\n\
        perl -MPOSIX -MList::Util=sum -MDigest::SHA=sha256_hex -MStorable=dclone -MEncode -MCompress::Zlib -MData::Dumper \
        -e 'print \"sum \", sum(1..10), \" sha \", substr(sha256_hex(\"kellos\"), 0, 8), \" floor \", POSIX::floor(2.7), \" zlib \", length(compress(\"x\" x 1000)) < 100 ? \"ok\" : \"bad\", \"\\n\"'\n\
        rm -rf Kgreet && h2xs -A -n Kgreet >/dev/null && cd Kgreet\n\
        printf '\\nint\\nanswer()\\n    CODE:\\n        RETVAL = 42;\\n    OUTPUT:\\n        RETVAL\\n' >> Kgreet.xs\n\
        perl Makefile.PL >/dev/null && make >/dev/null\n\
        perl -Mblib -MKgreet -e 'print \"xs answer \", Kgreet::answer(), \"\\n\"'\n\
        make install >/dev/null\ncd /root\nperl -MKgreet -e 'print \"installed xs \", Kgreet::answer(), \"\\n\"'\n\
        find /usr/local/lib/perl5 -name Kgreet.so | head -1\nexit 0\n");
    expect(&out, &["This is perl 5", "sum 55 sha", "floor 2 zlib ok", "xs answer 42", "installed xs 42",
                   "/usr/local/lib/perl5/site_perl/"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// diff and patch, and a calculator from bison and flex.
#[test_case]
fn c_diff_patch_bison_flex() {
    let (st, out) = run("rm -rf dp && mkdir dp && cd dp\n\
        printf 'one\\ntwo\\nthree\\n' > a.txt; cp a.txt a.orig; printf 'one\\n2\\nthree\\n' > b.txt\n\
        set +e; diff -u a.txt b.txt > p.diff; echo \"diff rc=$?\"; set -e\n\
        patch a.txt < p.diff && cmp a.txt b.txt && echo patched\n\
        cat > calc.y <<'EOF'\n\
%{\n\
#include <stdio.h>\n\
int yylex(void); void yyerror(const char *s) { fprintf(stderr, \"%s\\n\", s); }\n\
%}\n\
%token NUM\n\
%left '+' '-'\n\
%left '*' '/'\n\
%%\n\
line: expr '\\n' { printf(\"= %d\\n\", $1); } ;\n\
expr: expr '+' expr { $$ = $1 + $3; } | expr '-' expr { $$ = $1 - $3; }\n\
| expr '*' expr { $$ = $1 * $3; } | expr '/' expr { $$ = $1 / $3; } | NUM ;\n\
%%\n\
int main(void) { return yyparse(); }\n\
EOF\n\
        cat > calc.l <<'EOF'\n\
%{\n\
#include \"calc.tab.h\"\n\
%}\n\
%option noyywrap\n\
%%\n\
[0-9]+ { yylval = atoi(yytext); return NUM; }\n\
[-+*/\\n] { return yytext[0]; }\n\
[ \\t] ;\n\
%%\n\
EOF\n\
        bison --version | head -1; flex --version\n\
        bison -d calc.y && flex calc.l && cc -O2 calc.tab.c lex.yy.c -o calc\n\
        echo '2 + 3 * 4' | ./calc\nexit 0\n");
    expect(&out, &["diff rc=1", "patched", "bison (GNU Bison) 3.", "flex 2.", "= 14"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// An autotools project from nothing (without config.site: automake's config.guess,
/// which knows Kellos, answers): autoreconf (aclocal with libtool's and pkgconf's
/// macros, autoconf, automake, libtoolize), configure, a libtool shared library and a
/// program linked to it, installed and run.
#[test_case]
fn d_autotools() {
    let (st, out) = run("rm -rf at inst && mkdir at && cd at\n\
        cat > configure.ac <<'EOF'\n\
AC_INIT([kgreet], [1.0])\n\
AC_CONFIG_AUX_DIR([build-aux])\n\
AC_CONFIG_MACRO_DIRS([m4])\n\
AM_INIT_AUTOMAKE([foreign])\n\
AC_PROG_CC\n\
LT_INIT\n\
PKG_PROG_PKG_CONFIG\n\
AC_CONFIG_FILES([Makefile])\n\
AC_OUTPUT\n\
EOF\n\
        printf 'ACLOCAL_AMFLAGS = -I m4\\nlib_LTLIBRARIES = libkgreet.la\\nlibkgreet_la_SOURCES = kgreet.c\\nbin_PROGRAMS = hello\\nhello_SOURCES = main.c\\nhello_LDADD = libkgreet.la\\n' > Makefile.am\n\
        printf '#include <stdio.h>\\nvoid kgreet(void) { puts(\"hello from libtool\"); }\\n' > kgreet.c\n\
        printf 'void kgreet(void);\\nint main(void) { kgreet(); return 0; }\\n' > main.c\n\
        mkdir -p m4\nautoreconf -fi\n\
        grep -c 'kellos:' build-aux/config.guess\n\
        CONFIG_SITE=/dev/null ./configure --prefix=/root/inst | grep -E 'build system type|shared libraries'\n\
        make >/dev/null && make install >/dev/null\n/root/inst/bin/hello\nls /root/inst/lib/libkgreet.so*\nexit 0\n");
    expect(&out, &["build system type... x86_64-pc-linux-musl", "shared libraries... yes", "hello from libtool",
                   "/root/inst/lib/libkgreet.so"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// GNU hello from its release tarball: ./configure && make && make check-free run.
/// Its config.guess is older than Kellos, so config.site (the gcc package) answers.
#[test_case]
fn e_gnu_hello() {
    let (st, out) = run("rm -rf hello-* && curl -sSf --cacert /etc/kpkg/ca/test.pem -o hello.tar.gz https://10.0.2.100/g/hello-2.12.3.tar.gz\n\
        tar -xzf hello.tar.gz && cd hello-2.12.3\n\
        ./configure --disable-nls | grep 'build system type'\nmake >/dev/null\n./hello\n./hello -g 'Kellos builds GNU'\nexit 0\n");
    expect(&out, &["build system type... (cached) x86_64-pc-linux-musl", "Hello, world!", "Kellos builds GNU"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn f_remove() {
    let (st, out) = sh(&alloc::format!("kpkg remove {} || exit 1\n\
        [ ! -e /opt/perl ] && [ ! -e /usr/local/bin/autoreconf ] && [ ! -e /usr/local/share/aclocal/libtool.m4 ] && echo tools-gone\nexit 0\n", TOOLS));
    expect(&out, &["removed perl", "tools-gone"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
    mount::shutdown();
    assert!(!mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "still mounted after shutdown");
    serial_println!("[test] unmounted; the runner checks the data partition with e2fsck");
}
