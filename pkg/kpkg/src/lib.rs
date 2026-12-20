//! Kellos packages (docs/packages.md): what `kpkg` (on Kellos) and `kpkg-repo` (on the
//! machine that builds packages) share.
//!
//! A package is a zstd-compressed tar archive, `<name>_<version>.kpkg`. Its first entry
//! is `.kpkg.json`, the [`Manifest`]; the rest are paths relative to `/`, allowed only in
//! the places [`check_path`] lists. A repository is a directory of packages with
//! `index.json` ([`Index`]) and `index.json.sig`, an Ed25519 signature of it.
pub mod archive;
pub mod http;
pub mod sign;

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// The manifest's name inside a package: always its first entry.
pub const MANIFEST: &str = ".kpkg.json";
/// The repository index format this kpkg understands.
pub const INDEX_FORMAT: u32 = 1;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Dep {
    pub name: String,
    /// The lowest version that will do; any version when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends: Vec<Dep>,
    /// What its programs need to run: "static" (or empty), "glibc" (Debian's), "musl",
    /// or "kellos" (the Kellos C library, for native Kellos programs). kpkg refuses a
    /// package whose runtime's dynamic linker isn't there ([`runtime_loader`]).
    #[serde(default)]
    pub runtime: String,
    /// Files under /etc that the user may edit: an upgrade keeps an edited one and puts
    /// the new version beside it as `<name>.kellos-new`, as Kellos does for its own /etc.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conffiles: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct IndexEntry {
    #[serde(flatten)]
    pub manifest: Manifest,
    /// The package file, relative to the repository's URL.
    pub file: String,
    pub size: u64,
    pub sha256: String,
    /// The bytes of its files once installed.
    pub installed_size: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Index {
    pub format: u32,
    pub packages: Vec<IndexEntry>,
}

/// Package names: lower-case letters, digits and `+-.`, starting with a letter or digit.
pub fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty() && b.len() <= 64 && b[0].is_ascii_alphanumeric()
        && b.iter().all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"+-.".contains(&c))
}

pub fn valid_version(v: &str) -> bool {
    let b = v.as_bytes();
    !b.is_empty() && b.len() <= 64 && b[0].is_ascii_digit()
        && b.iter().all(|&c| c.is_ascii_alphanumeric() || b".+~-".contains(&c))
}

impl Manifest {
    pub fn check(&self) -> Result<(), String> {
        if !valid_name(&self.name) { return Err(format!("bad package name {:?}", self.name)); }
        if !valid_version(&self.version) { return Err(format!("{}: bad version {:?}", self.name, self.version)); }
        for d in &self.depends {
            if !valid_name(&d.name) { return Err(format!("{}: bad dependency name {:?}", self.name, d.name)); }
            if let Some(m) = &d.min { if !valid_version(m) { return Err(format!("{}: bad version {:?} for {}", self.name, m, d.name)); } }
        }
        runtime_loader(&self.runtime).map_err(|e| format!("{}: {}", self.name, e))?;
        for c in &self.conffiles {
            if !c.starts_with("etc/") || check_path(&self.name, c, false) != Ok(Place::Etc) {
                return Err(format!("{}: conffile {:?} is not a file kpkg may put in /etc", self.name, c));
            }
        }
        Ok(())
    }
    pub fn file_name(&self) -> String { format!("{}_{}.kpkg", self.name, self.version) }
}

/// Compare versions: runs of digits numerically, everything between them byte by byte,
/// and a version that runs out first is the lower one (`1.0` < `1.0-1` < `1.0.1`).
pub fn version_cmp(a: &str, b: &str) -> Ordering {
    fn run(s: &[u8], digits: bool) -> (&[u8], &[u8]) {
        let n = s.iter().position(|c| c.is_ascii_digit() != digits).unwrap_or(s.len());
        s.split_at(n)
    }
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    while !a.is_empty() || !b.is_empty() {
        let (at, ar) = run(a, false);
        let (bt, br) = run(b, false);
        match at.cmp(bt) { Ordering::Equal => {} o => return o }
        let (ad, ar) = run(ar, true);
        let (bd, br) = run(br, true);
        let strip = |d: &[u8]| -> Vec<u8> { d.iter().copied().skip_while(|&c| c == b'0').collect() };
        let (ad, bd) = (strip(ad), strip(bd));
        match ad.len().cmp(&bd.len()).then(ad.cmp(&bd)) { Ordering::Equal => {} o => return o }
        a = ar;
        b = br;
    }
    Ordering::Equal
}

/// Where a path in a package goes.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Place {
    /// `opt/<name>` and below: the package's own tree, replaced as a whole.
    Opt,
    /// `usr/local/...`.
    Local,
    /// The parts of /etc a package may use: `etc/<name>/`, `etc/profile.d/`,
    /// `etc/ld.so.conf.d/`, `etc/ssl/`.
    Etc,
    /// A directory above those (`usr`, `etc`, `opt`, ...): made if missing, never owned.
    Above,
}

/// Where `path` (relative, from a package named `name`) may go, or why not.
pub fn check_path(name: &str, path: &str, is_dir: bool) -> Result<Place, String> {
    let p = path.trim_end_matches('/');
    let parts: Vec<&str> = p.split('/').collect();
    if p.is_empty() || p.starts_with('/') || parts.iter().any(|c| c.is_empty() || *c == "." || *c == "..") {
        return Err(format!("{:?}: not a plain relative path", path));
    }
    if parts.iter().any(|c| c.ends_with(".kpkg-new") || c.starts_with(".kpkg-")) {
        return Err(format!("{:?}: names ending .kpkg-new or starting .kpkg- are kpkg's own", path));
    }
    let above = |prefixes: &[&str]| is_dir && prefixes.contains(&p);
    match parts.as_slice() {
        ["opt", n, ..] if *n == name => Ok(Place::Opt),
        ["usr", "local", _, ..] => Ok(Place::Local),
        ["etc", "profile.d" | "ld.so.conf.d" | "ld-kellos-x86_64.path.d" | "ssl", _, ..] => Ok(Place::Etc),
        ["etc", n, _, ..] if *n == name => Ok(Place::Etc),
        _ if above(&["opt", "usr", "usr/local", "etc", "etc/profile.d", "etc/ld.so.conf.d",
                     "etc/ld-kellos-x86_64.path.d", "etc/ssl"]) => Ok(Place::Above),
        ["etc", n] if *n == name && is_dir => Ok(Place::Above),
        _ => Err(format!("{:?}: a package named {} may only install into /opt/{}, /usr/local, \
                          /etc/{}, /etc/profile.d, /etc/ld.so.conf.d, /etc/ld-kellos-x86_64.path.d \
                          and /etc/ssl", path, name, name, name)),
    }
}

/// The dynamic linker (relative to /) a runtime needs, or None if it needs none;
/// Err for a runtime kpkg doesn't know.
pub fn runtime_loader(runtime: &str) -> Result<Option<&'static str>, String> {
    match runtime {
        "" | "static" => Ok(None),
        "glibc" => Ok(Some("lib64/ld-linux-x86-64.so.2")),
        "musl" => Ok(Some("lib/ld-musl-x86_64.so.1")),
        "kellos" => Ok(Some("lib/ld-kellos-x86_64.so.1")),
        r => Err(format!("unknown runtime {:?} (static, glibc, musl, kellos)", r)),
    }
}

pub fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{:02x}", x)).collect() }

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 { return None; }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    hex(&sha2::Sha256::digest(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        let lt = |a, b| assert_eq!(version_cmp(a, b), Ordering::Less, "{} < {}", a, b);
        lt("1.0", "1.0-1");
        lt("1.0-1", "1.0.1");
        lt("1.9", "1.10");
        lt("2.47.3-0+deb13u1", "2.47.3-0+deb13u2");
        lt("2.47.3", "2.48");
        lt("20250419", "20250420");
        assert_eq!(version_cmp("1.01", "1.1"), Ordering::Equal);
        assert_eq!(version_cmp("2.0", "2.0"), Ordering::Equal);
    }

    #[test]
    fn paths() {
        assert_eq!(check_path("git", "opt/git", true), Ok(Place::Opt));
        assert_eq!(check_path("git", "opt/git/bin/git", false), Ok(Place::Opt));
        assert_eq!(check_path("git", "usr/local/bin/git", false), Ok(Place::Local));
        assert_eq!(check_path("git", "usr/local/bin", true), Ok(Place::Local));
        assert_eq!(check_path("git", "etc/ld.so.conf.d/opt-git.conf", false), Ok(Place::Etc));
        assert_eq!(check_path("git", "etc/git/config", false), Ok(Place::Etc));
        assert_eq!(check_path("x", "etc/ld-kellos-x86_64.path.d/x.path", false), Ok(Place::Etc));
        assert_eq!(check_path("x", "etc/ld-kellos-x86_64.path.d", true), Ok(Place::Above));
        assert!(check_path("x", "etc/ld-kellos-x86_64.path", false).is_err());
        assert_eq!(check_path("git", "etc/git", true), Ok(Place::Above));
        assert_eq!(check_path("git", "usr/local", true), Ok(Place::Above));
        assert_eq!(check_path("git", "etc", true), Ok(Place::Above));
        assert!(check_path("git", "etc", false).is_err());
        assert!(check_path("git", "etc/passwd", false).is_err());
        assert!(check_path("git", "opt/other/x", false).is_err());
        assert!(check_path("git", "opt/git/../x", false).is_err());
        assert!(check_path("git", "/opt/git/x", false).is_err());
        assert!(check_path("git", "usr/bin/git", false).is_err());
        assert!(check_path("git", "usr/local/bin/x.kpkg-new", false).is_err());
        assert!(check_path("git", "etc/git", false).is_err());
    }
}
