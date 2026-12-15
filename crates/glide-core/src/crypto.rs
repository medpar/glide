//! Device identity, Noise XX handshake, packet sealing and SPAKE2 pairing.
//!
//! Every packet is end-to-end encrypted with ChaCha20-Poly1305 using keys from
//! a Noise XX handshake. Nonces are explicit (sent with each packet) so packets
//! can travel over unordered datagrams or switch between relay and direct paths.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use bytes::Bytes;
use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
use hmac::{Hmac, Mac};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use sha2::Sha256;

pub const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"glide/1";

/// Long-lived device identity: an X25519 key for Noise and an Ed25519 key for
/// signing requests to the rendezvous server.
#[derive(Clone)]
pub struct Identity {
    pub noise_secret: [u8; 32],
    pub noise_public: [u8; 32],
    pub sign: SigningKey,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity").field("noise_public", &B64.encode(self.noise_public)).finish()
    }
}

impl Identity {
    pub fn generate() -> Identity {
        let kp = snow::Builder::new(NOISE_PARAMS.parse().unwrap())
            .generate_keypair()
            .expect("noise keypair");
        let mut noise_secret = [0u8; 32];
        let mut noise_public = [0u8; 32];
        noise_secret.copy_from_slice(&kp.private);
        noise_public.copy_from_slice(&kp.public);
        let sign = SigningKey::generate(&mut rand::rngs::OsRng);
        Identity { noise_secret, noise_public, sign }
    }

    /// 64 bytes: noise secret ‖ ed25519 seed.
    pub fn to_bytes(&self) -> [u8; 64] {
        let mut out = [0u8; 64];
        out[..32].copy_from_slice(&self.noise_secret);
        out[32..].copy_from_slice(&self.sign.to_bytes());
        out
    }

    pub fn from_bytes(b: &[u8]) -> Result<Identity> {
        if b.len() != 64 {
            bail!("identity must be 64 bytes");
        }
        let mut noise_secret = [0u8; 32];
        noise_secret.copy_from_slice(&b[..32]);
        let noise_public = x25519_public(&noise_secret);
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&b[32..]);
        Ok(Identity { noise_secret, noise_public, sign: SigningKey::from_bytes(&seed) })
    }

    pub fn sign_public_b64(&self) -> String {
        B64.encode(self.sign.verifying_key().to_bytes())
    }

    pub fn noise_public_b64(&self) -> String {
        B64.encode(self.noise_public)
    }

    pub fn sign_b64(&self, msg: &[u8]) -> String {
        B64.encode(self.sign.sign(msg).to_bytes())
    }
}

/// Derive the X25519 public key for a secret (runs a throwaway Noise handshake
/// builder so we do not need a second curve crate).
fn x25519_public(secret: &[u8; 32]) -> [u8; 32] {
    use std::sync::OnceLock;
    // snow does not expose scalar multiplication directly; use its DH via a resolver.
    static RESOLVER: OnceLock<snow::resolvers::DefaultResolver> = OnceLock::new();
    let resolver = RESOLVER.get_or_init(|| snow::resolvers::DefaultResolver);
    use snow::resolvers::CryptoResolver;
    let mut dh = resolver.resolve_dh(&snow::params::DHChoice::Curve25519).expect("x25519");
    dh.set(secret);
    let mut out = [0u8; 32];
    out.copy_from_slice(dh.pubkey());
    out
}

pub fn verify_b64(public_b64: &str, msg: &[u8], sig_b64: &str) -> Result<()> {
    let pk: [u8; 32] = B64.decode(public_b64)?.try_into().map_err(|_| anyhow!("bad key"))?;
    let sig: [u8; 64] = B64.decode(sig_b64)?.try_into().map_err(|_| anyhow!("bad sig"))?;
    VerifyingKey::from_bytes(&pk)?.verify(msg, &ed25519_dalek::Signature::from_bytes(&sig))?;
    Ok(())
}

pub fn b64(data: &[u8]) -> String {
    B64.encode(data)
}

pub fn unb64(s: &str) -> Result<Vec<u8>> {
    Ok(B64.decode(s.trim())?)
}

/// One-way sealed messages (Noise N): anyone with the recipient's public key
/// can seal, only its private key opens. The PC's health report travels
/// through the relay this way, readable only on the release Mac.
const REPORT_PARAMS: &str = "Noise_N_25519_ChaChaPoly_BLAKE2s";
const REPORT_PROLOGUE: &[u8] = b"glide-report-v1";
/// Largest report that fits one Noise message.
pub const REPORT_MAX: usize = 65_535 - 48;

/// (private, public) X25519 keys for sealed reports.
pub fn report_keypair() -> ([u8; 32], [u8; 32]) {
    let kp = snow::Builder::new(REPORT_PARAMS.parse().unwrap()).generate_keypair().expect("x25519 keypair");
    (kp.private.try_into().expect("32 bytes"), kp.public.try_into().expect("32 bytes"))
}

pub fn seal_report(recipient: &[u8; 32], plain: &[u8]) -> Result<Vec<u8>> {
    if plain.len() > REPORT_MAX {
        return Err(anyhow!("report too large"));
    }
    let mut state = snow::Builder::new(REPORT_PARAMS.parse()?)
        .prologue(REPORT_PROLOGUE)
        .remote_public_key(recipient)
        .build_initiator()?;
    let mut out = vec![0u8; plain.len() + 48];
    let n = state.write_message(plain, &mut out)?;
    out.truncate(n);
    Ok(out)
}

pub fn open_report(private: &[u8; 32], sealed: &[u8]) -> Result<Vec<u8>> {
    let mut state = snow::Builder::new(REPORT_PARAMS.parse()?)
        .prologue(REPORT_PROLOGUE)
        .local_private_key(private)
        .build_responder()?;
    let mut out = vec![0u8; sealed.len()];
    let n = state.read_message(sealed, &mut out).map_err(|e| anyhow!("can't open the report: {e}"))?;
    out.truncate(n);
    Ok(out)
}

/// Outcome of a completed handshake.
pub struct HandshakeResult {
    /// Key for packets we send.
    pub tx_key: [u8; 32],
    /// Key for packets we receive.
    pub rx_key: [u8; 32],
    /// Noise handshake hash, used for channel binding during pairing.
    pub hash: [u8; 32],
    /// Peer's static Noise public key.
    pub remote_static: [u8; 32],
}

/// Noise XX handshake driver. The initiator (client) writes message 1 and 3.
pub struct Handshake {
    state: snow::HandshakeState,
    initiator: bool,
}

impl Handshake {
    pub fn new(identity: &Identity, initiator: bool, session_id: &str) -> Result<Handshake> {
        let mut prologue = PROLOGUE.to_vec();
        prologue.extend_from_slice(session_id.as_bytes());
        let b = snow::Builder::new(NOISE_PARAMS.parse()?)
            .local_private_key(&identity.noise_secret)
            .prologue(&prologue);
        let state = if initiator { b.build_initiator()? } else { b.build_responder()? };
        Ok(Handshake { state, initiator })
    }

    pub fn write(&mut self) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; 512];
        let n = self.state.write_message(&[], &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    pub fn read(&mut self, msg: &[u8]) -> Result<()> {
        let mut buf = vec![0u8; 512];
        self.state.read_message(msg, &mut buf).context("noise handshake")?;
        Ok(())
    }

    pub fn is_finished(&self) -> bool {
        self.state.is_handshake_finished()
    }

    pub fn finish(mut self) -> Result<HandshakeResult> {
        if !self.state.is_handshake_finished() {
            bail!("handshake not finished");
        }
        let remote: [u8; 32] = self
            .state
            .get_remote_static()
            .ok_or_else(|| anyhow!("no remote static key"))?
            .try_into()?;
        let hash: [u8; 32] = self.state.get_handshake_hash().try_into()?;
        let (c1, c2) = self.state.dangerously_get_raw_split();
        let (tx_key, rx_key) = if self.initiator { (c1, c2) } else { (c2, c1) };
        Ok(HandshakeResult { tx_key, rx_key, hash, remote_static: remote })
    }
}

fn nonce_bytes(n: u64) -> [u8; 12] {
    let mut b = [0u8; 12];
    b[4..].copy_from_slice(&n.to_le_bytes());
    b
}

/// Encrypts outgoing packets: wire = nonce(8, LE) ‖ ciphertext ‖ tag(16).
/// Uses ring's SIMD-accelerated RFC 8439 ChaCha20-Poly1305 (NEON / AVX2).
pub struct Sealer {
    cipher: LessSafeKey,
    counter: AtomicU64,
}

impl Sealer {
    pub fn new(key: &[u8; 32]) -> Sealer {
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, key).expect("chacha20poly1305 key");
        Sealer { cipher: LessSafeKey::new(unbound), counter: AtomicU64::new(1) }
    }

    /// Seal `class ‖ parts…` into a single wire packet.
    pub fn seal(&self, class: u8, parts: &[&[u8]]) -> Vec<u8> {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        let body_len: usize = 1 + parts.iter().map(|p| p.len()).sum::<usize>();
        let mut out = Vec::with_capacity(8 + body_len + 16);
        out.extend_from_slice(&n.to_le_bytes());
        out.push(class);
        for p in parts {
            out.extend_from_slice(p);
        }
        let tag = self
            .cipher
            .seal_in_place_separate_tag(Nonce::assume_unique_for_key(nonce_bytes(n)), Aad::empty(), &mut out[8..])
            .expect("chacha20poly1305 encrypt");
        out.extend_from_slice(tag.as_ref());
        out
    }
}

/// Sliding replay window over 4096 nonces.
struct ReplayWindow {
    top: u64,
    bits: [u64; 64],
}

impl ReplayWindow {
    const SIZE: u64 = 4096;

    fn check_and_set(&mut self, n: u64) -> bool {
        if n == 0 {
            return false;
        }
        if n > self.top {
            let shift = n - self.top;
            if shift >= Self::SIZE {
                self.bits = [0; 64];
            } else {
                for i in (self.top + 1)..=n {
                    let idx = (i % Self::SIZE) as usize;
                    self.bits[idx / 64] &= !(1u64 << (idx % 64));
                }
            }
            self.top = n;
        } else if self.top - n >= Self::SIZE {
            return false;
        }
        let idx = (n % Self::SIZE) as usize;
        let bit = 1u64 << (idx % 64);
        if self.bits[idx / 64] & bit != 0 {
            return false;
        }
        self.bits[idx / 64] |= bit;
        true
    }
}

/// Decrypts incoming packets and rejects replays.
pub struct Opener {
    cipher: LessSafeKey,
    window: Mutex<ReplayWindow>,
}

impl Opener {
    pub fn new(key: &[u8; 32]) -> Opener {
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, key).expect("chacha20poly1305 key");
        Opener {
            cipher: LessSafeKey::new(unbound),
            window: Mutex::new(ReplayWindow { top: 0, bits: [0; 64] }),
        }
    }

    /// Returns (class, body). Consumes the wire buffer to decrypt in place.
    pub fn open(&self, wire: Vec<u8>) -> Result<(u8, Vec<u8>)> {
        let (class, b) = self.open_at(wire, 0)?;
        Ok((class, b.to_vec()))
    }

    /// Decrypts a wire packet starting at `offset` in `wire` without shifting
    /// the remaining payload bytes (`Bytes::slice` is an O(1) pointer bump).
    pub fn open_at(&self, mut wire: Vec<u8>, offset: usize) -> Result<(u8, Bytes)> {
        if wire.len() < offset + 8 + 1 + 16 {
            bail!("short packet");
        }
        let n = u64::from_le_bytes(wire[offset..offset + 8].try_into()?);
        let tag_at = wire.len() - 16;
        self.cipher
            .open_in_place(Nonce::assume_unique_for_key(nonce_bytes(n)), Aad::empty(), &mut wire[offset + 8..])
            .map_err(|_| anyhow!("packet authentication failed"))?;
        if !self.window.lock().unwrap().check_and_set(n) {
            bail!("replayed packet");
        }
        let class = wire[offset + 8];
        let body = Bytes::from(wire).slice(offset + 9..tag_at);
        Ok((class, body))
    }
}

// ---------------------------------------------------------------------------
// Pairing: SPAKE2 over the encrypted channel, bound to the Noise handshake hash.
// ---------------------------------------------------------------------------

type HmacSha256 = Hmac<Sha256>;

pub struct PairingState(spake2::Spake2<spake2::Ed25519Group>);

/// Begin pairing with `password`. Returns our state and the message to send.
pub fn pair_start(password: &str) -> (PairingState, Vec<u8>) {
    let normalized = password.trim();
    let (s, msg) = spake2::Spake2::<spake2::Ed25519Group>::start_symmetric(
        &spake2::Password::new(normalized.as_bytes()),
        &spake2::Identity::new(b"glide-pair-v1"),
    );
    (PairingState(s), msg)
}

pub fn pair_finish(state: PairingState, peer_msg: &[u8]) -> Result<Vec<u8>> {
    state.0.finish(peer_msg).map_err(|e| anyhow!("pairing failed: {e:?}"))
}

/// Key-confirmation MAC. `role` is b"client" or b"host".
pub fn pair_mac(key: &[u8], role: &[u8], handshake_hash: &[u8; 32]) -> Vec<u8> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("hmac key");
    mac.update(b"glide-pair-confirm");
    mac.update(role);
    mac.update(handshake_hash);
    mac.finalize().into_bytes().to_vec()
}

pub fn pair_verify(key: &[u8], role: &[u8], handshake_hash: &[u8; 32], tag: &[u8]) -> bool {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("hmac key");
    mac.update(b"glide-pair-confirm");
    mac.update(role);
    mac.update(handshake_hash);
    mac.verify_slice(tag).is_ok()
}

/// Short, readable fingerprint of a static key for UI display.
pub fn fingerprint(key: &[u8]) -> String {
    use sha2::Digest;
    let d = Sha256::digest(key);
    d[..6].iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_reports() {
        let (private, public) = report_keypair();
        let sealed = seal_report(&public, b"{\"ok\":true}").unwrap();
        assert_eq!(open_report(&private, &sealed).unwrap(), b"{\"ok\":true}");
        let mut bad = sealed.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(open_report(&private, &bad).is_err());
        let (other, _) = report_keypair();
        assert!(open_report(&other, &sealed).is_err());
        assert!(seal_report(&public, &vec![b'x'; REPORT_MAX]).is_ok());
        assert!(seal_report(&public, &vec![b'x'; REPORT_MAX + 1]).is_err());
    }

    #[test]
    fn identity_roundtrip() {
        let id = Identity::generate();
        let id2 = Identity::from_bytes(&id.to_bytes()).unwrap();
        assert_eq!(id.noise_public, id2.noise_public);
        let sig = id.sign_b64(b"hello");
        verify_b64(&id2.sign_public_b64(), b"hello", &sig).unwrap();
    }

    fn handshake_pair() -> (HandshakeResult, HandshakeResult, Identity, Identity) {
        let a = Identity::generate();
        let b = Identity::generate();
        let mut i = Handshake::new(&a, true, "sid").unwrap();
        let mut r = Handshake::new(&b, false, "sid").unwrap();
        let m1 = i.write().unwrap();
        r.read(&m1).unwrap();
        let m2 = r.write().unwrap();
        i.read(&m2).unwrap();
        let m3 = i.write().unwrap();
        r.read(&m3).unwrap();
        (i.finish().unwrap(), r.finish().unwrap(), a, b)
    }

    #[test]
    fn handshake_and_packets() {
        let (ci, cr, a, b) = handshake_pair();
        assert_eq!(ci.remote_static, b.noise_public);
        assert_eq!(cr.remote_static, a.noise_public);
        assert_eq!(ci.hash, cr.hash);
        let s = Sealer::new(&ci.tx_key);
        let o = Opener::new(&cr.rx_key);
        let w = s.seal(7, &[b"abc", b"def"]);
        let replay = w.clone();
        let (class, body) = o.open(w).unwrap();
        assert_eq!(class, 7);
        assert_eq!(body, b"abcdef");
        assert!(o.open(replay).is_err());
        // Out of order delivery within the window is fine.
        let w1 = s.seal(1, &[b"1"]);
        let w2 = s.seal(1, &[b"2"]);
        assert!(o.open(w2).is_ok());
        assert!(o.open(w1).is_ok());
    }

    #[test]
    fn wire_compatible_with_legacy_chacha20poly1305() {
        use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce as LegacyNonce, aead::AeadInPlace};
        let key = [0x5Au8; 32];
        let legacy = ChaCha20Poly1305::new(&key.into());
        let sealer = Sealer::new(&key);
        let opener = Opener::new(&key);

        // ring seal -> legacy open
        let wire = sealer.seal(3, &[b"glide-", b"compat"]);
        let n = u64::from_le_bytes(wire[..8].try_into().unwrap());
        let mut plain = wire[8..wire.len() - 16].to_vec();
        let tag = chacha20poly1305::Tag::clone_from_slice(&wire[wire.len() - 16..]);
        legacy.decrypt_in_place_detached(LegacyNonce::from_slice(&nonce_bytes(n)), &[], &mut plain, &tag).unwrap();
        assert_eq!(plain, b"\x03glide-compat");

        // legacy seal -> ring open_at (with 4-byte relay length prefix)
        let mut buf = vec![0u8; 4];
        buf.extend_from_slice(&42u64.to_le_bytes());
        buf.push(9);
        buf.extend_from_slice(b"from-old-peer");
        let ltag = legacy.encrypt_in_place_detached(LegacyNonce::from_slice(&nonce_bytes(42)), &[], &mut buf[12..]).unwrap();
        buf.extend_from_slice(&ltag);
        let (cls, body) = opener.open_at(buf, 4).unwrap();
        assert_eq!(cls, 9);
        assert_eq!(&body[..], b"from-old-peer");
    }

    #[test]
    fn pairing() {
        let (ci, cr, _, _) = handshake_pair();
        let (sa, ma) = pair_start("kite 4821");
        let (sb, mb) = pair_start("kite 4821");
        let ka = pair_finish(sa, &mb).unwrap();
        let kb = pair_finish(sb, &ma).unwrap();
        let tag = pair_mac(&ka, b"client", &ci.hash);
        assert!(pair_verify(&kb, b"client", &cr.hash, &tag));

        let (sa, ma) = pair_start("right");
        let (sb, mb) = pair_start("wrong");
        let ka = pair_finish(sa, &mb).unwrap();
        let kb = pair_finish(sb, &ma).unwrap();
        let tag = pair_mac(&ka, b"client", &ci.hash);
        assert!(!pair_verify(&kb, b"client", &cr.hash, &tag));
    }
}
