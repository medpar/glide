//! A small HTTP(S) GET on GIO's sockets, for the relay's `/status`: GIO
//! brings the system's TLS (glib-networking) and proxy settings.

use anyhow::{Context, Result, anyhow, bail};
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;

/// Fetches `url`; returns the status code and the body (at most `max` bytes).
pub async fn get(url: &str, max: usize) -> Result<(u16, Vec<u8>)> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("not an http(s) URL");
    };
    let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let client = gio::SocketClient::new();
    client.set_tls(tls);
    client.set_timeout(10);
    let conn = client
        .connect_to_host_future(host_port, if tls { 443 } else { 80 })
        .await
        .with_context(|| format!("connecting to {host_port}"))?;
    let request = format!(
        "GET {path} HTTP/1.0\r\nHost: {host_port}\r\nUser-Agent: Glide/{}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        glide_core::VERSION
    );
    conn.output_stream()
        .write_all_future(request.into_bytes(), glib::Priority::DEFAULT)
        .await
        .map_err(|(_, e)| anyhow!(e))?;
    let input = conn.input_stream();
    let mut data = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let (b, n) = input.read_future(buf, glib::Priority::DEFAULT).await.map_err(|(_, e)| anyhow!(e))?;
        buf = b;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        if data.len() > max + 64 * 1024 {
            bail!("response too large");
        }
    }
    let _ = conn.close_future(glib::Priority::DEFAULT).await;
    parse(&data, max)
}

fn parse(data: &[u8], max: usize) -> Result<(u16, Vec<u8>)> {
    let end = data.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| anyhow!("malformed response"))?;
    let head = std::str::from_utf8(&data[..end]).context("malformed response")?;
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| anyhow!("malformed status line"))?;
    let chunked = head.lines().any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    let body = &data[end + 4..];
    let body = if chunked { dechunk(body)? } else { body.to_vec() };
    if body.len() > max {
        bail!("response too large");
    }
    Ok((status, body))
}

fn dechunk(mut b: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n").ok_or_else(|| anyhow!("bad chunk"))?;
        let size_text = std::str::from_utf8(&b[..eol])?.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).context("bad chunk size")?;
        b = &b[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if b.len() < size {
            bail!("short chunk");
        }
        out.extend_from_slice(&b[..size]);
        b = b.get(size + 2..).unwrap_or(&[]);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_plain_and_chunked() {
        let (s, b) = super::parse(b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\n{\"online\":true}", 1000).unwrap();
        assert_eq!((s, b.as_slice()), (200, &b"{\"online\":true}"[..]));
        let (s, b) =
            super::parse(b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nab\r\n\r\n2\r\ncd\r\n0\r\n\r\n", 1000)
                .unwrap();
        assert_eq!((s, b.as_slice()), (404, &b"ab\r\ncd"[..]));
    }
}
