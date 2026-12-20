//! A small HTTP/1.1 client for GET, over TCP or TLS (rustls), following redirects.
//! Integrity comes from the signed index and the packages' SHA-256 sums, not from the
//! transport, so plain http:// repositories are allowed too.
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

pub struct Client {
    tls: Arc<rustls::ClientConfig>,
}

pub struct Response {
    /// Content-Length, when the server sent one.
    pub len: Option<u64>,
    body: Box<dyn Read>,
}

impl Read for Response {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { self.body.read(buf) }
}

struct Url { tls: bool, host: String, port: u16, path: String }

fn parse(url: &str) -> Result<Url, String> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") { (true, r) }
        else if let Some(r) = url.strip_prefix("http://") { (false, r) }
        else { return Err(format!("{}: only http:// and https:// URLs", url)); };
    let (hostport, path) = match rest.find('/') { Some(i) => (&rest[..i], &rest[i..]), None => (rest, "/") };
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let end = v6.find(']').ok_or_else(|| format!("{}: bad address", url))?;
        let port = v6[end + 1..].strip_prefix(':');
        (v6[..end].to_string(), port)
    } else {
        match hostport.rsplit_once(':') { Some((h, p)) => (h.to_string(), Some(p)), None => (hostport.to_string(), None) }
    };
    let port = match port { Some(p) => p.parse().map_err(|_| format!("{}: bad port", url))?, None => if tls { 443 } else { 80 } };
    if host.is_empty() { return Err(format!("{}: no host", url)); }
    Ok(Url { tls, host, port, path: path.to_string() })
}

/// TLS servers that close without close_notify (many do once Content-Length is sent)
/// end the body like a TCP close.
struct EofOk<R>(R);
impl<R: Read> Read for EofOk<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
            r => r,
        }
    }
}

struct Chunked<R> { r: R, left: u64, done: bool }
impl<R: BufRead> Read for Chunked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() { return Ok(0); }
        if self.left == 0 {
            let mut line = String::new();
            self.r.read_line(&mut line)?;
            let n = line.trim().split(';').next().unwrap_or("");
            self.left = u64::from_str_radix(n.trim(), 16).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "http: bad chunk size"))?;
            if self.left == 0 {
                loop {
                    line.clear();
                    if self.r.read_line(&mut line)? == 0 || line.trim().is_empty() { break; }
                }
                self.done = true;
                return Ok(0);
            }
        }
        let want = buf.len().min(self.left.min(usize::MAX as u64) as usize);
        let n = self.r.read(&mut buf[..want])?;
        if n == 0 { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "http: body cut short")); }
        self.left -= n as u64;
        if self.left == 0 { let mut crlf = String::new(); self.r.read_line(&mut crlf)?; }
        Ok(n)
    }
}

impl Client {
    /// `extra_ca` are PEM files of certificate authorities to trust besides the
    /// built-in ones (Mozilla's, from webpki-roots).
    pub fn new(extra_ca: &[std::path::PathBuf]) -> Result<Client, String> {
        use rustls_pki_types::{pem::PemObject, CertificateDer};
        let mut roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        for p in extra_ca {
            for c in CertificateDer::pem_file_iter(p).map_err(|e| format!("{}: {}", p.display(), e))? {
                let c = c.map_err(|e| format!("{}: {}", p.display(), e))?;
                roots.add(c).map_err(|e| format!("{}: {}", p.display(), e))?;
            }
        }
        #[allow(deprecated)] // the post-quantum key exchange is aws-lc-rs's; ring's is enough here
        let provider = rustls::crypto::ring::default_provider();
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions().map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Client { tls: Arc::new(cfg) })
    }

    pub fn get(&self, url: &str) -> Result<Response, String> {
        let mut url = url.to_string();
        for _ in 0..6 {
            match self.get_once(&url)? {
                Ok(r) => return Ok(r),
                Err(loc) => {
                    url = if loc.starts_with("http://") || loc.starts_with("https://") { loc } else {
                        let u = parse(&url)?;
                        let base = format!("{}://{}:{}", if u.tls { "https" } else { "http" }, if u.host.contains(':') { format!("[{}]", u.host) } else { u.host.clone() }, u.port);
                        if loc.starts_with('/') { format!("{}{}", base, loc) } else {
                            let dir = &u.path[..u.path.rfind('/').map_or(0, |i| i + 1)];
                            format!("{}{}{}", base, dir, loc)
                        }
                    };
                }
            }
        }
        Err(format!("{}: too many redirects", url))
    }

    /// The response, or Err(location) for a redirect.
    fn get_once(&self, url: &str) -> Result<Result<Response, String>, String> {
        let u = parse(url)?;
        let err = |e: io::Error| format!("{}: {}", url, e);
        let tcp = TcpStream::connect((u.host.as_str(), u.port)).map_err(err)?;
        tcp.set_read_timeout(Some(Duration::from_secs(60))).ok();
        tcp.set_write_timeout(Some(Duration::from_secs(60))).ok();
        let mut stream: Box<dyn ReadWrite> = if u.tls {
            let name = rustls_pki_types::ServerName::try_from(u.host.clone()).map_err(|e| format!("{}: {}", url, e))?;
            let conn = rustls::ClientConnection::new(self.tls.clone(), name).map_err(|e| format!("{}: {}", url, e))?;
            Box::new(rustls::StreamOwned::new(conn, tcp))
        } else {
            Box::new(tcp)
        };
        let host = if u.host.contains(':') { format!("[{}]", u.host) } else { u.host.clone() };
        let host = if u.port == if u.tls { 443 } else { 80 } { host } else { format!("{}:{}", host, u.port) };
        let req = format!("GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: kpkg/{}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
                          u.path, host, env!("CARGO_PKG_VERSION"));
        stream.write_all(req.as_bytes()).map_err(err)?;
        stream.flush().map_err(err)?;
        let mut r = BufReader::new(EofOk(stream));
        let mut line = String::new();
        r.read_line(&mut line).map_err(err)?;
        let status: u16 = line.split_whitespace().nth(1).and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("{}: not an HTTP response ({:?})", url, line.trim()))?;
        let (mut len, mut chunked, mut location) = (None, false, None);
        loop {
            line.clear();
            if r.read_line(&mut line).map_err(err)? == 0 { return Err(format!("{}: connection closed in the headers", url)); }
            let l = line.trim_end();
            if l.is_empty() { break; }
            let Some((k, v)) = l.split_once(':') else { continue };
            let v = v.trim();
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => len = v.parse().ok(),
                "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
                "location" => location = Some(v.to_string()),
                _ => {}
            }
        }
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            return Ok(Err(location.ok_or_else(|| format!("{}: redirect without a location", url))?));
        }
        if status != 200 { return Err(format!("{}: HTTP {}", url, status)); }
        let body: Box<dyn Read> = if chunked { Box::new(Chunked { r, left: 0, done: false }) }
            else if let Some(n) = len { Box::new(r.take(n)) } else { Box::new(r) };
        Ok(Ok(Response { len: if chunked { None } else { len }, body }))
    }
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

#[cfg(test)]
mod tests {
    #[test]
    fn urls() {
        let u = super::parse("https://kellos.org/pkg/index.json").unwrap();
        assert!(u.tls && u.host == "kellos.org" && u.port == 443 && u.path == "/pkg/index.json");
        let u = super::parse("http://10.0.2.100:8080").unwrap();
        assert!(!u.tls && u.host == "10.0.2.100" && u.port == 8080 && u.path == "/");
        let u = super::parse("http://[fec0::2]:81/a").unwrap();
        assert!(u.host == "fec0::2" && u.port == 81 && u.path == "/a");
        assert!(super::parse("ftp://x/").is_err());
    }
}
