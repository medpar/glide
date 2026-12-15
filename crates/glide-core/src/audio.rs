//! PC audio and Mac microphone: Opus at 48 kHz in 10 ms packets, out-of-order
//! packet recovery with in-band FEC, and a low-latency zero-click jitter
//! buffer. libopus here is a pure-Rust translation, so both platforms build it
//! without a C toolchain.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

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

    /// For the Mac's microphone: fullband speech, one channel on the wire (the
    /// decoder still gives stereo), with in-band error correction so a lost
    /// packet is rebuilt from the next one, and continuous transmission (DTX
    /// off) so quiet pauses never stall the PC's virtual microphone.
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
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_DTX_REQUEST, 0i32);
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_BANDWIDTH_REQUEST, opus::OPUS_BANDWIDTH_FULLBAND);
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

/// Maximum number of future packets buffered while waiting for one late
/// out-of-order UDP datagram. Keeping this small (2 packets = 20 ms) absorbs
/// Wi-Fi packet reordering with zero extra steady-state delay.
const REORDER_MAX_WAIT_PACKETS: u32 = 2;
/// Release a held future packet if the missing one hasn't arrived within 14 ms.
const REORDER_TIMEOUT: Duration = Duration::from_millis(14);

pub struct Decoder {
    st: *mut opus::OpusDecoder,
    pcm: Vec<f32>,
    next_seq: Option<u32>,
    /// Out-of-order packets ahead of `next_seq`, held briefly so a swapped UDP
    /// datagram plays in order instead of triggering loss concealment.
    pending: BTreeMap<u32, Vec<u8>>,
    gap_since: Option<Instant>,
    pub reordered: u64,
    pub concealed: u64,
}

unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Option<Decoder> {
        let mut err = 0;
        let st = unsafe { opus::opus_decoder_create(SAMPLE_RATE as i32, CHANNELS as i32, &mut err) };
        if st.is_null() || err != opus::OPUS_OK {
            return None;
        }
        Some(Decoder {
            st,
            pcm: vec![0.0; MAX_FRAME * CHANNELS],
            next_seq: None,
            pending: BTreeMap::new(),
            gap_since: None,
            reordered: 0,
            concealed: 0,
        })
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
    /// Slightly out-of-order UDP datagrams are reordered losslessly; genuinely
    /// lost packets are rebuilt via Opus in-band FEC or PLC.
    pub fn decode(&mut self, seq: u32, packet: &[u8], out: &mut Vec<f32>) -> bool {
        let Some(next) = self.next_seq else {
            self.next_seq = Some(seq.wrapping_add(1));
            return self.run(Some(packet), out);
        };
        let gap = seq.wrapping_sub(next);
        if gap > u32::MAX / 2 {
            // Late or duplicate packet behind what we already decoded.
            return false;
        }
        if gap == 0 {
            let ok = self.run(Some(packet), out);
            self.next_seq = Some(seq.wrapping_add(1));
            if !self.pending.is_empty() {
                self.reordered += 1;
            }
            self.drain_ready(out);
            return ok;
        }
        // Large jump (e.g. sender restarted or long network outage): resync cleanly.
        if gap > 8 {
            self.pending.clear();
            self.gap_since = None;
            self.next_seq = Some(seq.wrapping_add(1));
            return self.run(Some(packet), out);
        }
        // Hold future packet briefly to allow an out-of-order datagram to catch up.
        self.pending.entry(seq).or_insert_with(|| packet.to_vec());
        self.gap_since.get_or_insert_with(Instant::now);
        // Once the gap exceeds the small reorder window, conceal/FEC up to the
        // earliest queued packet and drain everything contiguous.
        if gap >= REORDER_MAX_WAIT_PACKETS || self.pending.len() >= REORDER_MAX_WAIT_PACKETS as usize {
            return self.release_gap(out);
        }
        // Packet was accepted and buffered waiting for its immediate predecessor.
        true
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Flush any held out-of-order packets once the reorder wait has elapsed.
    /// Call periodically on the receiver tick (e.g. every 10 ms) so a lost
    /// packet right before a speech pause still resolves via FEC promptly.
    pub fn flush_overdue(&mut self, out: &mut Vec<f32>) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        if self.gap_since.is_some_and(|t| t.elapsed() >= REORDER_TIMEOUT) {
            return self.release_gap(out);
        }
        false
    }

    fn release_gap(&mut self, out: &mut Vec<f32>) -> bool {
        let Some(mut next) = self.next_seq else { return false };
        let Some(first_seq) = self.pending.keys().copied().min_by_key(|s| s.wrapping_sub(next)) else {
            self.gap_since = None;
            return false;
        };
        let gap = first_seq.wrapping_sub(next);
        let Some(first_pkt) = self.pending.remove(&first_seq) else { return false };
        if (1..=3).contains(&gap) {
            for _ in 0..gap - 1 {
                self.run(None, out);
                self.concealed += 1;
            }
            if !self.run_fec(&first_pkt, out) {
                self.run(None, out);
            }
            self.concealed += 1;
        }
        let ok = self.run(Some(&first_pkt), out);
        next = first_seq.wrapping_add(1);
        self.next_seq = Some(next);
        self.drain_ready(out);
        ok
    }

    fn drain_ready(&mut self, out: &mut Vec<f32>) {
        while let Some(next) = self.next_seq {
            let Some(pkt) = self.pending.remove(&next) else { break };
            self.run(Some(&pkt), out);
            self.next_seq = Some(next.wrapping_add(1));
        }
        if self.pending.is_empty() {
            self.gap_since = None;
        } else {
            self.gap_since = Some(Instant::now());
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { opus::opus_decoder_destroy(self.st) }
    }
}

/// Holds decoded audio between the network and the output device. Starts
/// playing once 20 ms is queued, gently tracks oscillator clock drift so
/// latency stays bounded across hours-long calls without audible clicks, and
/// applies short fade-in/out ramps across underruns and emergency trims.
pub struct JitterBuffer {
    buf: VecDeque<f32>,
    playing: bool,
    /// Last output sample per channel, for click-free fade-out on underrun.
    last_l: f32,
    last_r: f32,
    /// Remaining frames of 2 ms fade-in after silence or underrun.
    fade_in_rem: usize,
    /// Smoothed buffer depth (in stereo frames) for gentle clock-drift tracking.
    avg_frames: f32,
    /// Consecutive pushes where smoothed depth stayed above the drift ceiling.
    high_run: u32,
    pub underruns: u64,
    pub trimmed_frames: u64,
    pub played_frames: u64,
}

const fn samples(ms: usize) -> usize {
    ms * SAMPLE_RATE as usize / 1000 * CHANNELS
}

/// 2 ms fade ramp (96 frames at 48 kHz) eliminates clicks at silence edges.
const FADE_FRAMES: usize = 96;
/// 5 ms crossfade (240 frames at 48 kHz) for emergency latency trims.
const XFADE_FRAMES: usize = 240;

impl JitterBuffer {
    /// Priming threshold before playback starts (20 ms = 2 Opus frames).
    const START: usize = samples(20);
    /// Gentle clock-drift ceiling: above 42 ms sustained, drop 1 frame per
    /// packet (0.2%, completely inaudible) until back near 28 ms.
    const DRIFT_HIGH_FRAMES: f32 = (42 * SAMPLE_RATE / 1000) as f32;
    const DRIFT_LOW_FRAMES: f32 = (28 * SAMPLE_RATE / 1000) as f32;
    /// Hard burst ceiling (75 ms) and crossfade trim target (30 ms).
    const MAX: usize = samples(75);
    const TRIM_TO: usize = samples(30);

    pub fn new() -> JitterBuffer {
        JitterBuffer {
            buf: VecDeque::with_capacity(Self::MAX * 2),
            playing: false,
            last_l: 0.0,
            last_r: 0.0,
            fade_in_rem: FADE_FRAMES,
            avg_frames: 0.0,
            high_run: 0,
            underruns: 0,
            trimmed_frames: 0,
            played_frames: 0,
        }
    }

    pub fn push(&mut self, pcm: &[f32]) {
        // Gentle clock-drift compensation: if sustained queue depth stays above
        // 42 ms (e.g. Mac and PC clocks drifting by 30 ppm over a long call),
        // resample this packet from N -> N-1 frames (~0.2% speed-up, inaudible)
        // so latency never creeps up to a hard trim.
        let in_frames = pcm.len() / CHANNELS;
        let cur_frames = (self.buf.len() / CHANNELS) as f32;
        self.avg_frames = self.avg_frames * 0.92 + cur_frames * 0.08;
        if self.avg_frames > Self::DRIFT_HIGH_FRAMES {
            self.high_run = self.high_run.saturating_add(1);
        } else if self.avg_frames < Self::DRIFT_LOW_FRAMES {
            self.high_run = 0;
        }
        if self.high_run >= 15 && in_frames >= 64 {
            // 2 frames per 480-frame packet (~0.42% speed-up, inaudible) pulls
            // sustained clock drift back smoothly without any hard trim click.
            let drop_n = 2.min(in_frames / 32).max(1);
            let out_frames = in_frames - drop_n;
            let step = (in_frames - 1) as f32 / (out_frames - 1).max(1) as f32;
            for i in 0..out_frames {
                let pos = i as f32 * step;
                let idx = (pos as usize).min(in_frames - 2);
                let frac = pos - idx as f32;
                let a = idx * 2;
                let b = (idx + 1) * 2;
                self.buf.push_back(pcm[a] + (pcm[b] - pcm[a]) * frac);
                self.buf.push_back(pcm[a + 1] + (pcm[b + 1] - pcm[a + 1]) * frac);
            }
            self.trimmed_frames += drop_n as u64;
        } else {
            self.buf.extend(pcm.iter().copied());
        }

        if self.buf.len() > Self::MAX {
            let drop = (self.buf.len() - Self::TRIM_TO) / CHANNELS * CHANNELS;
            self.crossfade_trim(drop);
            self.trimmed_frames += (drop / CHANNELS) as u64;
            self.high_run = 0;
            self.avg_frames = (self.buf.len() / CHANNELS) as f32;
        }
    }

    /// Drops `drop` samples from the front while crossfading `XFADE_FRAMES`
    /// across the splice so a sudden burst trim produces zero audible click.
    fn crossfade_trim(&mut self, drop: usize) {
        let xfade_samples = (XFADE_FRAMES * CHANNELS).min(drop).min(self.buf.len().saturating_sub(drop));
        if xfade_samples >= CHANNELS * 4 {
            let frames = xfade_samples / CHANNELS;
            let mut head = Vec::with_capacity(xfade_samples);
            for _ in 0..xfade_samples {
                head.push(self.buf.pop_front().unwrap_or(0.0));
            }
            self.buf.drain(..drop - xfade_samples);
            for f in 0..frames {
                let t = (f as f32 + 0.5) / frames as f32;
                let w_old = 1.0 - t;
                let i = f * 2;
                if i + 1 < self.buf.len() {
                    self.buf[i] = head[i] * w_old + self.buf[i] * t;
                    self.buf[i + 1] = head[i + 1] * w_old + self.buf[i + 1] * t;
                }
            }
        } else {
            self.buf.drain(..drop);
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
            self.fade_in_rem = FADE_FRAMES;
        }
        let n = if self.playing { frames.min(self.buf.len() / CHANNELS) } else { 0 };
        for i in 0..n {
            let mut l = self.buf.pop_front().unwrap_or(0.0);
            let mut r = self.buf.pop_front().unwrap_or(0.0);
            if self.fade_in_rem > 0 {
                let done = FADE_FRAMES - self.fade_in_rem;
                let g = (done as f32 + 1.0) / FADE_FRAMES as f32;
                l *= g;
                r *= g;
                self.fade_in_rem -= 1;
            }
            left[i] = l;
            right[i] = r;
            self.last_l = l;
            self.last_r = r;
        }
        if n < frames {
            // Smoothly ramp the last sample to 0 over up to 2 ms so an
            // underrun or speech pause never clicks.
            let rem = frames - n;
            let ramp = if self.last_l != 0.0 || self.last_r != 0.0 { rem.min(FADE_FRAMES) } else { 0 };
            for i in 0..ramp {
                let g = 1.0 - (i as f32 + 1.0) / ramp as f32;
                left[n + i] = self.last_l * g;
                right[n + i] = self.last_r * g;
            }
            if ramp > 0 {
                self.last_l = 0.0;
                self.last_r = 0.0;
            }
            left[n + ramp..frames].fill(0.0);
            right[n + ramp..frames].fill(0.0);
        }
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
        assert_eq!(dec.concealed, 1);
        let energy: f32 = out.iter().map(|s| s * s).sum();
        assert!(energy > 1.0, "decoded audio is silent");
        // Late packet is ignored.
        let pkt = enc.encode(&tone.frame()).unwrap();
        assert!(!dec.decode(10, &pkt, &mut out));
    }

    #[test]
    fn out_of_order_udp_packet_is_reordered_without_loss() {
        let mut enc = Encoder::new_voice(64_000).unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut tone = TestTone::new();
        let pkts: Vec<Vec<u8>> = (0..20).map(|_| enc.encode(&tone.frame()).unwrap()).collect();
        let mut out = Vec::new();
        // Deliver seq 0..9 in order, swap 10 & 11, then 12..19.
        for seq in 0..10u32 {
            assert!(dec.decode(seq, &pkts[seq as usize], &mut out));
        }
        assert!(dec.decode(11, &pkts[11], &mut out));
        assert!(dec.decode(10, &pkts[10], &mut out));
        for seq in 12..20u32 {
            assert!(dec.decode(seq, &pkts[seq as usize], &mut out));
        }
        assert_eq!(out.len(), 20 * FRAME * CHANNELS);
        assert_eq!(dec.reordered, 1);
        assert_eq!(dec.concealed, 0, "reordered packet must not trigger PLC/FEC");
    }

    #[test]
    fn voice_recovers_a_lost_packet() {
        let mut enc = Encoder::new_voice(64_000).unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut tone = TestTone::new();
        let mut out = Vec::new();
        for seq in 0..100u32 {
            let pkt = enc.encode(&tone.frame()).unwrap();
            assert!(pkt.len() < 250, "voice packets stay small: {}", pkt.len());
            if seq == 60 {
                continue;
            }
            assert!(dec.decode(seq, &pkt, &mut out));
        }
        assert_eq!(out.len(), 100 * FRAME * CHANNELS);
    }

    #[test]
    fn jitter_buffer_bounds_and_smooth_edges() {
        let mut jb = JitterBuffer::new();
        let mut l = vec![0.0; 256];
        let mut r = vec![0.0; 256];
        jb.push(&vec![0.5; samples(10)]);
        assert_eq!(jb.pull(&mut l, &mut r), 0, "waits for 20 ms before starting");
        jb.push(&vec![0.5; samples(15)]);
        assert_eq!(jb.pull(&mut l, &mut r), 256);
        // First sample fades in gently instead of jumping from 0 to 0.5.
        assert!(l[0] > 0.0 && l[0] < 0.05, "expected fade-in, got {}", l[0]);
        assert!((l[FADE_FRAMES] - 0.5).abs() < 1e-5);
        jb.push(&vec![0.5; samples(150)]);
        assert!(jb.buffered_ms() <= 75.0);
        assert!(jb.trimmed_frames > 0);
    }

    #[test]
    fn jitter_buffer_clock_drift_stays_bounded_without_hard_trim() {
        let mut jb = JitterBuffer::new();
        // Start with 48 ms queued and sustain steady 10 ms push/pull.
        let pkt = vec![0.25f32; FRAME * CHANNELS];
        for _ in 0..5 {
            jb.push(&pkt);
        }
        let mut l = vec![0.0; FRAME];
        let mut r = vec![0.0; FRAME];
        for _ in 0..500 {
            jb.push(&pkt);
            jb.pull(&mut l, &mut r);
        }
        assert!(jb.buffered_ms() < 36.0, "clock drift should pull queue back down: {} ms", jb.buffered_ms());
        assert_eq!(jb.underruns, 0);
    }

    #[test]
    fn benchmark_voice_pipeline_and_60min_drift() {
        let mut enc = Encoder::new_voice(64_000).unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut pcm_in = vec![0.0f32; FRAME * CHANNELS];
        let mut total_bytes = 0usize;
        let n_pkts = 300u32; // 3 s of 600 Hz + 1800 Hz voice-like speech harmonics
        let mut encoded = Vec::with_capacity(n_pkts as usize);
        let t0 = Instant::now();
        for p in 0..n_pkts {
            for i in 0..FRAME {
                let t = (p as usize * FRAME + i) as f32 / SAMPLE_RATE as f32;
                let s = 0.25 * (t * 600.0 * std::f32::consts::TAU).sin()
                    + 0.15 * (t * 1800.0 * std::f32::consts::TAU).sin();
                pcm_in[i * 2] = s;
                pcm_in[i * 2 + 1] = s;
            }
            let pkt = enc.encode(&pcm_in).unwrap();
            total_bytes += pkt.len();
            encoded.push(pkt);
        }
        let enc_us = t0.elapsed().as_secs_f64() * 1e6 / n_pkts as f64;
        let kbps = total_bytes as f64 * 8.0 / (n_pkts as f64 * 0.01) / 1000.0;

        // Decode with 3% out-of-order swaps and 3% genuine packet loss.
        let mut out = Vec::with_capacity(n_pkts as usize * FRAME * CHANNELS);
        let t1 = Instant::now();
        let mut seq = 0u32;
        while seq < n_pkts {
            if seq % 33 == 15 {
                // Genuine drop (recovered by Opus in-band FEC on next packet).
                seq += 1;
                continue;
            }
            if seq % 33 == 5 && seq + 1 < n_pkts {
                // Swapped UDP datagrams: seq+1 arrives before seq.
                assert!(dec.decode(seq + 1, &encoded[(seq + 1) as usize], &mut out));
                assert!(dec.decode(seq, &encoded[seq as usize], &mut out));
                seq += 2;
                continue;
            }
            assert!(dec.decode(seq, &encoded[seq as usize], &mut out));
            seq += 1;
        }
        let dec_us = t1.elapsed().as_secs_f64() * 1e6 / n_pkts as f64;
        assert_eq!(out.len(), n_pkts as usize * FRAME * CHANNELS);
        assert!(dec.reordered >= 8, "expected reordered packets, got {}", dec.reordered);
        assert_eq!(dec.concealed, 9, "only genuine drops should trigger FEC/PLC");

        // Simulate a 60-minute call with +50 ppm oscillator drift (Mac slightly faster than PC).
        let mut jb = JitterBuffer::new();
        let mut l = vec![0.0f32; FRAME];
        let mut r = vec![0.0f32; FRAME];
        let mut max_buf = 0.0f32;
        let mut max_step = 0.0f32;
        let mut prev_l = 0.0f32;
        let mut drift_acc = 0.0f64;
        // 60 minutes = 360_000 10 ms frames; push a continuous-phase 440 Hz tone.
        let mut sample_n = 0u64;
        let mut pkt = vec![0.0f32; FRAME * CHANNELS];
        let mut next_pkt = |buf: &mut [f32]| {
            for i in 0..FRAME {
                let t = sample_n as f64 / SAMPLE_RATE as f64;
                let s = ((t * 440.0 * std::f64::consts::TAU).sin() * 0.3) as f32;
                buf[i * 2] = s;
                buf[i * 2 + 1] = s;
                sample_n += 1;
            }
        };
        for _ in 0..360_000u32 {
            next_pkt(&mut pkt);
            jb.push(&pkt);
            drift_acc += 50e-6; // +50 ppm extra packets (~18 extra packets/hour)
            if drift_acc >= 1.0 {
                drift_acc -= 1.0;
                next_pkt(&mut pkt);
                jb.push(&pkt);
            }
            jb.pull(&mut l, &mut r);
            max_buf = max_buf.max(jb.buffered_ms());
            for &v in &l {
                max_step = max_step.max((v - prev_l).abs());
                prev_l = v;
            }
        }
        eprintln!(
            "BENCH audio: enc={enc_us:.1}us/10ms dec={dec_us:.1}us/10ms bitrate={kbps:.1}kbps reordered={} concealed={} | 60min +50ppm drift: end={:.1}ms max={:.1}ms underruns={} trimmed={} max_step={:.5}",
            dec.reordered, dec.concealed, jb.buffered_ms(), max_buf, jb.underruns, jb.trimmed_frames, max_step
        );
        assert_eq!(jb.underruns, 0);
        assert!(max_buf <= 55.0, "60-min drift exceeded 55 ms: {max_buf}");
        assert!(max_step < 0.025, "audible click detected in 60-min drift: max_step={max_step}");
    }
}
