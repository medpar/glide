//! A small WebDAV server on 127.0.0.1 that shows the Mac's shared folders,
//! for Windows' WebDAV redirector (a drive letter) and Office. Every request
//! becomes `DriveOp`s answered by the Mac.

use super::DriveClient;
use anyhow::Result;
use glide_core::files::{DriveError, DriveOk, DriveOp, Meta};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};

/// Bytes per read or write request to the Mac.
const PIECE: usize = 1 << 20;

/// Starts serving; returns the port.
pub async fn start(client: DriveClient) -> Result<(u16, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, peer)) = listener.accept().await else { break };
            if !peer.ip().is_loopback() {
                continue;
            }
            let c = client.clone();
            tokio::spawn(async move {
                let _ = serve(stream, c).await;
            });
        }
    });
    Ok((port, task))
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// "/Documents/a%20b.txt" → "Documents/a b.txt".
fn decode_path(raw: &str) -> String {
    let raw = raw.split(['?', '#']).next().unwrap_or("");
    // An absolute URL (Destination header).
    let raw = match raw.find("://") {
        Some(i) => raw[i + 3..].find('/').map(|j| &raw[i + 3 + j..]).unwrap_or("/"),
        None => raw,
    };
    let decoded = percent_encoding::percent_decode_str(raw).decode_utf8_lossy().to_string();
    let mut parts: Vec<&str> = decoded.split('/').filter(|p| !p.is_empty()).collect();
    if parts.first().is_some_and(|p| p.eq_ignore_ascii_case("DavWWWRoot")) {
        parts.remove(0);
    }
    parts.join("/")
}

fn encode_path(path: &str, dir: bool) -> String {
    const SET: &percent_encoding::AsciiSet =
        &percent_encoding::NON_ALPHANUMERIC.remove(b'/').remove(b'-').remove(b'_').remove(b'.').remove(b'~');
    let mut s = format!("/{}", percent_encoding::utf8_percent_encode(path, SET));
    if dir && !s.ends_with('/') {
        s.push('/');
    }
    s
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn http_date(secs: u64) -> String {
    httpdate(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
}

/// RFC 1123 date, e.g. "Sun, 06 Nov 1994 08:49:37 GMT".
fn httpdate(t: std::time::SystemTime) -> String {
    let secs = t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (y, m, d) = civil(days as i64);
    let wd = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][(days % 7) as usize];
    let mon = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][m as usize - 1];
    format!("{wd}, {d:02} {mon} {y} {:02}:{:02}:{:02} GMT", rem / 3600, rem / 60 % 60, rem % 60)
}

fn iso_date(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (y, m, d) = civil(days as i64);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem / 60 % 60, rem % 60)
}

/// Days since 1970 → (year, month, day).
fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// "Sun, 06 Nov 1994 08:49:37 GMT" → seconds since 1970.
fn parse_http_date(s: &str) -> Option<u64> {
    let p: Vec<&str> = s.split_whitespace().collect();
    if p.len() < 5 {
        return None;
    }
    let d: i64 = p[1].parse().ok()?;
    let m = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|x| *x == p[2])? as i64 + 1;
    let y: i64 = p[3].parse().ok()?;
    let t: Vec<i64> = p[4].split(':').filter_map(|x| x.parse().ok()).collect();
    if t.len() != 3 {
        return None;
    }
    let (yy, mm) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * mm + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days * 86_400 + t[0] * 3600 + t[1] * 60 + t[2]).max(0) as u64)
}

fn status_of(e: &DriveError) -> u16 {
    match e {
        DriveError::NotFound => 404,
        DriveError::Exists => 412,
        DriveError::Denied | DriveError::ReadOnly => 403,
        DriveError::NotEmpty => 409,
        DriveError::Other(_) => 500,
    }
}

fn reason(code: u16) -> &'static str {
    match code {
        100 => "Continue",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        412 => "Precondition Failed",
        416 => "Range Not Satisfiable",
        423 => "Locked",
        501 => "Not Implemented",
        _ => "Error",
    }
}

async fn respond(w: &mut OwnedWriteHalf, code: u16, headers: &[(&str, String)], body: &[u8]) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {code} {}\r\nServer: Glide\r\nContent-Length: {}\r\n", reason(code), body.len());
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        w.write_all(body).await?;
    }
    Ok(())
}

fn propstat(path: &str, m: &Meta) -> String {
    let name = path.rsplit('/').next().unwrap_or("");
    let mut attrs = if m.dir { 0x10 } else { 0x20 };
    if m.read_only {
        attrs |= 0x01;
    }
    let kind = if m.dir {
        "<D:resourcetype><D:collection/></D:resourcetype>".to_string()
    } else {
        format!(
            "<D:resourcetype/><D:getcontentlength>{}</D:getcontentlength><D:getcontenttype>application/octet-stream</D:getcontenttype>",
            m.size
        )
    };
    let quota = if path.is_empty() {
        "<D:quota-available-bytes>1099511627776</D:quota-available-bytes><D:quota-used-bytes>0</D:quota-used-bytes>"
    } else {
        ""
    };
    format!(
        "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:displayname>{}</D:displayname>{kind}\
<D:getlastmodified>{}</D:getlastmodified><D:creationdate>{}</D:creationdate><D:getetag>\"{:x}-{:x}\"</D:getetag>\
<Z:Win32FileAttributes>{attrs:08x}</Z:Win32FileAttributes>{quota}\
<D:supportedlock><D:lockentry><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry></D:supportedlock>\
</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
        xml_escape(&encode_path(path, m.dir)),
        xml_escape(name),
        http_date(m.modified),
        iso_date(if m.created > 0 { m.created } else { m.modified }),
        m.modified,
        m.size,
    )
}

fn multistatus(inner: &str) -> Vec<u8> {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\" xmlns:Z=\"urn:schemas-microsoft-com:\">{inner}</D:multistatus>"
    )
    .into_bytes()
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map(|(p, _)| p).unwrap_or("")
}

async fn stat(c: &DriveClient, path: &str) -> std::result::Result<Meta, DriveError> {
    match c.call(DriveOp::Stat { path: path.into() }).await? {
        DriveOk::Meta(m) => Ok(m),
        _ => Err(DriveError::Other("unexpected answer".into())),
    }
}

/// A request's body, a piece at a time: Content-Length or chunked.
struct Body<'a> {
    r: &'a mut BufReader<OwnedReadHalf>,
    chunked: bool,
    /// Bytes left in the body (Content-Length) or in this chunk.
    left: u64,
    done: bool,
}

impl<'a> Body<'a> {
    fn new(r: &'a mut BufReader<OwnedReadHalf>, req: &Request) -> Body<'a> {
        let chunked = req.header("Transfer-Encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        let left = if chunked { 0 } else { req.header("Content-Length").and_then(|v| v.trim().parse().ok()).unwrap_or(0) };
        Body { r, chunked, left, done: !chunked && left == 0 }
    }

    async fn next(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        if self.done {
            return Ok(None);
        }
        if self.chunked && self.left == 0 {
            let mut line = String::new();
            self.r.read_line(&mut line).await?;
            let n = u64::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
            if n == 0 {
                // Trailers, then a blank line.
                loop {
                    let mut l = String::new();
                    if self.r.read_line(&mut l).await? == 0 || l.trim().is_empty() {
                        break;
                    }
                }
                self.done = true;
                return Ok(None);
            }
            self.left = n;
        }
        let mut buf = vec![0u8; (self.left as usize).min(PIECE)];
        self.r.read_exact(&mut buf).await?;
        self.left -= buf.len() as u64;
        if self.chunked && self.left == 0 {
            let mut crlf = String::new();
            self.r.read_line(&mut crlf).await?;
        }
        if !self.chunked && self.left == 0 {
            self.done = true;
        }
        Ok(Some(buf))
    }

    /// Reads the rest, for a request answered without it.
    async fn skip(&mut self) -> std::io::Result<()> {
        while self.next().await?.is_some() {}
        Ok(())
    }

    /// The whole body as text (PROPFIND, PROPPATCH, LOCK), at most 1 MiB.
    async fn text(&mut self) -> std::io::Result<String> {
        let mut all = Vec::new();
        while let Some(b) = self.next().await? {
            if all.len() < PIECE {
                all.extend_from_slice(&b);
            }
        }
        Ok(String::from_utf8_lossy(&all).to_string())
    }
}

async fn read_head(r: &mut BufReader<OwnedReadHalf>) -> std::io::Result<Option<Request>> {
    let mut line = String::new();
    // Blank lines between requests are allowed.
    loop {
        line.clear();
        if r.read_line(&mut line).await? == 0 {
            return Ok(None);
        }
        if !line.trim().is_empty() {
            break;
        }
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = decode_path(parts.next().unwrap_or("/"));
    let mut headers = Vec::new();
    let mut size = line.len();
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).await? == 0 {
            return Ok(None);
        }
        size += h.len();
        if size > 64 * 1024 {
            return Ok(None);
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok(Some(Request { method, path, headers }))
}

async fn serve(stream: TcpStream, c: DriveClient) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    let (rh, mut w) = stream.into_split();
    let mut r = BufReader::with_capacity(256 * 1024, rh);
    while let Some(req) = read_head(&mut r).await? {
        if req.header("Expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")) {
            w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
        }
        let mut body = Body::new(&mut r, &req);
        handle(&req, &mut body, &mut w, &c).await?;
        body.skip().await?;
        if req.header("Connection").is_some_and(|v| v.eq_ignore_ascii_case("close")) {
            break;
        }
    }
    Ok(())
}

const ALLOW: &str = "OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK";

async fn fail(w: &mut OwnedWriteHalf, e: &DriveError) -> std::io::Result<()> {
    respond(w, status_of(e), &[], b"").await
}

async fn handle(req: &Request, body: &mut Body<'_>, w: &mut OwnedWriteHalf, c: &DriveClient) -> std::io::Result<()> {
    let path = req.path.as_str();
    match req.method.as_str() {
        "OPTIONS" => {
            respond(w, 200, &[("DAV", "1, 2".into()), ("MS-Author-Via", "DAV".into()), ("Allow", ALLOW.into())], b"").await
        }
        "PROPFIND" => {
            body.skip().await?;
            let m = match stat(c, path).await {
                Ok(m) => m,
                Err(e) => return fail(w, &e).await,
            };
            let mut inner = propstat(path, &m);
            let depth = req.header("Depth").unwrap_or("1");
            if m.dir && depth != "0" {
                match c.call(DriveOp::List { path: path.into() }).await {
                    Ok(DriveOk::List(items)) => {
                        for (name, meta) in items {
                            let child = if path.is_empty() { name } else { format!("{path}/{name}") };
                            inner.push_str(&propstat(&child, &meta));
                        }
                    }
                    Ok(_) => {}
                    Err(e) => return fail(w, &e).await,
                }
            }
            respond(w, 207, &[("Content-Type", "application/xml; charset=utf-8".into())], &multistatus(&inner)).await
        }
        "GET" | "HEAD" => {
            let m = match stat(c, path).await {
                Ok(m) => m,
                Err(e) => return fail(w, &e).await,
            };
            if m.dir {
                return respond(w, 200, &[("Content-Type", "text/plain".into())], b"").await;
            }
            // Range: bytes=a-b, a-, or -n.
            let (mut start, mut end, mut code) = (0u64, m.size.saturating_sub(1), 200);
            if let Some(range) = req.header("Range").and_then(|v| v.strip_prefix("bytes=")) {
                let (a, b) = range.split(',').next().unwrap_or("").split_once('-').unwrap_or(("", ""));
                match (a.trim().parse::<u64>().ok(), b.trim().parse::<u64>().ok()) {
                    (Some(a), Some(b)) => (start, end) = (a, b.min(end)),
                    (Some(a), None) => start = a,
                    (None, Some(n)) => start = m.size.saturating_sub(n),
                    _ => {}
                }
                if start >= m.size && m.size > 0 {
                    return respond(w, 416, &[("Content-Range", format!("bytes */{}", m.size))], b"").await;
                }
                code = 206;
            }
            let len = if m.size == 0 { 0 } else { end + 1 - start };
            let mut head = format!(
                "HTTP/1.1 {code} {}\r\nServer: Glide\r\nContent-Length: {len}\r\nContent-Type: application/octet-stream\r\nLast-Modified: {}\r\nETag: \"{:x}-{:x}\"\r\nAccept-Ranges: bytes\r\n",
                reason(code),
                http_date(m.modified),
                m.modified,
                m.size
            );
            if code == 206 {
                head.push_str(&format!("Content-Range: bytes {start}-{end}/{}\r\n", m.size));
            }
            head.push_str("\r\n");
            w.write_all(head.as_bytes()).await?;
            if req.method == "HEAD" {
                return Ok(());
            }
            let mut at = start;
            let stop = start + len;
            while at < stop {
                let want = ((stop - at) as usize).min(PIECE) as u32;
                match c.call(DriveOp::Read { path: path.into(), offset: at, len: want }).await {
                    Ok(DriveOk::Data(d)) if !d.is_empty() => {
                        w.write_all(&d).await?;
                        at += d.len() as u64;
                    }
                    // The file changed or the Mac went away: the length promised can't be met.
                    _ => return Err(std::io::Error::other("read failed")),
                }
            }
            Ok(())
        }
        "PUT" => {
            if path.is_empty() {
                return respond(w, 405, &[], b"").await;
            }
            let existed = stat(c, path).await.is_ok();
            let mut at = 0u64;
            let mut first = true;
            loop {
                let piece = body.next().await?;
                if piece.is_none() && !first {
                    break;
                }
                let data = piece.unwrap_or_default();
                let n = data.len() as u64;
                if let Err(e) = c.call(DriveOp::Write { path: path.into(), offset: at, data, truncate: first }).await {
                    body.skip().await?;
                    return fail(w, &e).await;
                }
                first = false;
                at += n;
                if n == 0 {
                    break;
                }
            }
            respond(w, if existed { 204 } else { 201 }, &[], b"").await
        }
        "DELETE" => match c.call(DriveOp::Delete { path: path.into() }).await {
            Ok(_) => respond(w, 204, &[], b"").await,
            Err(e) => fail(w, &e).await,
        },
        "MKCOL" => {
            body.skip().await?;
            match c.call(DriveOp::MakeDir { path: path.into() }).await {
                Ok(_) => respond(w, 201, &[], b"").await,
                Err(DriveError::Exists) => respond(w, 405, &[], b"").await,
                Err(DriveError::NotFound) => respond(w, 409, &[], b"").await,
                Err(e) => fail(w, &e).await,
            }
        }
        "MOVE" | "COPY" => {
            let Some(dest) = req.header("Destination").map(decode_path) else { return respond(w, 400, &[], b"").await };
            let overwrite = !req.header("Overwrite").is_some_and(|v| v.eq_ignore_ascii_case("F"));
            if dest == path {
                return respond(w, 403, &[], b"").await;
            }
            let existed = stat(c, &dest).await.is_ok();
            if existed && !overwrite {
                return respond(w, 412, &[], b"").await;
            }
            let result = if req.method == "MOVE" {
                c.call(DriveOp::Rename { from: path.into(), to: dest.clone(), replace: overwrite }).await.map(|_| ())
            } else {
                copy(c, path, &dest).await
            };
            match result {
                Ok(()) => respond(w, if existed { 204 } else { 201 }, &[], b"").await,
                Err(DriveError::NotFound) if stat(c, parent(&dest)).await.is_err() => respond(w, 409, &[], b"").await,
                Err(e) => fail(w, &e).await,
            }
        }
        "LOCK" => {
            let text = body.text().await?;
            // Locking a name that doesn't exist yet makes an empty file (Office does this).
            let mut code = 200;
            if !path.is_empty() && stat(c, path).await.is_err() {
                if let Err(e) = c.call(DriveOp::Write { path: path.into(), offset: 0, data: Vec::new(), truncate: false }).await {
                    return fail(w, &e).await;
                }
                code = 201;
            }
            let token = req
                .header("If")
                .and_then(|v| v.split("opaquelocktoken:").nth(1))
                .map(|t| format!("opaquelocktoken:{}", t.split('>').next().unwrap_or("")))
                .unwrap_or_else(|| format!("opaquelocktoken:{:032x}", rand::random::<u128>()));
            let owner = text.split("<D:owner>").nth(1).or_else(|| text.split("<owner>").nth(1)).and_then(|o| o.split("</").next()).unwrap_or("");
            let xml = format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:prop xmlns:D=\"DAV:\"><D:lockdiscovery><D:activelock>\
<D:locktype><D:write/></D:locktype><D:lockscope><D:exclusive/></D:lockscope><D:depth>0</D:depth>\
<D:owner>{owner}</D:owner><D:timeout>Second-3600</D:timeout><D:locktoken><D:href>{token}</D:href></D:locktoken>\
<D:lockroot><D:href>{}</D:href></D:lockroot></D:activelock></D:lockdiscovery></D:prop>",
                xml_escape(&encode_path(path, false))
            );
            respond(w, code, &[("Lock-Token", format!("<{token}>")), ("Content-Type", "application/xml; charset=utf-8".into())], xml.as_bytes()).await
        }
        "UNLOCK" => respond(w, 204, &[], b"").await,
        "PROPPATCH" => {
            let text = body.text().await?;
            if let Some(v) = text.split("Win32LastModifiedTime>").nth(1).and_then(|v| v.split('<').next()) {
                if let Some(secs) = parse_http_date(v.trim()) {
                    let _ = c.call(DriveOp::SetModified { path: path.into(), modified: secs }).await;
                }
            }
            // Report every property as set: Windows asks to set times and attributes.
            let mut props = String::new();
            for name in ["Win32CreationTime", "Win32LastAccessTime", "Win32LastModifiedTime", "Win32FileAttributes"] {
                if text.contains(name) {
                    props.push_str(&format!("<Z:{name}/>"));
                }
            }
            let inner = format!(
                "<D:response><D:href>{}</D:href><D:propstat><D:prop>{props}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                xml_escape(&encode_path(path, false))
            );
            respond(w, 207, &[("Content-Type", "application/xml; charset=utf-8".into())], &multistatus(&inner)).await
        }
        _ => respond(w, 501, &[("Allow", ALLOW.into())], b"").await,
    }
}

/// Copies a file or folder within the shared folders.
async fn copy(c: &DriveClient, from: &str, to: &str) -> std::result::Result<(), DriveError> {
    let m = stat(c, from).await?;
    if m.dir {
        match c.call(DriveOp::MakeDir { path: to.into() }).await {
            Ok(_) | Err(DriveError::Exists) => {}
            Err(e) => return Err(e),
        }
        let DriveOk::List(items) = c.call(DriveOp::List { path: from.into() }).await? else { return Ok(()) };
        for (name, _) in items {
            Box::pin(copy(c, &format!("{from}/{name}"), &format!("{to}/{name}"))).await?;
        }
        return Ok(());
    }
    let mut at = 0u64;
    let mut first = true;
    loop {
        let DriveOk::Data(d) = c.call(DriveOp::Read { path: from.into(), offset: at, len: PIECE as u32 }).await? else { break };
        let n = d.len() as u64;
        if n == 0 && !first {
            break;
        }
        c.call(DriveOp::Write { path: to.into(), offset: at, data: d, truncate: first }).await?;
        first = false;
        at += n;
        if n == 0 {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates_round_trip() {
        let s = super::httpdate(std::time::UNIX_EPOCH + std::time::Duration::from_secs(784_111_777));
        assert_eq!(s, "Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(super::parse_http_date(&s), Some(784_111_777));
        assert_eq!(super::iso_date(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn paths() {
        assert_eq!(super::decode_path("/Documents/a%20b.txt"), "Documents/a b.txt");
        assert_eq!(super::decode_path("http://localhost:5000/DavWWWRoot/x/y/"), "x/y");
        assert_eq!(super::encode_path("a b/c", true), "/a%20b/c/");
    }
}
