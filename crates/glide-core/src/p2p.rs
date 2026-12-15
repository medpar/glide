//! Direct path: UDP hole punching + QUIC.
//!
//! Both peers bind one UDP socket that is shared by quinn, STUN and our punch
//! probes (a thin `AsyncUdpSocket` wrapper diverts non-QUIC datagrams). They
//! exchange candidates over the already-encrypted relay session, punch, and the
//! client opens a QUIC connection to the first host address that answers.
//! QUIC's own TLS is not trusted: every packet inside is sealed with the
//! session keys, and the path is only adopted after a sealed `DirectReady`.

use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, Runtime, UdpPoller};
use rand::Rng;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tracing::{debug, info};

use crate::proto::Msg;
use crate::session::{DirectPath, Incoming, PathKind, Role, Shared, read_ctrl_stream, spawn_direct_readers};

const PROBE_MAGIC: [u8; 4] = [0x00, b'G', b'L', b'P'];
const PROBE: u8 = 1;
const ACK: u8 = 2;

fn probe_packet(kind: u8, token: &[u8; 16]) -> Vec<u8> {
    let mut p = Vec::with_capacity(21);
    p.extend_from_slice(&PROBE_MAGIC);
    p.push(kind);
    p.extend_from_slice(token);
    p
}

fn is_side_packet(b: &[u8]) -> bool {
    b.starts_with(&PROBE_MAGIC) || crate::stun::is_stun(b)
}

/// quinn socket wrapper that diverts STUN responses and punch probes.
struct SideSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    side: mpsc::UnboundedSender<(Vec<u8>, SocketAddr)>,
}

impl fmt::Debug for SideSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SideSocket")
    }
}

impl SideSocket {
    fn send_raw(&self, to: SocketAddr, data: &[u8]) {
        let t = Transmit { destination: to, ecn: None, contents: data, segment_size: None, src_ip: None };
        let _ = self.inner.try_send(&t);
    }
}

impl AsyncUdpSocket for SideSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        self.inner.try_send(transmit)
    }

    fn poll_recv(&self, cx: &mut Context, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
        loop {
            let n = ready!(self.inner.poll_recv(cx, bufs, meta))?;
            let mut keep = 0;
            for i in 0..n {
                let len = meta[i].len;
                let stride = meta[i].stride.max(1);
                if is_side_packet(&bufs[i][..len.min(bufs[i].len())]) {
                    for seg in bufs[i][..len].chunks(stride) {
                        let _ = self.side.send((seg.to_vec(), meta[i].addr));
                    }
                    continue;
                }
                if keep != i {
                    let (a, b) = bufs.split_at_mut(i);
                    a[keep][..len].copy_from_slice(&b[0][..len]);
                    meta[keep] = meta[i];
                }
                keep += 1;
            }
            if keep > 0 {
                return Poll::Ready(Ok(keep));
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }
}

#[derive(Debug)]
struct AcceptAnyCert(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        // Authentication happens inside: every packet is sealed with keys from
        // the Noise handshake, so QUIC's TLS layer only provides transport.
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn transport_config() -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(Duration::from_millis(1000)));
    t.max_idle_timeout(Some(Duration::from_secs(6).try_into().unwrap()));
    t.initial_rtt(Duration::from_millis(15));
    // Start with a 256 KiB congestion window so large Retina keyframes burst
    // out in 1 RTT without multi-round slow-start stalls.
    let mut cubic = quinn::congestion::CubicConfig::default();
    cubic.initial_window(256 * 1024);
    t.congestion_controller_factory(Arc::new(cubic));
    // Keep peer ACK delay tiny so RTT estimates stay sharp and lost packets
    // are detected in milliseconds rather than waiting on a 25 ms delayed ACK.
    let mut ack = quinn::AckFrequencyConfig::default();
    ack.ack_eliciting_threshold(2u32.into());
    ack.max_ack_delay(Some(Duration::from_millis(2)));
    t.ack_frequency_config(Some(ack));
    // Finish each prioritized video frame stream cleanly without interleaving.
    t.send_fairness(false);
    t.datagram_receive_buffer_size(Some(4 << 20));
    t.datagram_send_buffer_size(4 << 20);
    t.max_concurrent_uni_streams(512u32.into());
    t.stream_receive_window((16u32 << 20).into());
    t.receive_window((64u32 << 20).into());
    t.send_window(64 << 20);
    t
}

/// Bind an IPv4 UDP socket with generous OS send/receive buffers (4 MiB) so
/// high-fps Retina keyframes never drop at the kernel socket layer.
fn bind_udp() -> Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_recv_buffer_size(4 << 20);
    let _ = sock.set_send_buffer_size(4 << 20);
    let addr: SocketAddr = "0.0.0.0:0".parse().unwrap();
    sock.bind(&addr.into())?;
    sock.set_nonblocking(true)?;
    Ok(sock.into())
}

fn endpoint(role: Role, socket: Arc<SideSocket>) -> Result<quinn::Endpoint> {
    crate::install_crypto_provider();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut ecfg = quinn::EndpointConfig::default();
    ecfg.grease_quic_bit(false);
    let transport = Arc::new(transport_config());

    let server = if role == Role::Host {
        let cert = rcgen::generate_simple_self_signed(vec!["glide".into()])?;
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key.into())?;
        tls.alpn_protocols = vec![b"glide".to_vec()];
        let mut sc = quinn::ServerConfig::with_crypto(Arc::new(quinn::crypto::rustls::QuicServerConfig::try_from(tls)?));
        sc.transport_config(transport.clone());
        Some(sc)
    } else {
        None
    };

    let mut ep = quinn::Endpoint::new_with_abstract_socket(ecfg, server, socket, Arc::new(quinn::TokioRuntime))?;
    if role == Role::Client {
        let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyCert(provider)))
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"glide".to_vec()];
        let mut cc = quinn::ClientConfig::new(Arc::new(quinn::crypto::rustls::QuicClientConfig::try_from(tls)?));
        cc.transport_config(transport);
        ep.set_default_client_config(cc);
    }
    Ok(ep)
}

fn is_private(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00 || (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

fn local_candidates(port: u16) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    if let Ok(ifs) = if_addrs::get_if_addrs() {
        for i in ifs {
            if i.is_loopback() {
                continue;
            }
            if let IpAddr::V4(v4) = i.ip() {
                if v4.is_link_local() {
                    continue;
                }
                out.push(SocketAddr::new(IpAddr::V4(v4), port));
            }
        }
    }
    out
}

async fn stun_mapping(sock: &SideSocket, side_rx: &mut mpsc::UnboundedReceiver<(Vec<u8>, SocketAddr)>, early: &mut Vec<(Vec<u8>, SocketAddr)>) -> Option<SocketAddr> {
    let mut servers = Vec::new();
    for s in crate::stun::SERVERS {
        if let Ok(mut it) = tokio::net::lookup_host(*s).await {
            if let Some(a) = it.find(|a| a.is_ipv4()) {
                servers.push(a);
            }
        }
    }
    if servers.is_empty() {
        return None;
    }
    let txid: [u8; 12] = rand::thread_rng().r#gen();
    let req = crate::stun::binding_request(&txid);
    // Reachable STUN servers answer in 15-150 ms; cap at 650 ms so LAN connects
    // quickly even on corporate networks that block outbound UDP to STUN.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(650);
    let mut resend = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            _ = resend.tick() => {
                for s in &servers { sock.send_raw(*s, &req); }
            }
            p = side_rx.recv() => {
                let (data, from) = p?;
                if let Some(a) = crate::stun::parse_response(&data, &txid) {
                    return Some(a);
                }
                // Keep early punch probes from the peer for the next phase.
                early.push((data, from));
            }
            _ = tokio::time::sleep_until(deadline) => return None,
        }
    }
}

/// Negotiate a direct path for an authenticated session.
pub(crate) async fn run(shared: Arc<Shared>) -> Result<()> {
    let role = shared.role;
    let mut peer_rx = shared.p2p_rx.lock().unwrap().take().ok_or_else(|| anyhow!("direct path already started"))?;

    let std_sock = bind_udp()?;
    let port = std_sock.local_addr()?.port();
    let inner = quinn::TokioRuntime.wrap_udp_socket(std_sock)?;
    let (side_tx, mut side_rx) = mpsc::unbounded_channel();
    let sock = Arc::new(SideSocket { inner, side: side_tx });
    let ep = endpoint(role, sock.clone())?;

    let mut early = Vec::new();
    let mut addrs: Vec<SocketAddr> = local_candidates(port);
    if let Some(m) = stun_mapping(&sock, &mut side_rx, &mut early).await {
        if !addrs.contains(&m) {
            addrs.push(m);
        }
    }
    let my_token: [u8; 16] = rand::thread_rng().r#gen();
    debug!("direct candidates: {addrs:?}");
    shared.send_reliable(&Msg::Candidates { token: my_token, addrs: addrs.iter().map(|a| a.to_string()).collect() });

    let (peer_token, peer_addrs) = tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(m) = peer_rx.recv().await {
            if let Msg::Candidates { token, addrs } = m {
                let parsed: Vec<SocketAddr> = addrs.iter().filter_map(|a| a.parse().ok()).collect();
                return Some((token, parsed));
            }
        }
        None
    })
    .await
    .map_err(|_| anyhow!("peer did not send candidates"))?
    .ok_or_else(|| anyhow!("session ended"))?;
    if peer_addrs.is_empty() {
        bail!("peer has no direct candidates");
    }

    let probe = probe_packet(PROBE, &peer_token);
    let ack = probe_packet(ACK, &peer_token);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    for e in early.drain(..) {
        let _ = sock.side.send(e);
    }

    let conn: quinn::Connection = match role {
        Role::Host => {
            let accept = async {
                loop {
                    let inc = ep.accept().await.ok_or_else(|| anyhow!("endpoint closed"))?;
                    match inc.await {
                        Ok(c) => {
                            let (send, mut recv) = c.accept_bi().await?;
                            // First packet on the control stream must be a sealed DirectReady.
                            let mut len = [0u8; 4];
                            recv.read_exact(&mut len).await?;
                            let n = u32::from_le_bytes(len) as usize;
                            if n > 4096 {
                                continue;
                            }
                            let mut wire = vec![0u8; n];
                            recv.read_exact(&mut wire).await?;
                            // Only adopt connections that prove knowledge of the session keys.
                            if shared.handle_wire(wire) {
                                return anyhow::Ok((c, send, recv));
                            }
                            c.close(1u32.into(), b"unauthenticated");
                        }
                        Err(e) => debug!("quinn accept failed: {e}"),
                    }
                }
            };
            tokio::pin!(accept);
            let (c, send, recv) = loop {
                tokio::select! {
                    r = &mut accept => break r?,
                    _ = tick.tick() => {
                        for a in &peer_addrs { sock.send_raw(*a, &probe); }
                    }
                    p = side_rx.recv() => {
                        if let Some((data, from)) = p {
                            if data.starts_with(&PROBE_MAGIC) && data.len() == 21 && data[5..] == my_token {
                                if data[4] == PROBE { sock.send_raw(from, &ack); sock.send_raw(from, &ack); }
                            }
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => bail!("no direct route to the client"),
                }
            };
            let lan = is_private(&c.remote_address().ip());
            let path = DirectPath { conn: c.clone(), ctrl: Arc::new(AsyncMutex::new(send)), lan };
            *shared.direct.lock().unwrap() = Some(path);
            tokio::spawn(read_ctrl_stream(shared.clone(), c.clone(), recv));
            spawn_direct_readers(shared.clone(), c.clone());
            c
        }
        Role::Client => {
            let target = loop {
                tokio::select! {
                    _ = tick.tick() => {
                        for a in &peer_addrs { sock.send_raw(*a, &probe); }
                    }
                    p = side_rx.recv() => {
                        if let Some((data, from)) = p {
                            if data.starts_with(&PROBE_MAGIC) && data.len() == 21 && data[5..] == my_token {
                                if data[4] == PROBE { sock.send_raw(from, &ack); }
                                break from;
                            }
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => bail!("no direct route to the PC"),
                }
            };
            debug!("punched through to {target}");
            let c = tokio::time::timeout(Duration::from_secs(4), ep.connect(target, "glide")?)
                .await
                .map_err(|_| anyhow!("direct connection timed out"))?
                .context("direct connection")?;
            let (mut send, recv) = c.open_bi().await?;
            let hello = shared.seal_msg(&Msg::DirectReady).ok_or_else(|| anyhow!("direct hello"))?;
            let mut framed = (hello.len() as u32).to_le_bytes().to_vec();
            framed.extend_from_slice(&hello);
            send.write_all(&framed).await?;
            let lan = is_private(&c.remote_address().ip());
            *shared.direct.lock().unwrap() = Some(DirectPath { conn: c.clone(), ctrl: Arc::new(AsyncMutex::new(send)), lan });
            tokio::spawn(read_ctrl_stream(shared.clone(), c.clone(), recv));
            spawn_direct_readers(shared.clone(), c.clone());
            c
        }
    };

    let kind = if is_private(&conn.remote_address().ip()) { PathKind::DirectLan } else { PathKind::Direct };
    info!("direct path up via {} ({kind:?})", conn.remote_address());
    shared.notify(Incoming::Path(kind));

    // Keep the endpoint alive for as long as the connection lives.
    let _ = conn.closed().await;
    shared.drop_direct(&conn);
    drop(ep);
    Ok(())
}
