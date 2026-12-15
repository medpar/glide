//! An end-to-end encrypted session between a client and a host.
//!
//! A session always has the relay path (WebSocket through the Durable Object)
//! and, when the network allows it, a direct QUIC path that takes over
//! transparently. Packets carry explicit nonces and reliable messages carry
//! sequence numbers, so the switch between paths never reorders or loses
//! control messages.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, bail};
use bytes::Bytes;
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tracing::{debug, info, warn};

use crate::crypto::{Handshake, Identity, Opener, Sealer};
use crate::proto::{AudioHeader, Msg, VideoHeader, class};
use crate::relay::Notice;
use crate::ws::{WsIn, WsReceiver, WsSender};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Client,
    Host,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum PathKind {
    /// Relayed over WebSocket (TCP 443) through Cloudflare.
    Relay,
    /// Direct peer-to-peer QUIC over the internet.
    Direct,
    /// Direct QUIC on the local network.
    DirectLan,
}

#[derive(Debug)]
pub enum Incoming {
    Msg(Msg),
    Video(VideoHeader, Bytes),
    Audio(AudioHeader, Bytes),
    /// The Mac's microphone (host side, 1.3.0).
    Mic(AudioHeader, Bytes),
    /// The Mac's camera (host side, 1.3.0).
    Camera(VideoHeader, Bytes),
    /// A frame of extra display `n` (client side, 1.3.0).
    DisplayVideo(u8, VideoHeader, Bytes),
    Path(PathKind),
    Closed(String),
}

enum Out {
    Small { wire: Vec<u8>, reliable: bool },
    Video(Vec<u8>),
}

#[derive(Clone)]
pub(crate) struct DirectPath {
    pub conn: quinn::Connection,
    pub ctrl: Arc<AsyncMutex<quinn::SendStream>>,
    pub lan: bool,
}

/// Puts reliable messages back in sending order. A message this version
/// can't decode (from a newer peer) still takes its place in the sequence as
/// `None`, so it never holds up the ones after it.
struct Reorder {
    next: u32,
    buf: BTreeMap<u32, Option<Msg>>,
}

impl Reorder {
    fn push(&mut self, seq: u32, m: Option<Msg>) -> Vec<Msg> {
        let mut out = Vec::new();
        if seq == self.next {
            out.extend(m);
            self.next = self.next.wrapping_add(1);
            while let Some(m) = self.buf.remove(&self.next) {
                out.extend(m);
                self.next = self.next.wrapping_add(1);
            }
        } else if (seq.wrapping_sub(self.next) as i32) > 0 && self.buf.len() < 4096 {
            self.buf.insert(seq, m);
        }
        out
    }
}

pub(crate) struct Shared {
    pub role: Role,
    sealer: Sealer,
    opener: Opener,
    pub hash: [u8; 32],
    pub remote_static: [u8; 32],
    relay: WsSender,
    pub(crate) direct: Mutex<Option<DirectPath>>,
    in_tx: mpsc::UnboundedSender<Incoming>,
    out_small: mpsc::UnboundedSender<Out>,
    out_video: mpsc::Sender<Out>,
    send_seq: AtomicU32,
    video_seq: AtomicU32,
    reorder: Mutex<Reorder>,
    closed: AtomicBool,
    p2p_tx: mpsc::UnboundedSender<Msg>,
    pub(crate) p2p_rx: Mutex<Option<mpsc::UnboundedReceiver<Msg>>>,
}

/// Cheaply cloneable handle to a running session.
#[derive(Clone)]
pub struct Session {
    pub(crate) shared: Arc<Shared>,
}

const VIDEO_QUEUE: usize = 6;
const MAX_PACKET: usize = 48 << 20;
/// Most bytes of small packets put in one relay message.
const RELAY_BATCH: usize = 256 << 10;
/// The most a reliable message may carry. The relay closes a connection that
/// sends it more than 32 MiB at once, and any message may have to go that way.
const MAX_MSG: usize = 31 << 20;

impl Session {
    /// Run the Noise handshake over a freshly joined relay socket and start the
    /// session tasks. The relay must already have sent its `ready` notice.
    pub async fn establish(
        role: Role,
        identity: &Identity,
        session_id: &str,
        relay_tx: WsSender,
        mut relay_rx: WsReceiver,
    ) -> Result<(Session, mpsc::UnboundedReceiver<Incoming>)> {
        let initiator = role == Role::Client;
        let mut hs = Handshake::new(identity, initiator, session_id)?;
        let deadline = std::time::Duration::from_secs(15);

        async fn next_binary(rx: &mut WsReceiver) -> Result<Vec<u8>> {
            loop {
                match rx.recv().await {
                    Some(WsIn::Binary(b)) => return Ok(b),
                    Some(WsIn::Text(t)) => {
                        if let Some(n) = Notice::parse(&t) {
                            if n.t == "error" || n.t == "peer_closed" {
                                bail!(n.message.unwrap_or(n.t));
                            }
                        }
                    }
                    Some(WsIn::Closed(_)) | None => bail!("relay connection closed during handshake"),
                }
            }
        }

        let run = async {
            if initiator {
                let mut m1 = vec![crate::PROTO_VERSION as u8];
                m1.extend(hs.write()?);
                relay_tx.send_binary(m1).await?;
                let m2 = next_binary(&mut relay_rx).await?;
                hs.read(&m2)?;
                relay_tx.send_binary(hs.write()?).await?;
            } else {
                let m1 = next_binary(&mut relay_rx).await?;
                if m1.first().copied() != Some(crate::PROTO_VERSION as u8) {
                    bail!("peer speaks an incompatible protocol version");
                }
                hs.read(&m1[1..])?;
                relay_tx.send_binary(hs.write()?).await?;
                let m3 = next_binary(&mut relay_rx).await?;
                hs.read(&m3)?;
            }
            anyhow::Ok(())
        };
        tokio::time::timeout(deadline, run).await.map_err(|_| anyhow!("secure handshake timed out"))??;
        let keys = hs.finish()?;

        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (small_tx, small_rx) = mpsc::unbounded_channel();
        let (video_tx, video_rx) = mpsc::channel(VIDEO_QUEUE);
        let (p2p_tx, p2p_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            role,
            sealer: Sealer::new(&keys.tx_key),
            opener: Opener::new(&keys.rx_key),
            hash: keys.hash,
            remote_static: keys.remote_static,
            relay: relay_tx,
            direct: Mutex::new(None),
            in_tx,
            out_small: small_tx,
            out_video: video_tx,
            send_seq: AtomicU32::new(0),
            video_seq: AtomicU32::new(0),
            reorder: Mutex::new(Reorder { next: 0, buf: BTreeMap::new() }),
            closed: AtomicBool::new(false),
            p2p_tx,
            p2p_rx: Mutex::new(Some(p2p_rx)),
        });
        tokio::spawn(writer(shared.clone(), small_rx, video_rx));
        tokio::spawn(relay_reader(shared.clone(), relay_rx));
        Ok((Session { shared }, in_rx))
    }

    pub fn role(&self) -> Role {
        self.shared.role
    }

    pub fn remote_static(&self) -> [u8; 32] {
        self.shared.remote_static
    }

    pub fn handshake_hash(&self) -> [u8; 32] {
        self.shared.hash
    }

    /// Reliable, ordered control message.
    pub fn send(&self, m: &Msg) {
        if self.is_closed() {
            return;
        }
        if let Some(wire) = self.shared.seal_msg(m) {
            let _ = self.shared.out_small.send(Out::Small { wire, reliable: true });
        }
    }

    /// Best-effort message (QUIC datagram on the direct path).
    pub fn send_dgram(&self, m: &Msg) {
        if self.is_closed() {
            return;
        }
        let wire = self.shared.sealer.seal(class::DGRAM, &[&m.encode()]);
        // Fast path: QUIC send_datagram is lock-free and non-blocking, so send
        // mouse moves, frame acks, and pings directly without waiting behind
        // the writer task or control stream.
        if let Some(d) = self.shared.current_direct() {
            if wire.len() <= d.conn.max_datagram_size().unwrap_or(0) {
                if d.conn.send_datagram(Bytes::from(wire)).is_ok() {
                    return;
                }
                self.shared.drop_direct(&d.conn);
                let fallback = self.shared.sealer.seal(class::DGRAM, &[&m.encode()]);
                let _ = self.shared.out_small.send(Out::Small { wire: fallback, reliable: false });
                return;
            }
        }
        let _ = self.shared.out_small.send(Out::Small { wire, reliable: false });
    }

    /// Queue an encoded frame. Returns false when the send queue is full; the
    /// caller should then skip capturing instead of building latency.
    pub fn send_video(&self, h: &VideoHeader, data: &[u8]) -> bool {
        if self.is_closed() {
            return false;
        }
        let mut head = Vec::with_capacity(VideoHeader::LEN);
        h.write(&mut head);
        let wire = self.shared.sealer.seal(class::VIDEO, &[&head, data]);
        self.shared.out_video.try_send(Out::Video(wire)).is_ok()
    }

    /// Queue a camera frame (client → host). Returns false when the send
    /// queue is full; the camera then waits for the next keyframe.
    pub fn send_camera(&self, h: &VideoHeader, data: &[u8]) -> bool {
        if self.is_closed() {
            return false;
        }
        let mut head = Vec::with_capacity(VideoHeader::LEN);
        h.write(&mut head);
        let wire = self.shared.sealer.seal(class::CAMERA, &[&head, data]);
        self.shared.out_video.try_send(Out::Video(wire)).is_ok()
    }

    /// Queue a frame of extra display `display` (host → client).
    pub fn send_display_video(&self, display: u8, h: &VideoHeader, data: &[u8]) -> bool {
        if self.is_closed() {
            return false;
        }
        let mut head = Vec::with_capacity(1 + VideoHeader::LEN);
        head.push(display);
        h.write(&mut head);
        let wire = self.shared.sealer.seal(class::DISPLAY_VIDEO, &[&head, data]);
        self.shared.out_video.try_send(Out::Video(wire)).is_ok()
    }

    pub fn send_audio(&self, h: &AudioHeader, data: &[u8]) {
        self.send_audio_class(class::AUDIO, h, data)
    }

    /// The Mac's microphone (client → host).
    pub fn send_mic(&self, h: &AudioHeader, data: &[u8]) {
        self.send_audio_class(class::MIC, h, data)
    }

    fn send_audio_class(&self, cls: u8, h: &AudioHeader, data: &[u8]) {
        if self.is_closed() {
            return;
        }
        let mut head = Vec::with_capacity(AudioHeader::LEN);
        h.write(&mut head);
        let wire = self.shared.sealer.seal(cls, &[&head, data]);
        if let Some(d) = self.shared.current_direct() {
            if wire.len() <= d.conn.max_datagram_size().unwrap_or(0) {
                if d.conn.send_datagram(Bytes::from(wire)).is_ok() {
                    return;
                }
                self.shared.drop_direct(&d.conn);
                let fallback = self.shared.sealer.seal(cls, &[&head, data]);
                let _ = self.shared.out_small.send(Out::Small { wire: fallback, reliable: false });
                return;
            }
        }
        let _ = self.shared.out_small.send(Out::Small { wire, reliable: false });
    }

    pub fn path(&self) -> PathKind {
        match &*self.shared.direct.lock().unwrap() {
            Some(d) if d.lan => PathKind::DirectLan,
            Some(_) => PathKind::Direct,
            None => PathKind::Relay,
        }
    }

    /// Round-trip estimate of the direct path, if any.
    pub fn direct_rtt_ms(&self) -> Option<f32> {
        self.shared.direct.lock().unwrap().as_ref().map(|d| d.conn.rtt().as_secs_f32() * 1000.0)
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Relaxed)
    }

    /// Say goodbye and tear everything down.
    pub fn close(&self, reason: &str) {
        if self.is_closed() {
            return;
        }
        self.send(&Msg::Bye { reason: reason.to_string() });
        let shared = self.shared.clone();
        let reason = reason.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            shared.close(&reason);
        });
    }

    /// Try to bring up a direct QUIC path in the background. Both ends call this
    /// once authentication has succeeded.
    pub fn start_direct(&self) {
        let shared = self.shared.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::p2p::run(shared).await {
                info!("direct path not available: {e:#}");
            }
        });
    }
}

impl Shared {
    pub(crate) fn close(&self, reason: &str) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        info!("session closed: {reason}");
        let _ = self.in_tx.send(Incoming::Closed(reason.to_string()));
        if let Some(d) = self.direct.lock().unwrap().take() {
            d.conn.close(0u32.into(), b"bye");
        }
        let relay = self.relay.clone();
        tokio::spawn(async move { relay.close().await });
    }

    /// Seals a reliable message, or refuses one too big for the relay before
    /// it takes a sequence number, so the other end never waits for it.
    pub(crate) fn seal_msg(&self, m: &Msg) -> Option<Vec<u8>> {
        let body = m.encode();
        if body.len() > MAX_MSG {
            warn!("not sending a message of {} MiB: the relay takes 32 MiB at most", body.len() >> 20);
            return None;
        }
        let seq = self.send_seq.fetch_add(1, Ordering::Relaxed);
        Some(self.sealer.seal(class::MSG, &[&seq.to_le_bytes(), &body]))
    }

    pub(crate) fn send_reliable(&self, m: &Msg) {
        if let Some(wire) = self.seal_msg(m) {
            let _ = self.out_small.send(Out::Small { wire, reliable: true });
        }
    }

    pub(crate) fn notify(&self, i: Incoming) {
        let _ = self.in_tx.send(i);
    }

    /// Decrypt and dispatch one wire packet from any path.
    pub(crate) fn handle_wire(&self, wire: Vec<u8>) -> bool {
        self.handle_wire_at(wire, 0)
    }

    /// Decrypt and dispatch a wire packet starting at `offset` in `wire`,
    /// avoiding any memmove when unwrapping length/crypto/video headers.
    pub(crate) fn handle_wire_at(&self, wire: Vec<u8>, offset: usize) -> bool {
        let (cls, body) = match self.opener.open_at(wire, offset) {
            Ok(v) => v,
            Err(e) => {
                debug!("dropping packet: {e}");
                return false;
            }
        };
        match cls {
            class::MSG => {
                if body.len() < 4 {
                    return true;
                }
                let seq = u32::from_le_bytes(body[..4].try_into().unwrap());
                let m = Msg::decode(&body[4..]).map_err(|e| warn!("skipping a message this version can't read: {e}")).ok();
                let ready = self.reorder.lock().unwrap().push(seq, m);
                for m in ready {
                    self.deliver(m);
                }
            }
            class::DGRAM => {
                if let Ok(m) = Msg::decode(&body) {
                    self.deliver(m);
                }
            }
            class::VIDEO => {
                if let Ok((h, _)) = VideoHeader::read(&body) {
                    let payload = body.slice(VideoHeader::LEN..);
                    let _ = self.in_tx.send(Incoming::Video(h, payload));
                }
            }
            class::AUDIO => {
                if let Ok((h, _)) = AudioHeader::read(&body) {
                    let payload = body.slice(AudioHeader::LEN..);
                    let _ = self.in_tx.send(Incoming::Audio(h, payload));
                }
            }
            class::MIC if self.role == Role::Host => {
                if let Ok((h, _)) = AudioHeader::read(&body) {
                    let payload = body.slice(AudioHeader::LEN..);
                    let _ = self.in_tx.send(Incoming::Mic(h, payload));
                }
            }
            class::CAMERA if self.role == Role::Host => {
                if let Ok((h, _)) = VideoHeader::read(&body) {
                    let payload = body.slice(VideoHeader::LEN..);
                    let _ = self.in_tx.send(Incoming::Camera(h, payload));
                }
            }
            class::DISPLAY_VIDEO if self.role == Role::Client => {
                if body.len() > 1 {
                    if let Ok((h, _)) = VideoHeader::read(&body[1..]) {
                        let payload = body.slice(1 + VideoHeader::LEN..);
                        let _ = self.in_tx.send(Incoming::DisplayVideo(body[0], h, payload));
                    }
                }
            }
            _ => {}
        }
        true
    }

    fn deliver(&self, m: Msg) {
        match m {
            Msg::Candidates { .. } => {
                let _ = self.p2p_tx.send(m);
            }
            Msg::Bye { reason } => self.close(if reason.is_empty() { "The remote side disconnected" } else { &reason }),
            m => {
                let _ = self.in_tx.send(Incoming::Msg(m));
            }
        }
    }

    pub(crate) fn current_direct(&self) -> Option<DirectPath> {
        self.direct.lock().unwrap().clone()
    }

    pub(crate) fn drop_direct(&self, conn: &quinn::Connection) {
        let mut d = self.direct.lock().unwrap();
        if d.as_ref().map(|p| p.conn.stable_id() == conn.stable_id()).unwrap_or(false) {
            *d = None;
            drop(d);
            info!("direct path lost, falling back to relay");
            if !self.closed.load(Ordering::Relaxed) {
                let _ = self.in_tx.send(Incoming::Path(PathKind::Relay));
            }
        }
    }

    async fn write_small(&self, items: Vec<Out>) {
        if let Some(d) = self.current_direct() {
            let max_dgram = d.conn.max_datagram_size().unwrap_or(0);
            let mut framed: Vec<u8> = Vec::new();
            for o in items {
                if let Out::Small { wire, reliable } = o {
                    if !reliable && wire.len() <= max_dgram {
                        if d.conn.send_datagram(wire.into()).is_err() {
                            self.drop_direct(&d.conn);
                        }
                    } else {
                        framed.extend_from_slice(&(wire.len() as u32).to_le_bytes());
                        framed.extend_from_slice(&wire);
                    }
                }
            }
            if !framed.is_empty() {
                let mut s = d.ctrl.lock().await;
                if s.write_all(&framed).await.is_err() {
                    drop(s);
                    self.drop_direct(&d.conn);
                    for msg in relay_batches(framed) {
                        let _ = self.relay.send_binary(msg).await;
                    }
                }
            }
            return;
        }
        let mut framed = Vec::new();
        for o in items {
            if let Out::Small { wire, .. } = o {
                framed.extend_from_slice(&(wire.len() as u32).to_le_bytes());
                framed.extend_from_slice(&wire);
            }
        }
        for msg in relay_batches(framed) {
            if self.relay.send_binary(msg).await.is_err() {
                if self.current_direct().is_none() {
                    self.close("The connection to the relay was lost");
                }
                return;
            }
        }
    }

    async fn write_video(&self, wire: Vec<u8>) {
        if let Some(d) = self.current_direct() {
            let conn = d.conn.clone();
            let shared_conn = conn.clone();
            // One unidirectional stream per frame: a lost packet only delays
            // that frame, never the control stream. Each frame ranks below the
            // one before it, so frames finish in the order they were sent
            // instead of a small one overtaking a large one.
            let seq = self.video_seq.fetch_add(1, Ordering::Relaxed);
            match conn.open_uni().await {
                Ok(mut s) => {
                    let _ = s.set_priority(-1 - (seq % 1_000_000_000) as i32);
                    tokio::spawn(async move {
                        if s.write_chunk(Bytes::from(wire)).await.is_ok() {
                            let _ = s.finish();
                        }
                        drop(shared_conn);
                    });
                }
                Err(_) => {
                    self.drop_direct(&conn);
                    let mut msg = Vec::with_capacity(wire.len() + 4);
                    msg.extend_from_slice(&(wire.len() as u32).to_le_bytes());
                    msg.extend_from_slice(&wire);
                    let _ = self.relay.send_binary(msg).await;
                }
            }
            return;
        }
        let mut msg = Vec::with_capacity(wire.len() + 4);
        msg.extend_from_slice(&(wire.len() as u32).to_le_bytes());
        msg.extend_from_slice(&wire);
        if self.relay.send_binary(msg).await.is_err() && self.current_direct().is_none() {
            self.close("The connection to the relay was lost");
        }
    }
}

async fn writer(shared: Arc<Shared>, mut small: mpsc::UnboundedReceiver<Out>, mut video: mpsc::Receiver<Out>) {
    loop {
        tokio::select! {
            biased;
            o = small.recv() => {
                let Some(o) = o else { break };
                let mut items = vec![o];
                while items.len() < 64 {
                    match small.try_recv() {
                        Ok(x) => items.push(x),
                        Err(_) => break,
                    }
                }
                shared.write_small(items).await;
            }
            o = video.recv() => {
                let Some(Out::Video(wire)) = o else { break };
                shared.write_video(wire).await;
            }
        }
        if shared.closed.load(Ordering::Relaxed) {
            break;
        }
    }
}

/// Cut a run of length-prefixed packets into relay messages of at most
/// `RELAY_BATCH` bytes (a single bigger packet goes alone).
fn relay_batches(framed: Vec<u8>) -> Vec<Vec<u8>> {
    if framed.len() <= RELAY_BATCH {
        return vec![framed];
    }
    let mut out = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut i = 0;
    while i + 4 <= framed.len() {
        let n = u32::from_le_bytes(framed[i..i + 4].try_into().unwrap()) as usize;
        let end = (i + 4 + n).min(framed.len());
        if !cur.is_empty() && cur.len() + (end - i) > RELAY_BATCH {
            out.push(std::mem::take(&mut cur));
        }
        cur.extend_from_slice(&framed[i..end]);
        i = end;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Split a relay message into its length-prefixed wire packets.
fn split_frames(mut b: Vec<u8>) -> Vec<Vec<u8>> {
    if b.len() >= 4 {
        let n = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
        if n + 4 == b.len() {
            b.drain(..4);
            return vec![b];
        }
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= b.len() {
        let n = u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize;
        if n > MAX_PACKET || i + 4 + n > b.len() {
            break;
        }
        out.push(b[i + 4..i + 4 + n].to_vec());
        i += 4 + n;
    }
    out
}

async fn relay_reader(shared: Arc<Shared>, mut rx: WsReceiver) {
    while let Some(m) = rx.recv().await {
        match m {
            WsIn::Binary(b) => {
                // Single-packet fast path (every video frame): decrypt in place
                // at offset 4 without memmoving the entire frame.
                if b.len() >= 4 {
                    let n = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
                    if n + 4 == b.len() {
                        let _ = shared.handle_wire_at(b, 4);
                        continue;
                    }
                }
                for wire in split_frames(b) {
                    let _ = shared.handle_wire(wire);
                }
            }
            WsIn::Text(t) => {
                if let Some(n) = Notice::parse(&t) {
                    if n.t == "peer_closed" {
                        shared.close("The remote side disconnected");
                        break;
                    }
                }
            }
            WsIn::Closed(reason) => {
                debug!("relay socket closed: {reason}");
                if shared.current_direct().is_none() {
                    shared.close("The connection to the relay was lost");
                }
                break;
            }
        }
    }
}

/// Read length-prefixed wire packets from a direct control stream.
pub(crate) async fn read_ctrl_stream(shared: Arc<Shared>, conn: quinn::Connection, mut recv: quinn::RecvStream) {
    let mut len_buf = [0u8; 4];
    loop {
        if recv.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let n = u32::from_le_bytes(len_buf) as usize;
        if n > MAX_PACKET {
            break;
        }
        let mut wire = vec![0u8; n];
        if recv.read_exact(&mut wire).await.is_err() {
            break;
        }
        let _ = shared.handle_wire(wire);
    }
    shared.drop_direct(&conn);
}

pub(crate) fn spawn_direct_readers(shared: Arc<Shared>, conn: quinn::Connection) {
    let s = shared.clone();
    let c = conn.clone();
    tokio::spawn(async move {
        loop {
            match c.accept_uni().await {
                Ok(mut r) => {
                    let s2 = s.clone();
                    tokio::spawn(async move {
                        if let Ok(wire) = r.read_to_end(MAX_PACKET).await {
                            let _ = s2.handle_wire(wire);
                        }
                    });
                }
                Err(_) => break,
            }
        }
        s.drop_direct(&c);
    });
    let s = shared;
    let c = conn;
    tokio::spawn(async move {
        loop {
            match c.read_datagram().await {
                Ok(d) => {
                    let _ = s.handle_wire(Vec::from(d));
                }
                Err(_) => break,
            }
        }
        s.drop_direct(&c);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_message_does_not_stall_the_rest() {
        let mut r = Reorder { next: 0, buf: BTreeMap::new() };
        assert_eq!(r.push(1, Some(Msg::TunnelEof)), vec![]);
        // seq 0 came from a newer peer and couldn't be decoded.
        assert_eq!(r.push(0, None), vec![Msg::TunnelEof]);
        assert_eq!(r.push(2, Some(Msg::DirectReady)), vec![Msg::DirectReady]);
    }

    #[test]
    fn relay_batches_stay_under_the_limit() {
        let mut framed = Vec::new();
        for i in 0..100u8 {
            let wire = vec![i; 30_000];
            framed.extend_from_slice(&(wire.len() as u32).to_le_bytes());
            framed.extend_from_slice(&wire);
        }
        let total = framed.len();
        let batches = relay_batches(framed);
        assert!(batches.len() > 1);
        assert!(batches.iter().all(|b| b.len() <= RELAY_BATCH));
        assert_eq!(batches.iter().map(Vec::len).sum::<usize>(), total);
        let packets: Vec<Vec<u8>> = batches.into_iter().flat_map(split_frames).collect();
        assert_eq!(packets.len(), 100);
        assert!(packets.iter().enumerate().all(|(i, p)| p.len() == 30_000 && p[0] == i as u8));
    }
}
