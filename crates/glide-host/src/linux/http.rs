//! A small blocking HTTP/1.1 client for updates: GET over http or https
//! (rustls, the system's certificates), following redirects.

use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

struct Url {
    tls: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse(url: &str) -> Result<Url> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("not an http(s) URL: {url}");
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let default = if tls { 443 } else { 80 };
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, after) = v6.split_once(']').ok_or_else(|| anyhow!("bad address in {url}"))?;
        (h.to_string(), after.strip_prefix(':').map(str::parse).transpose().context("port")?.unwrap_or(default))
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().context("port")?),
            None => (authority.to_string(), default),
        }
    };
    Ok(Url { tls, host, port, path: path.to_string() })
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            for cert in rustls_native_certs::load_native_certs().certs {
                let _ = roots.add(cert);
            }
            if roots.is_empty() {
                return Err("no trusted certificates on this system".into());
            }
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map(|b| Arc::new(b.with_root_certificates(roots).with_no_client_auth()))
                .map_err(|e| e.to_string())
        })
        .clone()
        .map_err(|e| anyhow!(e))
}

/// The body of `url`, at most `max` bytes.
pub fn get(url: &str, max: usize) -> Result<Vec<u8>> {
    let mut url = url.to_string();
    for _ in 0..5 {
        match get_once(&url, max)? {
            Reply::Body(b) => return Ok(b),
            Reply::Redirect(to) => {
                url = if to.starts_with("http://") || to.starts_with("https://") {
                    to
                } else {
                    let u = parse(&url)?;
                    format!("{}://{}:{}{}", if u.tls { "https" } else { "http" }, u.host, u.port, if to.starts_with('/') { to } else { format!("/{to}") })
                };
            }
        }
    }
    bail!("too many redirects")
}

enum Reply {
    Body(Vec<u8>),
    Redirect(String),
}

fn get_once(url: &str, max: usize) -> Result<Reply> {
    let u = parse(url)?;
    let addr = (u.host.as_str(), u.port).to_socket_addrs()?.next().ok_or_else(|| anyhow!("{} has no address", u.host))?;
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(15)).with_context(|| format!("connecting to {}", u.host))?;
    tcp.set_read_timeout(Some(Duration::from_secs(60)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(30)))?;
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: Glide/{}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
        u.path,
        u.host,
        glide_core::VERSION
    );
    let raw = if u.tls {
        let name = rustls::pki_types::ServerName::try_from(u.host.clone())?;
        let conn = rustls::ClientConnection::new(tls_config()?, name)?;
        let mut s = rustls::StreamOwned::new(conn, tcp);
        s.write_all(request.as_bytes())?;
        read_all(&mut s, max)?
    } else {
        let mut s = tcp;
        s.write_all(request.as_bytes())?;
        read_all(&mut s, max)?
    };
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| anyhow!("bad HTTP response"))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut body = raw[split + 4..].to_vec();
    let mut lines = head.lines();
    let status: u16 = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).ok_or_else(|| anyhow!("bad HTTP status"))?;
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let header = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    if (300..400).contains(&status) {
        if let Some(loc) = header("location") {
            return Ok(Reply::Redirect(loc.to_string()));
        }
    }
    if !(200..300).contains(&status) {
        bail!("HTTP {status} from {}", u.host);
    }
    if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        body = dechunk(&body)?;
    } else if let Some(len) = header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        if body.len() < len {
            bail!("the download stopped early");
        }
        body.truncate(len);
    }
    Ok(Reply::Body(body))
}

fn read_all(r: &mut impl Read, max: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len() + n > max + 64 * 1024 {
                    bail!("too big");
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // Servers that close without TLS's goodbye.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(out),
            Err(e) => return Err(e.into()),
        }
    }
}

fn dechunk(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = data.windows(2).position(|w| w == b"\r\n").ok_or_else(|| anyhow!("bad chunk"))?;
        let size_text = String::from_utf8_lossy(&data[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16).context("bad chunk size")?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if data.len() < size + 2 {
            bail!("the download stopped early");
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let u = parse("https://relay.example.invalid/update/linux-x86_64.json").unwrap();
        assert!(u.tls);
        assert_eq!((u.host.as_str(), u.port, u.path.as_str()), ("relay.example.invalid", 443, "/update/linux-x86_64.json"));
        let u = parse("http://127.0.0.1:8793").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.path.as_str(), u.tls), ("127.0.0.1", 8793, "/", false));
        assert!(parse("ftp://x").is_err());
    }

    #[test]
    fn chunks() {
        assert_eq!(dechunk(b"5\r\nhello\r\n1;x=y\r\n!\r\n0\r\n\r\n").unwrap(), b"hello!");
    }

    #[test]
    fn local_server() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for (i, conn) in listener.incoming().take(2).enumerate() {
                let mut c = conn.unwrap();
                let mut buf = [0u8; 1024];
                let _ = c.read(&mut buf);
                let reply: &[u8] = if i == 0 {
                    b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\n\r\n"
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello"
                };
                c.write_all(reply).unwrap();
            }
        });
        assert_eq!(get(&format!("http://127.0.0.1:{port}/start"), 1024).unwrap(), b"hello");
    }
}
