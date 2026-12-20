//! Reading packages: zstd (ruzstd, every frame of the file) around tar (ustar, with
//! GNU long names and pax `path`/`linkpath`/`size` records, as GNU tar writes them).
use std::io::{self, Read};

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    File,
    Dir,
    Symlink(String),
    /// A hard link to an earlier entry of the archive (its path).
    Hardlink(String),
}

#[derive(Debug, Clone)]
pub struct Entry {
    /// Relative path, without a leading `./` or a trailing `/`.
    pub path: String,
    pub kind: Kind,
    pub mode: u32,
    pub size: u64,
}

/// zstd decompression of a whole stream, which may hold several frames.
pub struct Zstd<R: Read> {
    dec: Option<ruzstd::decoding::StreamingDecoder<io::BufReader<R>, ruzstd::decoding::FrameDecoder>>,
    inner: Option<io::BufReader<R>>,
}

impl<R: Read> Zstd<R> {
    pub fn new(r: R) -> Self { Zstd { dec: None, inner: Some(io::BufReader::new(r)) } }
}

impl<R: Read> Read for Zstd<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(d) = self.dec.as_mut() {
                let n = d.read(buf)?;
                if n > 0 || buf.is_empty() { return Ok(n); }
                self.inner = Some(self.dec.take().unwrap().into_inner());
            }
            // Another frame, or the end.
            let inner = self.inner.as_mut().unwrap();
            if io::BufRead::fill_buf(inner)?.is_empty() { return Ok(0); }
            let r = self.inner.take().unwrap();
            self.dec = Some(ruzstd::decoding::StreamingDecoder::new(r)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("zstd: {}", e)))?);
        }
    }
}

fn bad(msg: impl Into<String>) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, msg.into()) }

fn octal(f: &[u8]) -> io::Result<u64> {
    if f.first().is_some_and(|b| b & 0x80 != 0) {
        // GNU base-256, for sizes over 8 GiB.
        let mut v: u64 = (f[0] & 0x7f) as u64;
        for &b in &f[1..] { v = v.checked_mul(256).ok_or_else(|| bad("tar: number too big"))? | b as u64; }
        return Ok(v);
    }
    let s: Vec<u8> = f.iter().copied().take_while(|&b| b != 0).filter(|&b| b != b' ').collect();
    if s.is_empty() { return Ok(0); }
    u64::from_str_radix(std::str::from_utf8(&s).map_err(|_| bad("tar: bad number"))?, 8).map_err(|_| bad("tar: bad number"))
}

fn cstr(f: &[u8]) -> io::Result<String> {
    let n = f.iter().position(|&b| b == 0).unwrap_or(f.len());
    String::from_utf8(f[..n].to_vec()).map_err(|_| bad("tar: a name that isn't UTF-8"))
}

fn read_all_limited(r: &mut impl Read, size: u64, limit: u64) -> io::Result<Vec<u8>> {
    if size > limit { return Err(bad("tar: header record too long")); }
    let mut v = vec![0u8; size as usize];
    r.read_exact(&mut v)?;
    skip(r, pad(size))?;
    Ok(v)
}

fn pad(size: u64) -> u64 { (512 - size % 512) % 512 }

fn skip(r: &mut impl Read, n: u64) -> io::Result<()> {
    let got = io::copy(&mut r.take(n), &mut io::sink())?;
    if got != n { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "tar: archive cut short")); }
    Ok(())
}

fn clean(p: &str) -> String {
    let p = p.strip_prefix("./").unwrap_or(p);
    p.trim_end_matches('/').to_string()
}

/// Call `f` with every entry of the tar stream `r` and a reader of its contents (for
/// files; `f` may read all, part or none of it).
pub fn walk<R: Read>(mut r: R, mut f: impl FnMut(&Entry, &mut dyn Read) -> io::Result<()>) -> io::Result<()> {
    let mut long_name: Option<String> = None;
    let mut long_link: Option<String> = None;
    let mut pax_path: Option<String> = None;
    let mut pax_link: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    loop {
        let mut h = [0u8; 512];
        if let Err(e) = r.read_exact(&mut h) {
            return Err(if e.kind() == io::ErrorKind::UnexpectedEof { bad("tar: archive cut short (no end marker)") } else { e });
        }
        if h.iter().all(|&b| b == 0) { return Ok(()); }
        let sum: u64 = h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { b' ' as u64 } else { b as u64 }).sum();
        if octal(&h[148..156])? != sum { return Err(bad("tar: header checksum wrong")); }
        let typ = h[156];
        let mut size = octal(&h[124..136])?;
        match typ {
            b'L' => { long_name = Some(cstr(&read_all_limited(&mut r, size, 1 << 16)?)?); continue; }
            b'K' => { long_link = Some(cstr(&read_all_limited(&mut r, size, 1 << 16)?)?); continue; }
            b'x' => {
                let data = read_all_limited(&mut r, size, 1 << 20)?;
                let mut rest = &data[..];
                while !rest.is_empty() {
                    let sp = rest.iter().position(|&b| b == b' ').ok_or_else(|| bad("tar: bad pax record"))?;
                    let len: usize = std::str::from_utf8(&rest[..sp]).ok().and_then(|s| s.parse().ok()).ok_or_else(|| bad("tar: bad pax record"))?;
                    if len <= sp + 1 || len > rest.len() { return Err(bad("tar: bad pax record")); }
                    let rec = &rest[sp + 1..len - 1];
                    let eq = rec.iter().position(|&b| b == b'=').ok_or_else(|| bad("tar: bad pax record"))?;
                    let val = String::from_utf8(rec[eq + 1..].to_vec()).map_err(|_| bad("tar: pax value isn't UTF-8"))?;
                    match &rec[..eq] {
                        b"path" => pax_path = Some(val),
                        b"linkpath" => pax_link = Some(val),
                        b"size" => pax_size = Some(val.parse().map_err(|_| bad("tar: bad pax size"))?),
                        _ => {}
                    }
                    rest = &rest[len..];
                }
                continue;
            }
            b'g' => { skip(&mut r, size + pad(size))?; continue; }
            _ => {}
        }
        if let Some(s) = pax_size.take() { size = s; }
        let mut path = cstr(&h[0..100])?;
        // POSIX ustar ("ustar\0") has a name prefix; GNU's ("ustar  ") uses those bytes
        // for other things.
        if &h[257..263] == b"ustar\0" {
            let prefix = cstr(&h[345..500])?;
            if !prefix.is_empty() { path = format!("{}/{}", prefix, path); }
        }
        if let Some(p) = long_name.take() { path = p; }
        if let Some(p) = pax_path.take() { path = p; }
        let mut link = cstr(&h[157..257])?;
        if let Some(l) = long_link.take() { link = l; }
        if let Some(l) = pax_link.take() { link = l; }
        let kind = match typ {
            b'0' | 0 | b'7' => Kind::File,
            b'5' => Kind::Dir,
            b'2' => Kind::Symlink(link),
            b'1' => Kind::Hardlink(clean(&link)),
            t => return Err(bad(format!("tar: {:?} is of a kind packages can't hold ({:?})", path, t as char))),
        };
        if kind != Kind::File { size = 0; }
        let e = Entry { path: clean(&path), kind, mode: octal(&h[100..108])? as u32 & 0o7777, size };
        let mut body = (&mut r).take(size);
        f(&e, &mut body)?;
        let left = body.limit();
        skip(&mut r, left + pad(size))?;
    }
}
