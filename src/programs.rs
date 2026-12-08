//! User programs embedded in the kernel image (built from `user/` by build.rs).
//! There's no filesystem yet, so this is our "/bin".
include!(concat!(env!("OUT_DIR"), "/programs.rs"));

pub fn find(name: &str) -> Option<&'static [u8]> {
    PROGRAMS.iter().find(|(n, _)| *n == name).map(|(_, d)| *d)
}
