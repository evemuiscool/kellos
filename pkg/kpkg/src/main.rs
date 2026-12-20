//! kpkg: Kellos's package manager (docs/packages.md).
use kpkg::archive::{self, Entry, Kind, Zstd};
use kpkg::{check_path, http, sha256_hex, sign, version_cmp, Index, IndexEntry, Manifest, Place, INDEX_FORMAT, MANIFEST};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

extern "C" {
    fn geteuid() -> u32;
    fn sync();
    fn flock(fd: i32, op: i32) -> i32;
}

const USAGE: &str = "\
usage: kpkg <command> [--force] [--root DIR]

  update              fetch the package lists of the repositories in /etc/kpkg/repos
  install PKG...      install packages and what they need (PKG may also be a .kpkg file)
  remove PKG...       remove packages
  upgrade             install the newest version of every installed package
  list [-a]           installed packages (-a: every package in the lists)
  search TEXT         packages whose name or summary holds TEXT
  info PKG            what a package is
  files PKG           the files an installed package put on the disk
  clean               delete downloaded packages (/var/cache/kpkg)

  --force             install over files that belong to another package or to none,
                      and remove packages that others need
  --root DIR          work on the Kellos tree at DIR instead of / (also KPKG_ROOT)
";

type Res<T> = Result<T, String>;

#[derive(Serialize, Deserialize, Clone, Debug)]
struct FileRec {
    path: String,
    /// "f" file, "l" symbolic link, "d" directory kpkg made.
    kind: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Installed {
    #[serde(flatten)]
    manifest: Manifest,
    /// Asked for by name (not only needed by another package).
    explicit: bool,
    files: Vec<FileRec>,
    /// SHA-256 of each conffile as the package shipped it: an edited one differs.
    #[serde(default)]
    conf: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct List {
    url: String,
    index: Index,
}

struct Ctx {
    root: PathBuf,
    force: bool,
    notes: Vec<String>,
}

fn io_err(p: &Path) -> impl Fn(io::Error) -> String + '_ { move |e| format!("{}: {}", p.display(), e) }

fn write_atomic(p: &Path, data: &[u8]) -> Res<()> {
    let tmp = p.with_extension("kpkg-new");
    if let Some(d) = p.parent() { fs::create_dir_all(d).map_err(io_err(d))?; }
    let mut f = fs::File::create(&tmp).map_err(io_err(&tmp))?;
    f.write_all(data).and_then(|_| f.sync_all()).map_err(io_err(&tmp))?;
    fs::rename(&tmp, p).map_err(io_err(p))
}

fn size(n: u64) -> String {
    if n >= 10 << 20 { format!("{} MiB", n >> 20) } else if n >= 10 << 10 { format!("{} KiB", n >> 10) } else { format!("{} B", n) }
}

fn exists(p: &Path) -> bool { fs::symlink_metadata(p).is_ok() }

impl Ctx {
    fn p(&self, rel: &str) -> PathBuf { self.root.join(rel) }
    fn on_kellos(&self) -> bool { self.root == Path::new("/") }

    // ---- configuration and state -------------------------------------------------

    fn repos(&self) -> Res<Vec<String>> {
        let f = self.p("etc/kpkg/repos");
        let text = fs::read_to_string(&f).map_err(io_err(&f))?;
        Ok(text.lines().map(|l| l.split('#').next().unwrap().trim()).filter(|l| !l.is_empty())
            .map(|l| if l.ends_with('/') { l.to_string() } else { format!("{}/", l) }).collect())
    }

    fn dir_files(&self, rel: &str, exts: &[&str]) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = fs::read_dir(self.p(rel)).map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()).is_some_and(|x| exts.contains(&x))).collect()).unwrap_or_default();
        v.sort();
        v
    }

    fn list_path(&self, url: &str) -> PathBuf {
        let id: String = url.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
        self.p("var/lib/kpkg/lists").join(format!("{}.json", id))
    }

    fn available(&self) -> Res<Vec<(String, IndexEntry)>> {
        let mut out = Vec::new();
        for url in self.repos()? {
            let p = self.list_path(&url);
            let Ok(data) = fs::read(&p) else { continue };
            let l: List = serde_json::from_slice(&data).map_err(|e| format!("{}: {} (kpkg update)", p.display(), e))?;
            out.extend(l.index.packages.into_iter().map(|e| (url.clone(), e)));
        }
        Ok(out)
    }

    fn have_lists(&self) -> Res<bool> { Ok(self.repos()?.iter().any(|u| self.list_path(u).exists())) }

    fn installed(&self) -> Res<BTreeMap<String, Installed>> {
        let mut m = BTreeMap::new();
        for p in self.dir_files("var/lib/kpkg/installed", &["json"]) {
            let data = fs::read(&p).map_err(io_err(&p))?;
            let i: Installed = serde_json::from_slice(&data).map_err(|e| format!("{}: {}", p.display(), e))?;
            m.insert(i.manifest.name.clone(), i);
        }
        Ok(m)
    }

    fn record(&self, i: &Installed) -> Res<()> {
        let p = self.p("var/lib/kpkg/installed").join(format!("{}.json", i.manifest.name));
        write_atomic(&p, &serde_json::to_vec_pretty(i).unwrap())
    }

    /// One kpkg at a time; and finish what a kpkg cut off (by a power cut) left.
    fn lock(&self) -> Res<fs::File> {
        if self.on_kellos() && unsafe { geteuid() } != 0 { return Err("this needs root".into()); }
        let d = self.p("var/lib/kpkg");
        fs::create_dir_all(&d).map_err(io_err(&d))?;
        let p = d.join("lock");
        let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p).map_err(io_err(&p))?;
        use std::os::fd::AsRawFd;
        if unsafe { flock(f.as_raw_fd(), 2 | 4) } != 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock { return Err("another kpkg is running".into()); }
        }
        // An interrupted install: the new tree never went in (drop it), or the old one
        // was moved aside and the new one not yet in place (put the old one back).
        if let Ok(rd) = fs::read_dir(self.p("opt")) {
            for e in rd.filter_map(|e| e.ok()) {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with(".kpkg-new-") { let _ = fs::remove_dir_all(e.path()); }
                if let Some(name) = n.strip_prefix(".kpkg-old-") {
                    let tree = self.p("opt").join(name);
                    if exists(&tree) { let _ = fs::remove_dir_all(e.path()); } else { let _ = fs::rename(e.path(), &tree); }
                }
            }
        }
        Ok(f)
    }

    // ---- update ------------------------------------------------------------------

    fn client(&self) -> Res<http::Client> { http::Client::new(&self.dir_files("etc/kpkg/ca", &["pem", "crt"])) }

    fn update(&mut self) -> Res<()> {
        let repos = self.repos()?;
        if repos.is_empty() { return Err("no repositories in /etc/kpkg/repos".into()); }
        let mut keys = Vec::new();
        for p in self.dir_files("etc/kpkg/keys", &["pub"]) { keys.push(fs::read_to_string(&p).map_err(io_err(&p))?); }
        if keys.is_empty() { return Err("no keys in /etc/kpkg/keys: nothing to check the lists with".into()); }
        let client = self.client()?;
        let mut failed = Vec::new();
        for url in &repos {
            match fetch_index(&client, url, &keys) {
                Ok(index) => {
                    println!("{}: {} packages", url, index.packages.len());
                    let l = List { url: url.clone(), index };
                    write_atomic(&self.list_path(url), &serde_json::to_vec(&l).unwrap())?;
                }
                Err(e) => { eprintln!("kpkg: {}", e); failed.push(url.clone()); }
            }
        }
        // Lists of repositories no longer configured.
        let keep: BTreeSet<PathBuf> = repos.iter().map(|u| self.list_path(u)).collect();
        for p in self.dir_files("var/lib/kpkg/lists", &["json"]) { if !keep.contains(&p) { let _ = fs::remove_file(p); } }
        if failed.is_empty() { Ok(()) } else { Err(format!("could not update {}", failed.join(", "))) }
    }

    // ---- install -----------------------------------------------------------------

    fn install(&mut self, args: &[String], upgrade_all: bool) -> Res<()> {
        let _lock = self.lock()?;
        if (!args.is_empty() || upgrade_all) && !self.have_lists()? && !args.iter().all(|a| is_file_arg(a)) {
            println!("no package lists yet: kpkg update");
            self.update()?;
        }
        let avail = if self.have_lists()? { self.available()? } else { Vec::new() };
        let installed = self.installed()?;
        // Local package files first: their manifests say what they need.
        let mut locals: HashMap<String, (PathBuf, Manifest)> = HashMap::new();
        let mut want: Vec<String> = Vec::new();
        for a in args {
            if is_file_arg(a) {
                let p = PathBuf::from(a);
                let m = read_manifest(&p)?;
                want.push(m.name.clone());
                locals.insert(m.name.clone(), (p, m));
            } else {
                want.push(a.clone());
            }
        }
        if upgrade_all { want.extend(installed.keys().cloned()); }
        let explicit: BTreeSet<String> = args.iter().filter(|a| !is_file_arg(a)).cloned().chain(locals.keys().cloned()).collect();
        let mut r = Resolver { avail: &avail, installed: &installed, locals: &locals, out: Vec::new(), done: BTreeSet::new(), stack: Vec::new() };
        for w in &want { r.visit(w, None, true)?; }
        let plan = r.out;
        if plan.is_empty() {
            println!("{}", if upgrade_all { "everything is up to date" } else { "already installed: nothing to do" });
            return Ok(());
        }
        // Nothing that can't run here: its C library's dynamic linker must be there.
        for s in &plan {
            let m = s.manifest();
            if let Some(ld) = kpkg::runtime_loader(&m.runtime)? {
                if self.on_kellos() && !self.p(ld).exists() {
                    let what = match m.runtime.as_str() {
                        "glibc" => "glibc (tools/install-glibc.sh)",
                        "kellos" => "the Kellos C library",
                        _ => "musl",
                    };
                    let msg = format!("{} needs {}, whose /{} this Kellos doesn't have", m.name, what, ld);
                    if !self.force { return Err(format!("{} (--force installs it anyway)", msg)); }
                    self.notes.push(msg);
                }
            }
        }
        for s in &plan {
            let m = s.manifest();
            match installed.get(&m.name) {
                Some(i) => println!("  {} {} -> {}", m.name, i.manifest.version, m.version),
                None => println!("  {} {} (new)", m.name, m.version),
            }
        }
        let client = if plan.iter().any(|s| matches!(s, Source::Repo(..))) { Some(self.client()?) } else { None };
        let mut files = Vec::new();
        for s in &plan {
            files.push(match s {
                Source::Repo(url, e) => self.fetch(client.as_ref().unwrap(), url, e)?,
                Source::Local(p, _) => p.clone(),
            });
        }
        for (s, f) in plan.iter().zip(files) {
            let m = s.manifest();
            let explicit = explicit.contains(&m.name);
            self.install_one(&f, m, explicit, installed.get(&m.name))?;
            println!("installed {} {}", m.name, m.version);
        }
        self.finish()
    }

    fn fetch(&self, client: &http::Client, url: &str, e: &IndexEntry) -> Res<PathBuf> {
        let name = Path::new(&e.file).file_name().ok_or_else(|| format!("{}: bad file name", e.file))?;
        let dir = self.p("var/cache/kpkg");
        fs::create_dir_all(&dir).map_err(io_err(&dir))?;
        let dest = dir.join(name);
        if let Ok(data) = fs::read(&dest) {
            if sha256_hex(&data) == e.sha256 { return Ok(dest); }
        }
        let src = format!("{}{}", url, e.file);
        println!("get {} ({})", src, size(e.size));
        let mut r = client.get(&src)?;
        let part = dest.with_extension("part");
        let mut f = fs::File::create(&part).map_err(io_err(&part))?;
        let mut h = sha2::Sha256::new();
        let mut n: u64 = 0;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let k = r.read(&mut buf).map_err(|err| format!("{}: {}", src, err))?;
            if k == 0 { break; }
            n += k as u64;
            if n > e.size { let _ = fs::remove_file(&part); return Err(format!("{}: bigger than the list says", src)); }
            h.update(&buf[..k]);
            f.write_all(&buf[..k]).map_err(io_err(&part))?;
        }
        if n != e.size || kpkg::hex(&h.finalize()) != e.sha256 {
            let _ = fs::remove_file(&part);
            return Err(format!("{}: not the file the signed list describes ({} bytes, SHA-256 mismatch)", src, n));
        }
        f.sync_all().map_err(io_err(&part))?;
        fs::rename(&part, &dest).map_err(io_err(&dest))?;
        Ok(dest)
    }

    fn install_one(&mut self, file: &Path, expect: &Manifest, explicit: bool, prev: Option<&Installed>) -> Res<()> {
        let name = expect.name.clone();
        let installed = self.installed()?;
        // Who owns what: a path can belong to one package.
        let mut owners: HashMap<&str, &str> = HashMap::new();
        for (n, i) in &installed {
            if *n == name { continue; }
            for f in &i.files { if f.kind != "d" { owners.insert(&f.path, n); } }
        }
        let prev_paths: BTreeSet<&str> = prev.map(|p| p.files.iter().map(|f| f.path.as_str()).collect()).unwrap_or_default();
        let tree = self.p("opt").join(&name);
        if exists(&tree) && prev.is_none() && !self.force {
            return Err(format!("{} is already there, but not from kpkg (put there by the Kellos installer?): \
                                `kpkg install --force {}` replaces it with the package", tree.display(), name));
        }
        let mut tx = Tx {
            name: name.clone(),
            root: self.root.clone(),
            new_tree: self.p("opt").join(format!(".kpkg-new-{}", name)),
            tmps: Vec::new(),
            files: Vec::new(),
            conf: BTreeMap::new(),
            staged: HashMap::new(),
        };
        let _ = fs::remove_dir_all(&tx.new_tree);
        let force = self.force;
        let r = (|| -> Res<()> {
            let f = fs::File::open(file).map_err(io_err(file))?;
            let mut manifest: Option<Manifest> = None;
            let mut leaves: BTreeSet<String> = BTreeSet::new();
            archive::walk(Zstd::new(BufReader::new(f)), |e, body| {
                let Some(m) = manifest.as_ref() else {
                    manifest = Some(read_manifest_entry(e, body, file)?);
                    let m = manifest.as_ref().unwrap();
                    if m.name != expect.name || m.version != expect.version {
                        return Err(bad(format!("{}: holds {} {}, not {} {}", file.display(), m.name, m.version, expect.name, expect.version)));
                    }
                    return Ok(());
                };
                if e.path == MANIFEST { return Err(bad(format!("{}: two manifests", file.display()))); }
                let place = check_path(&m.name, &e.path, e.kind == Kind::Dir).map_err(bad)?;
                let conffile = m.conffiles.contains(&e.path);
                match place {
                    Place::Above => tx.ensure_dirs(&e.path, true, false).map_err(bad)?,
                    Place::Opt => {
                        let rest = e.path.strip_prefix(&format!("opt/{}", m.name)).unwrap().trim_start_matches('/');
                        if !exists(&tx.new_tree) {
                            fs::create_dir_all(tx.new_tree.parent().unwrap())?;
                            fs::create_dir(&tx.new_tree)?;
                        }
                        let dest = if rest.is_empty() { tx.new_tree.clone() } else {
                            tx.ensure_dirs_in(&tx.new_tree.clone(), rest).map_err(bad)?;
                            tx.new_tree.join(rest)
                        };
                        tx.put(e, body, &dest, false).map_err(|err| bad(format!("{}: {}", e.path, err)))?;
                    }
                    Place::Local | Place::Etc => {
                        // Nothing may go under a file or link of the same package.
                        if let Some(a) = e.path.match_indices('/').map(|(i, _)| &e.path[..i]).find(|a| leaves.contains(*a)) {
                            return Err(bad(format!("/{}: /{} is not a directory", e.path, a)));
                        }
                        if e.kind != Kind::Dir { leaves.insert(e.path.clone()); }
                        if let Some(o) = owners.get(e.path.as_str()) {
                            if !force { return Err(bad(format!("/{} belongs to {} (--force takes it over)", e.path, o))); }
                        }
                        let fin = tx.root.join(&e.path);
                        if e.kind == Kind::Dir {
                            tx.ensure_dirs(&e.path, true, true).map_err(bad)?;
                        } else {
                            tx.ensure_dirs(&e.path, false, true).map_err(bad)?;
                            match fs::symlink_metadata(&fin) {
                                Ok(md) if md.is_dir() => return Err(bad(format!("/{} is a directory", e.path))),
                                Ok(_) if !owners.contains_key(e.path.as_str()) && !prev_paths.contains(e.path.as_str()) && !conffile && !force =>
                                    return Err(bad(format!("/{} is already there, but not from kpkg (--force replaces it)", e.path))),
                                _ => {}
                            }
                            let tmp = PathBuf::from(format!("{}.kpkg-new", fin.display()));
                            let sum = tx.put(e, body, &tmp, conffile).map_err(|err| bad(format!("{}: {}", e.path, err)))?;
                            if conffile { tx.conf.insert(e.path.clone(), sum.unwrap()); }
                            tx.tmps.push((fin, tmp, e.path.clone()));
                        }
                    }
                }
                let kind = match &e.kind { Kind::Dir => "d", Kind::Symlink(_) => "l", _ => "f" };
                if place == Place::Opt || e.kind != Kind::Dir { tx.files.push(FileRec { path: e.path.clone(), kind: kind.into() }); }
                Ok(())
            }).map_err(|e| format!("{}: {}", file.display(), e))?;
            if manifest.is_none() { return Err(format!("{}: empty package", file.display())); }
            Ok(())
        })();
        if let Err(e) = r { tx.abort(); return Err(e); }

        // Commit: the tree, then the other files, then the record.
        let old_tree = self.p("opt").join(format!(".kpkg-old-{}", name));
        let _ = fs::remove_dir_all(&old_tree);
        if exists(&tx.new_tree) {
            if exists(&tree) { fs::rename(&tree, &old_tree).map_err(io_err(&tree))?; }
            fs::rename(&tx.new_tree, &tree).map_err(io_err(&tree))?;
        } else if exists(&tree) {
            fs::rename(&tree, &old_tree).map_err(io_err(&tree))?;
        }
        let prev_conf = prev.map(|p| p.conf.clone()).unwrap_or_default();
        for (fin, tmp, rel) in &tx.tmps {
            if let Some(new) = tx.conf.get(rel) {
                let cur = fs::read(fin).ok().map(|d| sha256_hex(&d));
                match cur {
                    None => fs::rename(tmp, fin).map_err(io_err(fin))?,
                    Some(c) if &c == new => { let _ = fs::remove_file(tmp); }
                    Some(c) if prev_conf.get(rel) == Some(&c) => fs::rename(tmp, fin).map_err(io_err(fin))?,
                    Some(_) => {
                        let side = PathBuf::from(format!("{}.kellos-new", fin.display()));
                        fs::rename(tmp, &side).map_err(io_err(&side))?;
                        self.notes.push(format!("kept your /{}; {}'s new version is beside it: /{}.kellos-new", rel, name, rel));
                    }
                }
            } else {
                fs::rename(tmp, fin).map_err(io_err(fin))?;
            }
        }
        let new_paths: BTreeSet<&str> = tx.files.iter().map(|f| f.path.as_str()).collect();
        if let Some(p) = prev {
            let gone: Vec<&FileRec> = p.files.iter().filter(|f| !new_paths.contains(f.path.as_str()) && !f.path.starts_with(&format!("opt/{}", name))).collect();
            self.remove_files(&name, &gone, &p.conf);
        }
        self.record(&Installed {
            manifest: expect.clone(),
            explicit: explicit || prev.is_some_and(|p| p.explicit),
            files: tx.files.clone(),
            conf: tx.conf.clone(),
        })?;
        let _ = fs::remove_dir_all(&old_tree);
        Ok(())
    }

    /// Delete files a package had (not /opt/<name>): an edited conffile is kept.
    fn remove_files(&mut self, name: &str, files: &[&FileRec], conf: &BTreeMap<String, String>) {
        for f in files.iter().filter(|f| f.kind != "d") {
            let p = self.p(&f.path);
            if let Some(shipped) = conf.get(&f.path) {
                if fs::read(&p).ok().is_some_and(|d| &sha256_hex(&d) != shipped) {
                    self.notes.push(format!("kept /{} ({}'s, edited)", f.path, name));
                    continue;
                }
            }
            if let Err(e) = fs::remove_file(&p) {
                if e.kind() != io::ErrorKind::NotFound { self.notes.push(format!("could not remove /{}: {}", f.path, e)); }
            }
        }
        // Directories kpkg made, deepest first, if nothing else is in them.
        let mut dirs: Vec<&&FileRec> = files.iter().filter(|f| f.kind == "d").collect();
        dirs.sort_by(|a, b| b.path.len().cmp(&a.path.len()));
        for d in dirs { let _ = fs::remove_dir(self.p(&d.path)); }
    }

    // ---- remove ------------------------------------------------------------------

    fn remove(&mut self, names: &[String]) -> Res<()> {
        let _lock = self.lock()?;
        let installed = self.installed()?;
        for n in names {
            if !installed.contains_key(n) { return Err(format!("{} is not installed", n)); }
            let users: Vec<&str> = installed.values()
                .filter(|i| !names.contains(&i.manifest.name) && i.manifest.depends.iter().any(|d| &d.name == n))
                .map(|i| i.manifest.name.as_str()).collect();
            if !users.is_empty() && !self.force { return Err(format!("{} needs {} (--force removes it anyway)", users.join(", "), n)); }
        }
        for n in names {
            let i = &installed[n];
            let tree = self.p("opt").join(n);
            if i.files.iter().any(|f| f.path.starts_with(&format!("opt/{}", n))) && exists(&tree) {
                let old = self.p("opt").join(format!(".kpkg-old-{}", n));
                let _ = fs::remove_dir_all(&old);
                fs::rename(&tree, &old).map_err(io_err(&tree))?;
                fs::remove_dir_all(&old).map_err(io_err(&old))?;
            }
            let files: Vec<&FileRec> = i.files.iter().filter(|f| !f.path.starts_with(&format!("opt/{}", n))).collect();
            self.remove_files(n, &files, &i.conf);
            let rec = self.p("var/lib/kpkg/installed").join(format!("{}.json", n));
            fs::remove_file(&rec).map_err(io_err(&rec))?;
            println!("removed {} {}", n, i.manifest.version);
        }
        self.finish()
    }

    /// After a change: the dynamic linker's cache, the disk, and what to tell the user.
    fn finish(&mut self) -> Res<()> {
        let conf = self.p("etc/ld.so.conf");
        let text = fs::read_to_string(&conf).unwrap_or_default();
        if !text.lines().any(|l| l.trim() == "include /etc/ld.so.conf.d/*.conf") {
            let mut t = text.clone();
            if !t.is_empty() && !t.ends_with('\n') { t.push('\n'); }
            t.push_str("include /etc/ld.so.conf.d/*.conf\n");
            write_atomic(&conf, t.as_bytes())?;
        }
        let ldconfig = ["/sbin/ldconfig", "/usr/sbin/ldconfig"].into_iter().find(|p| Path::new(p).exists());
        match ldconfig {
            Some(l) => {
                let mut c = Command::new(l);
                if !self.on_kellos() { c.arg("-r").arg(&self.root); }
                match c.status() {
                    Ok(s) if s.success() => {}
                    Ok(s) => self.notes.push(format!("ldconfig failed ({})", s)),
                    Err(e) => self.notes.push(format!("ldconfig: {}", e)),
                }
            }
            None => self.notes.push("no ldconfig: /etc/ld.so.cache not updated".into()),
        }
        unsafe { sync() };
        for n in self.notes.drain(..) { println!("note: {}", n); }
        Ok(())
    }

    // ---- queries -----------------------------------------------------------------

    fn newest(avail: &[(String, IndexEntry)]) -> BTreeMap<String, &IndexEntry> {
        let mut m: BTreeMap<String, &IndexEntry> = BTreeMap::new();
        for (_, e) in avail {
            let n = &e.manifest.name;
            if m.get(n).is_none_or(|o| version_cmp(&e.manifest.version, &o.manifest.version) == Ordering::Greater) { m.insert(n.clone(), e); }
        }
        m
    }

    fn list(&self, all: bool) -> Res<()> {
        let installed = self.installed()?;
        if !all {
            for i in installed.values() { println!("{:<20} {:<24} {}", i.manifest.name, i.manifest.version, i.manifest.summary); }
            return Ok(());
        }
        let avail = self.available()?;
        for (n, e) in Self::newest(&avail) {
            let mark = match installed.get(&n) {
                Some(i) if i.manifest.version == e.manifest.version => "[installed]".to_string(),
                Some(i) => format!("[installed {}]", i.manifest.version),
                None => String::new(),
            };
            println!("{:<20} {:<24} {} {}", n, e.manifest.version, e.manifest.summary, mark);
        }
        Ok(())
    }

    fn search(&self, text: &str) -> Res<()> {
        let t = text.to_lowercase();
        let avail = self.available()?;
        let installed = self.installed()?;
        for (n, e) in Self::newest(&avail) {
            if n.contains(&t) || e.manifest.summary.to_lowercase().contains(&t) {
                println!("{:<20} {:<24} {}{}", n, e.manifest.version, e.manifest.summary, if installed.contains_key(&n) { " [installed]" } else { "" });
            }
        }
        Ok(())
    }

    fn info(&self, name: &str) -> Res<()> {
        let installed = self.installed()?;
        let avail = self.available().unwrap_or_default();
        let newest = Self::newest(&avail);
        let (m, e) = match (installed.get(name), newest.get(name)) {
            (None, None) => return Err(format!("no package named {}", name)),
            (i, e) => (i.map(|i| &i.manifest).unwrap_or_else(|| &e.unwrap().manifest), e),
        };
        println!("name:      {}", m.name);
        println!("summary:   {}", m.summary);
        if let Some(i) = installed.get(name) { println!("installed: {}{}", i.manifest.version, if i.explicit { "" } else { " (needed by another package)" }); }
        if let Some(e) = e { println!("available: {} ({}, {} installed)", e.manifest.version, size(e.size), size(e.installed_size)); }
        if !m.depends.is_empty() {
            let d: Vec<String> = m.depends.iter().map(|d| match &d.min { Some(v) => format!("{} (>= {})", d.name, v), None => d.name.clone() }).collect();
            println!("depends:   {}", d.join(", "));
        }
        if !m.runtime.is_empty() { println!("runtime:   {}", m.runtime); }
        Ok(())
    }

    fn files(&self, name: &str) -> Res<()> {
        let installed = self.installed()?;
        let i = installed.get(name).ok_or_else(|| format!("{} is not installed", name))?;
        for f in &i.files { println!("/{}", f.path); }
        Ok(())
    }

    fn clean(&self) -> Res<()> {
        let _lock = self.lock()?;
        let mut n = 0;
        for p in self.dir_files("var/cache/kpkg", &["kpkg", "part"]) { if fs::remove_file(&p).is_ok() { n += 1; } }
        println!("deleted {} files", n);
        Ok(())
    }
}

fn bad(msg: impl Into<String>) -> io::Error { io::Error::other(msg.into()) }

fn is_file_arg(a: &str) -> bool { a.ends_with(".kpkg") || a.contains('/') }

fn fetch_index(client: &http::Client, url: &str, keys: &[String]) -> Res<Index> {
    let get = |name: &str, limit: u64| -> Res<Vec<u8>> {
        let mut r = client.get(&format!("{}{}", url, name))?;
        let mut v = Vec::new();
        (&mut r).take(limit + 1).read_to_end(&mut v).map_err(|e| format!("{}{}: {}", url, name, e))?;
        if v.len() as u64 > limit { return Err(format!("{}{}: too big", url, name)); }
        if let Some(n) = r.len { if n != v.len() as u64 { return Err(format!("{}{}: cut short", url, name)); } }
        Ok(v)
    };
    let data = get("index.json", 64 << 20)?;
    let sig = String::from_utf8(get("index.json.sig", 4096)?).unwrap_or_default();
    if !keys.iter().any(|k| sign::verify(k.trim(), &data, sig.trim())) {
        return Err(format!("{}: the list's signature matches none of the keys in /etc/kpkg/keys", url));
    }
    let index: Index = serde_json::from_slice(&data).map_err(|e| format!("{}index.json: {}", url, e))?;
    if index.format != INDEX_FORMAT { return Err(format!("{}: list format {} (this kpkg knows {})", url, index.format, INDEX_FORMAT)); }
    for e in &index.packages {
        e.manifest.check().map_err(|err| format!("{}: {}", url, err))?;
        if e.file.contains("..") || e.file.starts_with('/') || e.file.contains("://") { return Err(format!("{}: bad file name {:?}", url, e.file)); }
    }
    Ok(index)
}

fn read_manifest_entry(e: &Entry, body: &mut dyn Read, file: &Path) -> io::Result<Manifest> {
    if e.path != MANIFEST || e.kind != Kind::File {
        return Err(bad(format!("{}: not a Kellos package (it doesn't start with {})", file.display(), MANIFEST)));
    }
    let mut v = Vec::new();
    body.take(1 << 20).read_to_end(&mut v)?;
    let m: Manifest = serde_json::from_slice(&v).map_err(|err| bad(format!("{}: {}: {}", file.display(), MANIFEST, err)))?;
    m.check().map_err(bad)?;
    Ok(m)
}

fn read_manifest(file: &Path) -> Res<Manifest> {
    let f = fs::File::open(file).map_err(io_err(file))?;
    let mut out = None;
    let r = archive::walk(Zstd::new(BufReader::new(f)), |e, body| {
        out = Some(read_manifest_entry(e, body, file)?);
        Err(io::Error::new(io::ErrorKind::Interrupted, "done"))
    });
    match (out, r) {
        (Some(m), _) => Ok(m),
        (None, Err(e)) => Err(format!("{}: {}", file.display(), e)),
        (None, Ok(())) => Err(format!("{}: empty package", file.display())),
    }
}

enum Source<'a> {
    Repo(String, &'a IndexEntry),
    Local(PathBuf, Manifest),
}

impl Source<'_> {
    fn manifest(&self) -> &Manifest { match self { Source::Repo(_, e) => &e.manifest, Source::Local(_, m) => m } }
}

struct Resolver<'a> {
    avail: &'a [(String, IndexEntry)],
    installed: &'a BTreeMap<String, Installed>,
    locals: &'a HashMap<String, (PathBuf, Manifest)>,
    out: Vec<Source<'a>>,
    done: BTreeSet<String>,
    stack: Vec<String>,
}

impl<'a> Resolver<'a> {
    /// Plan `name` (newest, when `newest`; else only if missing or older than `min`),
    /// after what it needs.
    fn visit(&mut self, name: &str, min: Option<&str>, newest: bool) -> Res<()> {
        if self.done.contains(name) { return Ok(()); }
        if self.stack.iter().any(|s| s == name) { return Err(format!("dependency loop: {} -> {}", self.stack.join(" -> "), name)); }
        let inst = self.installed.get(name);
        let ok = |v: &str| min.is_none_or(|m| version_cmp(v, m) != Ordering::Less);
        if !newest {
            if let Some(i) = inst { if ok(&i.manifest.version) { self.done.insert(name.into()); return Ok(()); } }
        }
        let src = if let Some((p, m)) = self.locals.get(name) { Source::Local(p.clone(), m.clone()) } else {
            let best = self.avail.iter().filter(|(_, e)| e.manifest.name == name)
                .max_by(|a, b| version_cmp(&a.1.manifest.version, &b.1.manifest.version))
                .ok_or_else(|| format!("no package named {}{}", name, if self.stack.is_empty() { String::new() } else { format!(" (needed by {})", self.stack.last().unwrap()) }))?;
            Source::Repo(best.0.clone(), &best.1)
        };
        let m = src.manifest().clone();
        if !ok(&m.version) {
            return Err(format!("{} needs {} >= {}, the newest is {}", self.stack.last().map_or("?", |s| s), name, min.unwrap(), m.version));
        }
        if let Some(i) = inst {
            if matches!(src, Source::Repo(..)) && version_cmp(&i.manifest.version, &m.version) != Ordering::Less {
                self.done.insert(name.into());
                return Ok(());
            }
        }
        self.stack.push(name.into());
        for d in &m.depends { self.visit(&d.name, d.min.as_deref(), false)?; }
        self.stack.pop();
        self.done.insert(name.into());
        self.out.push(src);
        Ok(())
    }
}

/// What one install wrote so far, so it can be undone before it is committed.
struct Tx {
    name: String,
    root: PathBuf,
    new_tree: PathBuf,
    tmps: Vec<(PathBuf, PathBuf, String)>,
    files: Vec<FileRec>,
    conf: BTreeMap<String, String>,
    /// Archive path -> where it was written (for hard links).
    staged: HashMap<String, PathBuf>,
}

impl Tx {
    fn abort(&mut self) {
        let _ = fs::remove_dir_all(&self.new_tree);
        for (_, tmp, _) in &self.tmps { let _ = fs::remove_file(tmp); }
    }

    /// Make the directories above `rel` (and `rel` itself when `whole`), refusing to go
    /// through a symbolic link; record those it makes when `own` (and they are where a
    /// package may own directories).
    fn ensure_dirs(&mut self, rel: &str, whole: bool, own: bool) -> Result<(), String> {
        let parts: Vec<&str> = rel.split('/').collect();
        let upto = if whole { parts.len() } else { parts.len() - 1 };
        let mut cur = self.root.clone();
        for i in 0..upto {
            cur.push(parts[i]);
            let sub = parts[..=i].join("/");
            match fs::symlink_metadata(&cur) {
                Ok(md) if md.is_dir() => {}
                // Kellos's own links (/lib64, ...) are above anything a package may use.
                Ok(md) if md.file_type().is_symlink() => return Err(format!("/{} is a symbolic link", sub)),
                Ok(_) => return Err(format!("/{} is not a directory", sub)),
                Err(_) => {
                    fs::create_dir(&cur).map_err(|e| format!("/{}: {}", sub, e))?;
                    let _ = fs::set_permissions(&cur, fs::Permissions::from_mode(0o755));
                    if own && (matches!(check_path(&self.name, &sub, true), Ok(Place::Local | Place::Etc)) || sub == format!("etc/{}", self.name)) {
                        self.files.push(FileRec { path: sub, kind: "d".into() });
                    }
                }
            }
        }
        Ok(())
    }

    /// The directories above `rest` inside the new /opt tree.
    fn ensure_dirs_in(&mut self, base: &Path, rest: &str) -> Result<(), String> {
        let parts: Vec<&str> = rest.split('/').collect();
        let mut cur = base.to_path_buf();
        for p in &parts[..parts.len() - 1] {
            cur.push(p);
            match fs::symlink_metadata(&cur) {
                Ok(md) if md.is_dir() => {}
                Ok(_) => return Err(format!("{}: something other than a directory is above {}", cur.display(), rest)),
                Err(_) => fs::create_dir(&cur).map_err(|e| format!("{}: {}", cur.display(), e))?,
            }
        }
        Ok(())
    }

    /// Write one entry at `dest`; the SHA-256 of a file when `hash`.
    fn put(&mut self, e: &Entry, body: &mut dyn Read, dest: &Path, hash: bool) -> io::Result<Option<String>> {
        let mode = fs::Permissions::from_mode(e.mode & 0o777); // never setuid/setgid
        match &e.kind {
            Kind::Dir => {
                if !exists(dest) { fs::create_dir(dest)?; }
                fs::set_permissions(dest, mode)?;
                Ok(None)
            }
            Kind::Symlink(t) => {
                if exists(dest) { fs::remove_file(dest)?; }
                symlink(t, dest)?;
                Ok(None)
            }
            Kind::Hardlink(t) => {
                let src = self.staged.get(t).cloned().ok_or_else(|| bad(format!("hard link to {}, which isn't earlier in the package", t)))?;
                if exists(dest) { fs::remove_file(dest)?; }
                if fs::hard_link(&src, dest).is_err() { fs::copy(&src, dest)?; }
                self.staged.insert(e.path.clone(), dest.to_path_buf());
                Ok(if hash { Some(sha256_hex(&fs::read(dest)?)) } else { None })
            }
            Kind::File => {
                if exists(dest) { fs::remove_file(dest)?; }
                let mut f = fs::OpenOptions::new().write(true).create_new(true).open(dest)?;
                let mut h = sha2::Sha256::new();
                let mut buf = vec![0u8; 1 << 16];
                let mut n = 0u64;
                loop {
                    let k = body.read(&mut buf)?;
                    if k == 0 { break; }
                    if hash { h.update(&buf[..k]); }
                    f.write_all(&buf[..k])?;
                    n += k as u64;
                }
                if n != e.size { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "package cut short")); }
                f.set_permissions(mode)?;
                self.staged.insert(e.path.clone(), dest.to_path_buf());
                Ok(if hash { Some(kpkg::hex(&h.finalize())) } else { None })
            }
        }
    }
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut force = false;
    let mut root = std::env::var("KPKG_ROOT").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/".into());
    let mut all = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--force" | "-f" => { force = true; args.remove(i); }
            "-a" | "--all" => { all = true; args.remove(i); }
            "--root" if i + 1 < args.len() => { root = args.remove(i + 1); args.remove(i); }
            "-h" | "--help" => { print!("{}", USAGE); return ExitCode::SUCCESS; }
            _ => i += 1,
        }
    }
    if args.is_empty() { eprint!("{}", USAGE); return ExitCode::from(2); }
    let cmd = args.remove(0);
    let mut c = Ctx { root: PathBuf::from(root), force, notes: Vec::new() };
    let need = |n: usize| -> Res<()> { if args.len() < n { Err(format!("kpkg {}: what? (kpkg --help)", cmd)) } else { Ok(()) } };
    let r = match cmd.as_str() {
        "update" => c.lock().and_then(|_l| c.update()),
        "install" => need(1).and_then(|_| c.install(&args, false)),
        "upgrade" => c.install(&[], true),
        "remove" => need(1).and_then(|_| c.remove(&args)),
        "list" => c.list(all),
        "search" => need(1).and_then(|_| c.search(&args[0])),
        "info" => need(1).and_then(|_| c.info(&args[0])),
        "files" => need(1).and_then(|_| c.files(&args[0])),
        "clean" => c.clean(),
        _ => { eprint!("kpkg: no command {:?}\n{}", cmd, USAGE); return ExitCode::from(2); }
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            for n in c.notes.drain(..) { println!("note: {}", n); }
            eprintln!("kpkg: {}", e);
            ExitCode::FAILURE
        }
    }
}
