//! kpkg-repo: make and sign a Kellos package repository (docs/packages.md), on the
//! machine that builds the packages.
//!
//!   kpkg-repo keygen KEYFILE        a new signing key: KEYFILE (secret, mode 600) and
//!                                   KEYFILE.pub (for /etc/kpkg/keys/)
//!   kpkg-repo pubkey KEYFILE        print the public key
//!   kpkg-repo check PKG.kpkg...     read packages as kpkg would, and say what's in them
//!   kpkg-repo index DIR KEYFILE     DIR/index.json from every DIR/*.kpkg, and its
//!                                   signature DIR/index.json.sig
use kpkg::archive::{self, Kind, Zstd};
use kpkg::{check_path, sha256_hex, sign, Index, IndexEntry, Manifest, INDEX_FORMAT, MANIFEST};
use std::fs;
use std::io::{self, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::ExitCode;

/// Read a whole package: its manifest, and its installed size; every path checked.
fn inspect(p: &Path) -> Result<(Manifest, u64, usize), String> {
    let f = fs::File::open(p).map_err(|e| format!("{}: {}", p.display(), e))?;
    let mut m: Option<Manifest> = None;
    let (mut bytes, mut n) = (0u64, 0usize);
    let bad = |s: String| io::Error::other(s);
    archive::walk(Zstd::new(BufReader::new(f)), |e, body| {
        match &m {
            None => {
                if e.path != MANIFEST || e.kind != Kind::File { return Err(bad(format!("first entry is {:?}, not {}", e.path, MANIFEST))); }
                let mut v = Vec::new();
                body.read_to_end(&mut v)?;
                let man: Manifest = serde_json::from_slice(&v).map_err(|err| bad(format!("{}: {}", MANIFEST, err)))?;
                man.check().map_err(bad)?;
                m = Some(man);
            }
            Some(man) => {
                check_path(&man.name, &e.path, e.kind == Kind::Dir).map_err(bad)?;
                if e.mode & 0o6000 != 0 { eprintln!("kpkg-repo: warning: {}: setuid/setgid is dropped when installed", e.path); }
                bytes += io::copy(body, &mut io::sink())?;
                n += 1;
            }
        }
        Ok(())
    }).map_err(|e| format!("{}: {}", p.display(), e))?;
    let m = m.ok_or_else(|| format!("{}: empty", p.display()))?;
    for c in &m.conffiles {
        // A conffile must be in the package (checked by name only here).
        if c.is_empty() { return Err(format!("{}: empty conffile name", p.display())); }
    }
    Ok((m, bytes, n))
}

fn run(args: &[String]) -> Result<(), String> {
    let a = |i: usize| args.get(i).map(|s| s.as_str()).ok_or_else(|| "missing argument (see the top of src/repo.rs)".to_string());
    match a(0)? {
        "keygen" => {
            let path = Path::new(a(1)?);
            if path.exists() { return Err(format!("{} exists already", path.display())); }
            let (sk, pk) = sign::generate()?;
            let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).map_err(|e| format!("{}: {}", path.display(), e))?;
            writeln!(f, "{}", sk).map_err(|e| e.to_string())?;
            let pubp = format!("{}.pub", path.display());
            fs::write(&pubp, format!("{}\n", pk)).map_err(|e| format!("{}: {}", pubp, e))?;
            println!("{}", pk);
        }
        "pubkey" => {
            let sk = fs::read_to_string(a(1)?).map_err(|e| format!("{}: {}", a(1).unwrap(), e))?;
            println!("{}", sign::public_of(&sk)?);
        }
        "check" => {
            for p in &args[1..] {
                let (m, bytes, n) = inspect(Path::new(p))?;
                println!("{} {}: {} entries, {} bytes installed", m.name, m.version, n, bytes);
            }
        }
        "index" => {
            let dir = Path::new(a(1)?);
            let sk = fs::read_to_string(a(2)?).map_err(|e| format!("{}: {}", a(2).unwrap(), e))?;
            let mut names: Vec<String> = fs::read_dir(dir).map_err(|e| format!("{}: {}", dir.display(), e))?
                .filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.ends_with(".kpkg")).collect();
            names.sort();
            let mut packages = Vec::new();
            for n in names {
                let p = dir.join(&n);
                let (manifest, installed_size, _) = inspect(&p)?;
                if n != manifest.file_name() { return Err(format!("{}: should be named {}", p.display(), manifest.file_name())); }
                let data = fs::read(&p).map_err(|e| format!("{}: {}", p.display(), e))?;
                packages.push(IndexEntry { manifest, file: n, size: data.len() as u64, sha256: sha256_hex(&data), installed_size });
            }
            let index = Index { format: INDEX_FORMAT, packages };
            let data = serde_json::to_vec_pretty(&index).unwrap();
            let sig = sign::sign(&sk, &data)?;
            fs::write(dir.join("index.json"), &data).map_err(|e| e.to_string())?;
            fs::write(dir.join("index.json.sig"), format!("{}\n", sig)).map_err(|e| e.to_string())?;
            println!("{}: {} packages, signed by {}", dir.display(), index.packages.len(), sign::public_of(&sk)?);
        }
        c => return Err(format!("no command {:?} (keygen, pubkey, check, index)", c)),
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => { eprintln!("kpkg-repo: {}", e); ExitCode::FAILURE }
    }
}
