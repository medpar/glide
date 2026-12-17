//! WebSocket client used for the rendezvous / relay connection.
//!
//! * Everywhere: tokio-tungstenite over rustls with TCP_NODELAY, so small
//!   messages (input, the tail of each video frame) never wait on Nagle.
//! * Windows fallback: WinHTTP, which brings the system proxy configuration
//!   (WPAD/PAC), proxy authentication (NTLM/Kerberos) and the Windows
//!   certificate store. That is what makes Glide work on locked-down
//!   networks where a direct connection is refused or TLS is inspected.
//! * iOS: the system checks the relay's certificate (rustls-platform-verifier),
//!   since an iPhone has no certificate files for rustls-native-certs to read.

use anyhow::Result;
use tokio::sync::mpsc;

#[derive(Debug)]
pub enum WsIn {
    Text(String),
    Binary(Vec<u8>),
    Closed(String),
}

#[derive(Debug)]
pub enum WsOut {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

#[derive(Clone)]
pub struct WsSender {
    tx: mpsc::Sender<WsOut>,
}

impl WsSender {
    pub async fn send_binary(&self, b: Vec<u8>) -> Result<()> {
        self.tx.send(WsOut::Binary(b)).await.map_err(|_| anyhow::anyhow!("websocket closed"))
    }
    pub async fn send_text(&self, s: String) -> Result<()> {
        self.tx.send(WsOut::Text(s)).await.map_err(|_| anyhow::anyhow!("websocket closed"))
    }
    pub fn try_send_text(&self, s: String) -> bool {
        self.tx.try_send(WsOut::Text(s)).is_ok()
    }
    pub async fn close(&self) {
        let _ = self.tx.send(WsOut::Close).await;
    }
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

pub struct WsReceiver {
    pub rx: mpsc::Receiver<WsIn>,
}

impl WsReceiver {
    pub async fn recv(&mut self) -> Option<WsIn> {
        self.rx.recv().await
    }
}

/// Outgoing queue depth. Small on purpose: video backpressure is handled by the
/// session's frame accounting, so a deep queue would only add latency.
const OUT_QUEUE: usize = 32;

#[cfg(not(windows))]
pub async fn connect(url: &str) -> Result<(WsSender, WsReceiver)> {
    tung::connect(url).await
}

#[cfg(windows)]
pub async fn connect(url: &str) -> Result<(WsSender, WsReceiver)> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    // After the direct path fails, go straight to WinHTTP for a while instead
    // of paying the timeout on every connection.
    static DIRECT_FAILED: Mutex<Option<Instant>> = Mutex::new(None);
    let skip = DIRECT_FAILED.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_secs(600));
    if !skip {
        match tokio::time::timeout(Duration::from_secs(5), tung::connect(url)).await {
            Ok(Ok(c)) => return Ok(c),
            Ok(Err(e)) => tracing::info!("direct websocket failed ({e:#}); using the system proxy path"),
            Err(_) => tracing::info!("direct websocket timed out; using the system proxy path"),
        }
        *DIRECT_FAILED.lock().unwrap() = Some(Instant::now());
    }
    winhttp::connect(url).await
}

/// Blocking HTTPS GET through the system proxy (Windows only).
#[cfg(windows)]
pub fn http_get(url: &str, max: usize) -> Result<Vec<u8>> {
    winhttp::http_get(url, max)
}

/// Blocking HTTPS POST through the system proxy (Windows only).
#[cfg(windows)]
pub fn http_post(url: &str, body: &[u8], max: usize) -> Result<Vec<u8>> {
    winhttp::http_post(url, body, max)
}

mod tung {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::Message;

    pub async fn connect(url: &str) -> Result<(WsSender, WsReceiver)> {
        crate::install_crypto_provider();
        #[cfg(not(target_os = "ios"))]
        let open = tokio_tungstenite::connect_async_with_config(url, None, true);
        #[cfg(target_os = "ios")]
        let open = tokio_tungstenite::connect_async_tls_with_config(url, None, true, Some(ios_tls()?));
        let (stream, _resp) =
            tokio::time::timeout(Duration::from_secs(10), open)
                .await
                .map_err(|_| anyhow::anyhow!("timed out connecting to {}", host_of(url)))??;
        let (mut write, mut read) = stream.split();
        let (out_tx, mut out_rx) = mpsc::channel::<WsOut>(OUT_QUEUE);
        let (in_tx, in_rx) = mpsc::channel::<WsIn>(256);

        tokio::spawn(async move {
            let mut ping = tokio::time::interval(Duration::from_secs(15));
            ping.tick().await;
            loop {
                tokio::select! {
                    out = out_rx.recv() => {
                        let r = match out {
                            Some(WsOut::Binary(b)) => write.send(Message::binary(b)).await,
                            Some(WsOut::Text(t)) => write.send(Message::text(t)).await,
                            Some(WsOut::Close) | None => { let _ = write.send(Message::Close(None)).await; break; }
                        };
                        if r.is_err() { break; }
                    }
                    _ = ping.tick() => {
                        if write.send(Message::Ping(Default::default())).await.is_err() { break; }
                    }
                }
            }
        });

        tokio::spawn(async move {
            let reason = loop {
                match read.next().await {
                    Some(Ok(Message::Binary(b))) => {
                        if in_tx.send(WsIn::Binary(Vec::from(b))).await.is_err() {
                            break "receiver dropped".to_string();
                        }
                    }
                    Some(Ok(Message::Text(t))) => {
                        if in_tx.send(WsIn::Text(t.to_string())).await.is_err() {
                            break "receiver dropped".to_string();
                        }
                    }
                    Some(Ok(Message::Close(f))) => {
                        break f.map(|f| f.reason.to_string()).unwrap_or_else(|| "closed".into());
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => break e.to_string(),
                    None => break "closed".into(),
                }
            };
            let _ = in_tx.send(WsIn::Closed(reason)).await;
        });

        Ok((WsSender { tx: out_tx }, WsReceiver { rx: in_rx }))
    }

    fn host_of(url: &str) -> &str {
        url.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or(url)
    }

    /// TLS checked by iOS itself (Security framework), with the certificates
    /// it trusts, including ones a configuration profile installed.
    #[cfg(target_os = "ios")]
    fn ios_tls() -> Result<tokio_tungstenite::Connector> {
        use rustls_platform_verifier::ConfigVerifierExt;
        let config = rustls::ClientConfig::with_platform_verifier()?;
        Ok(tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(config)))
    }
}

#[cfg(windows)]
mod winhttp {
    use super::*;
    use anyhow::{Context, bail};
    use std::ffi::c_void;
    use windows::Win32::Networking::WinHttp::*;
    use windows::core::{HSTRING, PCWSTR, w};

    struct Handle(*mut c_void);
    unsafe impl Send for Handle {}
    unsafe impl Sync for Handle {}
    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    struct Parsed {
        secure: bool,
        host: String,
        port: u16,
        path: String,
    }

    fn parse(url: &str) -> Result<Parsed> {
        let (scheme, rest) = url.split_once("://").context("bad url")?;
        let secure = matches!(scheme, "wss" | "https");
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => (h.to_string(), p.parse()?),
            _ => (authority.to_string(), if secure { 443 } else { 80 }),
        };
        Ok(Parsed { secure, host, port, path: path.to_string() })
    }

    fn status_code(req: *mut c_void) -> Result<u32> {
        let mut status: u32 = 0;
        let mut size: u32 = 4;
        unsafe {
            WinHttpQueryHeaders(
                req,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut c_void),
                &mut size,
                std::ptr::null_mut(),
            )?;
        }
        Ok(status)
    }

    fn open_blocking(url: &str) -> Result<(Handle, Handle)> {
        let (session, _connect, request) = request_blocking(url, true, None)?;
        unsafe {
            let ws = Handle(WinHttpWebSocketCompleteUpgrade(request.0, None));
            if ws.0.is_null() {
                bail!("websocket upgrade failed: {}", windows::core::Error::from_win32());
            }
            Ok((session, ws))
        }
    }

    /// Plain HTTPS GET through the system proxy (used for updates).
    pub fn http_get(url: &str, max: usize) -> Result<Vec<u8>> {
        let (_session, _connect, request) = request_blocking(url, false, None)?;
        read_all(&request, max)
    }

    /// HTTPS POST of a binary body through the system proxy.
    pub fn http_post(url: &str, body: &[u8], max: usize) -> Result<Vec<u8>> {
        let (_session, _connect, request) = request_blocking(url, false, Some(body))?;
        read_all(&request, max)
    }

    fn read_all(request: &Handle, max: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        unsafe {
            loop {
                let mut avail = 0u32;
                WinHttpQueryDataAvailable(request.0, &mut avail)?;
                if avail == 0 {
                    break;
                }
                let start = out.len();
                out.resize(start + avail as usize, 0);
                let mut read = 0u32;
                WinHttpReadData(request.0, out[start..].as_mut_ptr() as *mut c_void, avail, &mut read)?;
                out.truncate(start + read as usize);
                if out.len() > max {
                    bail!("response too large");
                }
            }
        }
        Ok(out)
    }

    fn request_blocking(url: &str, websocket: bool, post: Option<&[u8]>) -> Result<(Handle, Handle, Handle)> {
        let p = parse(url)?;
        unsafe {
            let session = Handle(WinHttpOpen(
                w!("Glide/1.0"),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ));
            if session.0.is_null() {
                bail!("WinHttpOpen failed: {}", windows::core::Error::from_win32());
            }
            let ka: u32 = 15_000;
            let _ = WinHttpSetOption(
                Some(session.0),
                WINHTTP_OPTION_WEB_SOCKET_KEEPALIVE_INTERVAL,
                Some(&ka.to_ne_bytes()),
            );
            let host = HSTRING::from(p.host.as_str());
            let connect = Handle(WinHttpConnect(session.0, &host, p.port, 0));
            if connect.0.is_null() {
                bail!("WinHttpConnect failed: {}", windows::core::Error::from_win32());
            }
            let path = HSTRING::from(p.path.as_str());
            let flags = if p.secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
            let request = Handle(WinHttpOpenRequest(
                connect.0,
                if post.is_some() { w!("POST") } else { w!("GET") },
                &path,
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags,
            ));
            if request.0.is_null() {
                bail!("WinHttpOpenRequest failed: {}", windows::core::Error::from_win32());
            }
            if websocket {
                WinHttpSetOption(Some(request.0), WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, None)?;
            }
            // Let WinHTTP answer proxy NTLM/Kerberos challenges with our logon credentials.
            let policy: u32 = WINHTTP_AUTOLOGON_SECURITY_LEVEL_LOW;
            let _ = WinHttpSetOption(Some(request.0), WINHTTP_OPTION_AUTOLOGON_POLICY, Some(&policy.to_ne_bytes()));

            let mut attempts = 0;
            loop {
                attempts += 1;
                match post {
                    Some(body) => WinHttpSendRequest(
                        request.0,
                        None,
                        Some(body.as_ptr() as *const c_void),
                        body.len() as u32,
                        body.len() as u32,
                        0,
                    ),
                    None => WinHttpSendRequest(request.0, None, None, 0, 0, 0),
                }
                .context("connecting to relay")?;
                WinHttpReceiveResponse(request.0, std::ptr::null_mut()).context("relay response")?;
                let status = status_code(request.0)?;
                if status == 101 || (!websocket && status == 200) {
                    break;
                }
                if status == 407 && attempts < 3 {
                    let mut supported = 0u32;
                    let mut first = 0u32;
                    let mut target = 0u32;
                    WinHttpQueryAuthSchemes(request.0, &mut supported, &mut first, &mut target)?;
                    let scheme = if supported & WINHTTP_AUTH_SCHEME_NEGOTIATE.0 != 0 {
                        WINHTTP_AUTH_SCHEME_NEGOTIATE.0
                    } else if supported & WINHTTP_AUTH_SCHEME_NTLM.0 != 0 {
                        WINHTTP_AUTH_SCHEME_NTLM.0
                    } else {
                        first
                    };
                    WinHttpSetCredentials(request.0, target, scheme, PCWSTR::null(), PCWSTR::null(), std::ptr::null_mut())?;
                    continue;
                }
                bail!("server answered HTTP {status}");
            }
            Ok((session, connect, request))
        }
    }

    pub async fn connect(url: &str) -> Result<(WsSender, WsReceiver)> {
        let url = url.to_string();
        let (session, ws) = tokio::task::spawn_blocking(move || open_blocking(&url)).await??;
        let ws = std::sync::Arc::new(ws);
        let session = std::sync::Arc::new(session);
        let (out_tx, mut out_rx) = mpsc::channel::<WsOut>(OUT_QUEUE);
        let (in_tx, in_rx) = mpsc::channel::<WsIn>(256);

        let ws_send = ws.clone();
        let session_send = session.clone();
        std::thread::Builder::new().name("ws-send".into()).spawn(move || {
            let _keep = session_send;
            while let Some(out) = out_rx.blocking_recv() {
                let (kind, data): (WINHTTP_WEB_SOCKET_BUFFER_TYPE, Vec<u8>) = match out {
                    WsOut::Binary(b) => (WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE, b),
                    WsOut::Text(t) => (WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE, t.into_bytes()),
                    WsOut::Close => break,
                };
                let rc = unsafe {
                    WinHttpWebSocketSend(ws_send.0, kind, if data.is_empty() { None } else { Some(&data[..]) })
                };
                if rc != 0 {
                    break;
                }
            }
            unsafe {
                let _ = WinHttpWebSocketClose(ws_send.0, 1000, None, 0);
            }
        })?;

        std::thread::Builder::new().name("ws-recv".into()).spawn(move || {
            let _keep = session;
            let mut buf = vec![0u8; 256 * 1024];
            let mut msg: Vec<u8> = Vec::new();
            let reason = loop {
                let mut read = 0u32;
                let mut kind = WINHTTP_WEB_SOCKET_BUFFER_TYPE(0);
                let rc = unsafe {
                    WinHttpWebSocketReceive(ws.0, buf.as_mut_ptr() as *mut c_void, buf.len() as u32, &mut read, &mut kind)
                };
                if rc != 0 {
                    break format!("receive failed ({rc})");
                }
                msg.extend_from_slice(&buf[..read as usize]);
                if kind == WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE {
                    if in_tx.blocking_send(WsIn::Binary(std::mem::take(&mut msg))).is_err() {
                        break "receiver dropped".into();
                    }
                } else if kind == WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE {
                    let text = String::from_utf8_lossy(&msg).into_owned();
                    msg.clear();
                    if in_tx.blocking_send(WsIn::Text(text)).is_err() {
                        break "receiver dropped".into();
                    }
                } else if kind == WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE {
                    break "closed".into();
                }
                // *_FRAGMENT types: keep accumulating.
            };
            let _ = in_tx.blocking_send(WsIn::Closed(reason));
        })?;

        Ok((WsSender { tx: out_tx }, WsReceiver { rx: in_rx }))
    }
}
