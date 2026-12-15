//! PC audio: Opus at 48 kHz stereo in 10 ms packets, and the player-side
//! jitter buffer. libopus here is a pure-Rust translation, so both
//! platforms build it without a C toolchain.

use std::collections::VecDeque;

use unsafe_libopus as opus;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Samples per channel in one packet (10 ms).
pub const FRAME: usize = 480;
/// Largest Opus frame, per channel (120 ms).
const MAX_FRAME: usize = 5760;

pub struct Encoder(*mut opus::OpusEncoder);

// The encoder is only ever used from one thread at a time.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(bitrate: i32) -> Option<Encoder> {
        let mut err = 0;
        let st = unsafe {
            opus::opus_encoder_create(SAMPLE_RATE as i32, CHANNELS as i32, opus::OPUS_APPLICATION_RESTRICTED_LOWDELAY, &mut err)
        };
        if st.is_null() || err != opus::OPUS_OK {
            return None;
        }
        unsafe {
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_BITRATE_REQUEST, bitrate);
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_COMPLEXITY_REQUEST, 6i32);
        }
        Some(Encoder(st))
    }

    /// For the Mac's microphone: speech, one channel on the wire (the
    /// decoder still gives stereo), with in-band error correction so a lost
    /// packet is rebuilt from the next one.
    pub fn new_voice(bitrate: i32) -> Option<Encoder> {
        let mut err = 0;
        let st = unsafe { opus::opus_encoder_create(SAMPLE_RATE as i32, CHANNELS as i32, opus::OPUS_APPLICATION_VOIP, &mut err) };
        if st.is_null() || err != opus::OPUS_OK {
            return None;
        }
        unsafe {
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_BITRATE_REQUEST, bitrate);
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_COMPLEXITY_REQUEST, 8i32);
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_FORCE_CHANNELS_REQUEST, 1i32);
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_INBAND_FEC_REQUEST, 1i32);
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_PACKET_LOSS_PERC_REQUEST, 10i32);
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_SIGNAL_REQUEST, opus::OPUS_SIGNAL_VOICE);
        }
        Some(Encoder(st))
    }

    /// Encode one packet: `FRAME` interleaved stereo samples.
    pub fn encode(&mut self, pcm: &[f32]) -> Option<Vec<u8>> {
        if pcm.len() != FRAME * CHANNELS {
            return None;
        }
        let mut out = vec![0u8; 1275];
        let n = unsafe { opus::opus_encode_float(self.0, pcm.as_ptr(), FRAME as i32, out.as_mut_ptr(), out.len() as i32) };
        if n <= 0 {
            return None;
        }
        out.truncate(n as usize);
        Some(out)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { opus::opus_encoder_destroy(self.0) }
    }
}

pub struct Decoder {
    st: *mut opus::OpusDecoder,
    pcm: Vec<f32>,
    next_seq: Option<u32>,
}

unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Option<Decoder> {
        let mut err = 0;
        let st = unsafe { opus::opus_decoder_create(SAMPLE_RATE as i32, CHANNELS as i32, &mut err) };
        if st.is_null() || err != opus::OPUS_OK {
            return None;
        }
        Some(Decoder { st, pcm: vec![0.0; MAX_FRAME * CHANNELS], next_seq: None })
    }

    fn run(&mut self, packet: Option<&[u8]>, out: &mut Vec<f32>) -> bool {
        let (ptr, len, frame) = match packet {
            Some(p) => (p.as_ptr(), p.len() as i32, MAX_FRAME as i32),
            None => (std::ptr::null(), 0, FRAME as i32),
        };
        let n = unsafe { opus::opus_decode_float(self.st, ptr, len, self.pcm.as_mut_ptr(), frame, 0) };
        if n <= 0 {
            return false;
        }
        out.extend_from_slice(&self.pcm[..n as usize * CHANNELS]);
        true
    }

    fn run_fec(&mut self, packet: &[u8], out: &mut Vec<f32>) -> bool {
        let n = unsafe {
            opus::opus_decode_float(self.st, packet.as_ptr(), packet.len() as i32, self.pcm.as_mut_ptr(), FRAME as i32, 1)
        };
        if n <= 0 {
            return false;
        }
        out.extend_from_slice(&self.pcm[..n as usize * CHANNELS]);
        true
    }

    /// Decode packet `seq` into interleaved stereo samples appended to `out`.
    /// Short gaps are concealed; late or repeated packets are dropped.
    pub fn decode(&mut self, seq: u32, packet: &[u8], out: &mut Vec<f32>) -> bool {
        if let Some(next) = self.next_seq {
            let gap = seq.wrapping_sub(next);
            if gap > u32::MAX / 2 {
                return false;
            }
            if (1..=3).contains(&gap) {
                // The packet before this one is gone: rebuild it from the
                // error-correction data in this one when there is some.
                for _ in 0..gap - 1 {
                    self.run(None, out);
                }
                if !self.run_fec(packet, out) {
                    self.run(None, out);
                }
            }
        }
        self.next_seq = Some(seq.wrapping_add(1));
        self.run(Some(packet), out)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { opus::opus_decoder_destroy(self.st) }
    }
}

/// Holds decoded audio between the network and the output device. Starts
/// playing once a little audio is queued and trims itself so latency
/// stays bounded when the two clocks drift.
pub struct JitterBuffer {
    buf: VecDeque<f32>,
    playing: bool,
    pub underruns: u64,
    pub trimmed_frames: u64,
    pub played_frames: u64,
}

const fn samples(ms: usize) -> usize {
    ms * SAMPLE_RATE as usize / 1000 * CHANNELS
}

impl JitterBuffer {
    const START: usize = samples(30);
    const MAX: usize = samples(120);
    const TRIM_TO: usize = samples(50);

    pub fn new() -> JitterBuffer {
        JitterBuffer { buf: VecDeque::with_capacity(Self::MAX * 2), playing: false, underruns: 0, trimmed_frames: 0, played_frames: 0 }
    }

    pub fn push(&mut self, pcm: &[f32]) {
        self.buf.extend(pcm.iter().copied());
        if self.buf.len() > Self::MAX {
            let drop = (self.buf.len() - Self::TRIM_TO) / CHANNELS * CHANNELS;
            self.buf.drain(..drop);
            self.trimmed_frames += (drop / CHANNELS) as u64;
        }
    }

    pub fn buffered_ms(&self) -> f32 {
        (self.buf.len() / CHANNELS) as f32 * 1000.0 / SAMPLE_RATE as f32
    }

    /// Fill both channels; returns how many frames held real audio.
    pub fn pull(&mut self, left: &mut [f32], right: &mut [f32]) -> usize {
        let frames = left.len().min(right.len());
        if !self.playing && self.buf.len() >= Self::START {
            self.playing = true;
        }
        let n = if self.playing { frames.min(self.buf.len() / CHANNELS) } else { 0 };
        for i in 0..n {
            left[i] = self.buf.pop_front().unwrap_or(0.0);
            right[i] = self.buf.pop_front().unwrap_or(0.0);
        }
        left[n..frames].fill(0.0);
        right[n..frames].fill(0.0);
        if self.playing && n < frames {
            self.playing = false;
            self.underruns += 1;
        }
        self.played_frames += n as u64;
        n
    }
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// A quiet 440 Hz beep (200 ms every second), for the synthetic host.
pub struct TestTone {
    n: u64,
}

impl TestTone {
    pub fn new() -> TestTone {
        TestTone { n: 0 }
    }

    pub fn frame(&mut self) -> Vec<f32> {
        let mut out = Vec::with_capacity(FRAME * CHANNELS);
        for _ in 0..FRAME {
            let t = self.n as f32 / SAMPLE_RATE as f32;
            let on = self.n % (SAMPLE_RATE as u64) < (SAMPLE_RATE as u64) / 5;
            let v = if on { (t * 440.0 * std::f32::consts::TAU).sin() * 0.1 } else { 0.0 };
            out.push(v);
            out.push(v);
            self.n += 1;
        }
        out
    }
}

impl Default for TestTone {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_conceal() {
        let mut enc = Encoder::new(128_000).unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut tone = TestTone::new();
        let mut out = Vec::new();
        for seq in 0..50u32 {
            let pkt = enc.encode(&tone.frame()).unwrap();
            if seq == 20 {
                continue; // lost
            }
            assert!(dec.decode(seq, &pkt, &mut out));
        }
        assert_eq!(out.len(), 50 * FRAME * CHANNELS);
        let energy: f32 = out.iter().map(|s| s * s).sum();
        assert!(energy > 1.0, "decoded audio is silent");
        // Late packet is ignored.
        let pkt = enc.encode(&tone.frame()).unwrap();
        assert!(!dec.decode(10, &pkt, &mut out));
    }

    #[test]
    fn voice_recovers_a_lost_packet() {
        let mut enc = Encoder::new_voice(32_000).unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut tone = TestTone::new();
        let mut out = Vec::new();
        for seq in 0..100u32 {
            let pkt = enc.encode(&tone.frame()).unwrap();
            assert!(pkt.len() < 200, "voice packets stay small: {}", pkt.len());
            if seq == 60 {
                continue;
            }
            assert!(dec.decode(seq, &pkt, &mut out));
        }
        assert_eq!(out.len(), 100 * FRAME * CHANNELS);
    }

    #[test]
    fn jitter_buffer_bounds() {
        let mut jb = JitterBuffer::new();
        let mut l = vec![0.0; 256];
        let mut r = vec![0.0; 256];
        jb.push(&vec![0.5; samples(10)]);
        assert_eq!(jb.pull(&mut l, &mut r), 0, "waits for 30 ms before starting");
        jb.push(&vec![0.5; samples(30)]);
        assert_eq!(jb.pull(&mut l, &mut r), 256);
        assert_eq!(l[0], 0.5);
        jb.push(&vec![0.5; samples(200)]);
        assert!(jb.buffered_ms() <= 120.0);
        assert!(jb.trimmed_frames > 0);
    }
}
