//! The media engine contract: the session side (network) talks to an engine
//! (capture + encode + input) through these messages. On Windows the engine
//! runs in a separate agent process inside the user's console session and the
//! messages travel over a named pipe; elsewhere it is an in-process thread.

use glide_core::*;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use tokio::sync::mpsc;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum AgentCmd {
    Start(StartParams),
    Input(InputEvent),
    /// Cumulative: the client has received every frame up to `id`, observed
    /// by the service at `at_us` (monotonic host clock).
    Ack { id: u32, at_us: u64 },
    RequestKeyframe,
    SelectDisplay(u32),
    SetResolution { id: u32, width: u32, height: u32 },
    RestoreResolution { id: u32 },
    Clipboard(Vec<ClipItem>),
    SetClipboardMode(ClipboardMode),
    SetAudio(SoundMode),
    SetMaxBitrate(u32),
    SetPath(bool),
    Unlock(String),
    SecureAttention,
    ConfigureStream {
        resolution: Option<(u32, u32)>,
        scale_percent: u32,
        max_fps: u8,
        full_range: bool,
    },
    SetCapabilities {
        ten_bit: bool,
    },
    Shutdown,
    /// Which of the Mac's devices the PC may use (1.3.0).
    OfferDevices { mic: bool, camera: bool },
    /// The Mac's microphone: one Opus packet.
    Mic { seq: u32, data: Vec<u8> },
    /// The Mac's camera: one H.264 frame.
    Camera { key: bool, data: Vec<u8> },
    /// More virtual monitors beside the main one, one per extra Mac screen.
    ExtraDisplays(Vec<DisplaySpec>),
    /// Input on extra display `display` (1, 2…).
    InputOn { display: u8, event: InputEvent },
    /// The Mac has every frame of extra display `display` up to `id`.
    DisplayAck { display: u8, id: u32 },
    DisplayKeyframe(u8),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum AgentEvent {
    Video { header: [u8; VideoHeader::LEN], data: Vec<u8> },
    Audio { seq: u32, data: Vec<u8> },
    Cursor { id: u64, visible: bool, shape: Option<CursorShape> },
    Clipboard(Vec<ClipItem>),
    HostInfo(HostInfo),
    Stats(HostStats),
    /// The engine stopped by itself (session switch, crash). The session side may reopen it.
    Exited(String),
    /// The PC's virtual microphone and camera changed (1.3.0).
    Devices { mic: DeviceState, camera: DeviceState, camera_format: Option<CameraFormat> },
    /// The camera needs a keyframe from the Mac.
    CameraKeyframe,
    /// A frame of extra display `display` (1, 2…).
    DisplayVideo { display: u8, header: [u8; VideoHeader::LEN], data: Vec<u8> },
    /// Someone at the computer pressed Ctrl three times on its own keyboard:
    /// the session ends (1.4.0).
    EndedAtPc,
}

impl AgentEvent {
    pub fn video(h: &VideoHeader, data: Vec<u8>) -> AgentEvent {
        let mut buf = Vec::with_capacity(VideoHeader::LEN);
        h.write(&mut buf);
        let mut header = [0u8; VideoHeader::LEN];
        header.copy_from_slice(&buf);
        AgentEvent::Video { header, data }
    }
}

/// Sender half for commands; implemented by a thread channel or a pipe.
pub trait CmdSink: Send + Sync {
    fn send(&self, cmd: AgentCmd);
}

impl CmdSink for std::sync::mpsc::Sender<AgentCmd> {
    fn send(&self, cmd: AgentCmd) {
        let _ = std::sync::mpsc::Sender::send(self, cmd);
    }
}

pub struct EngineLink {
    pub cmd: Box<dyn CmdSink>,
    pub events: mpsc::UnboundedReceiver<AgentEvent>,
}

pub trait Backend: Send + Sync + 'static {
    fn host_info(&self) -> HostInfo;
    fn open(&self) -> anyhow::Result<EngineLink>;
    /// The remote session is over, however it ended.
    fn session_ended(&self) {}
    /// Start the SSH server for a tunnel, as the user signed in on the PC.
    fn spawn_ssh(&self) -> anyhow::Result<crate::ssh::tunnel::Helper> {
        crate::ssh::tunnel::spawn_here("--ssh-session")
    }
    /// Start the files helper for a tunnel, as the user signed in on the PC.
    fn spawn_files(&self) -> anyhow::Result<crate::ssh::tunnel::Helper> {
        crate::ssh::tunnel::spawn_here("--files-session")
    }
}

/// Frame pacing and bitrate adaptation shared by every engine.
///
/// The window caps frames that are encoded but not yet acknowledged so that
/// no queue can build up anywhere between the encoder and the screen: when
/// the network slows down we simply encode fewer frames (never drop encoded
/// ones). The bitrate follows a delay-based AIMD.
pub struct Pacer {
    sent: VecDeque<(u32, u64, usize)>,
    last_sent: Option<u32>,
    last_acked: Option<u32>,
    pub window: u32,
    pub target_kbps: u32,
    pub max_kbps: u32,
    min_kbps: u32,
    delays: VecDeque<(u64, u64)>,
    high: u32,
    last_change_us: u64,
    acked_bytes: VecDeque<(u64, usize)>,
    pub direct: bool,
    /// Lowest recent send→ack time: the path's round trip without queueing.
    rtt_base_us: u64,
    /// Time between frames at the viewer's frame rate.
    frame_us: u64,
}

impl Pacer {
    pub fn new(max_kbps: u32) -> Pacer {
        let max_kbps = if max_kbps == 0 { 120_000 } else { max_kbps.clamp(1_000, 200_000) };
        Pacer {
            sent: VecDeque::new(),
            last_sent: None,
            last_acked: None,
            window: 3,
            target_kbps: (max_kbps / 4).clamp(4_000, 15_000),
            max_kbps,
            min_kbps: 600,
            delays: VecDeque::new(),
            high: 0,
            last_change_us: 0,
            acked_bytes: VecDeque::new(),
            direct: false,
            rtt_base_us: 0,
            frame_us: 16_667,
        }
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.frame_us = 1_000_000 / fps.clamp(10, 240) as u64;
    }

    pub fn set_direct(&mut self, direct: bool) {
        self.direct = direct;
        self.window = if direct { 4 } else { 3 };
        self.delays.clear();
        self.rtt_base_us = 0;
        self.high = 0;
        // A direct path (especially LAN) carries far more than the relay:
        // start sharp for Retina 60/120 fps and let the delay signal back off if needed.
        if direct {
            self.target_kbps = self.target_kbps.max(40_000.min(self.max_kbps));
        }
    }

    pub fn in_flight(&self) -> u32 {
        match (self.last_sent, self.last_acked) {
            (Some(s), Some(a)) => s.wrapping_sub(a).min(1000),
            (Some(_), None) => self.sent.len() as u32,
            _ => 0,
        }
    }

    /// Frames allowed in flight: enough to cover one round trip at the
    /// viewer's frame rate (so a distant relay doesn't cap the frame rate),
    /// but no more than about 200 ms of frames, so queues can't build up.
    /// Bitrate control handles the rest.
    pub fn window(&self) -> u32 {
        let per_rtt = ((self.rtt_base_us + 25_000) / self.frame_us) as u32 + 1;
        let most = ((200_000 / self.frame_us) as u32).max(12);
        per_rtt.clamp(self.window, most)
    }

    pub fn may_send(&self) -> bool {
        self.in_flight() < self.window()
    }

    pub fn on_sent(&mut self, id: u32, now: u64, bytes: usize) {
        self.last_sent = Some(id);
        self.sent.push_back((id, now, bytes));
        while self.sent.len() > 64 {
            self.sent.pop_front();
        }
    }

    /// Forget every outstanding frame (after a reset); the next ack restarts accounting.
    pub fn reset(&mut self) {
        self.sent.clear();
        self.last_acked = self.last_sent;
    }

    /// Returns a new target bitrate when it changed.
    pub fn on_ack(&mut self, id: u32, now: u64) -> Option<u32> {
        if let Some(a) = self.last_acked {
            if id.wrapping_sub(a) > 1_000_000 {
                return None; // stale
            }
        }
        self.last_acked = Some(id);
        let mut sample = None;
        while let Some(&(sid, t, bytes)) = self.sent.front() {
            if sid.wrapping_sub(id) as i32 > 0 {
                break;
            }
            self.sent.pop_front();
            if sid == id {
                sample = Some((now.saturating_sub(t), bytes));
            }
            self.acked_bytes.push_back((now, bytes));
        }
        while let Some(&(t, _)) = self.acked_bytes.front() {
            if now.saturating_sub(t) > 1_000_000 {
                self.acked_bytes.pop_front();
            } else {
                break;
            }
        }
        let (delay, bytes) = sample?;
        // Track base RTT from raw send→ack delay (never subtracting an estimated
        // serialization time before taking the minimum, which can poison base to 0
        // on a fast link and cause false congestion backoff).
        self.delays.push_back((now, delay));
        while let Some(&(t, _)) = self.delays.front() {
            if now.saturating_sub(t) > 8_000_000 {
                self.delays.pop_front();
            } else {
                break;
            }
        }
        let base = self.delays.iter().map(|d| d.1).min().unwrap_or(delay);
        self.rtt_base_us = base;
        // Grant a bounded serialization allowance for unusually large frames
        // (keyframes, big Retina scroll frames) so they don't trip backoff on a
        // healthy link, while real queueing still exceeds the threshold.
        let extra_tx_us = ((bytes.saturating_sub(4_096) as u64 * 8 * 1000) / self.target_kbps.max(4_000) as u64).min(40_000);
        let excess = delay.saturating_sub(base.saturating_add(extra_tx_us));
        let limit = 15_000u64.max(base / 2);
        if excess > limit {
            self.high += 1;
        } else {
            self.high = 0;
        }
        let since = now.saturating_sub(self.last_change_us);
        if self.high >= 2 && since > 250_000 {
            self.high = 0;
            self.last_change_us = now;
            let next = ((self.target_kbps as f32) * 0.8) as u32;
            return self.set_target(next);
        }
        if excess < 6_000 && since > 150_000 {
            self.last_change_us = now;
            let step = (self.target_kbps / 8).max(400);
            return self.set_target(self.target_kbps + step);
        }
        None
    }

    fn set_target(&mut self, kbps: u32) -> Option<u32> {
        let kbps = kbps.clamp(self.min_kbps, self.max_kbps);
        if kbps != self.target_kbps {
            self.target_kbps = kbps;
            Some(kbps)
        } else {
            None
        }
    }

    pub fn throughput_kbps(&self) -> u32 {
        (self.acked_bytes.iter().map(|b| b.1).sum::<usize>() * 8 / 1000) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_follows_the_frame_rate() {
        let mut p = Pacer::new(20_000);
        p.set_fps(120);
        let mut t = 0u64;
        for id in 0..60u32 {
            p.on_sent(id, t, 5_000);
            p.on_ack(id, t + 140_000);
            t += 8_333;
        }
        // 140 ms round trip at 120 fps: about 20 frames, more than at 60 fps.
        assert!((19..=24).contains(&p.window()), "window {}", p.window());
        p.set_fps(60);
        assert!((10..=12).contains(&p.window()), "window {}", p.window());
    }

    #[test]
    fn window_covers_long_round_trips() {
        let mut p = Pacer::new(20_000);
        let mut t = 0u64;
        for id in 0..40u32 {
            p.on_sent(id, t, 5_000);
            p.on_ack(id, t + 90_000);
            t += 16_667;
        }
        // 90 ms round trip at 60 fps needs ~7 frames in flight.
        assert!(p.window() >= 7, "window {}", p.window());
        assert!(p.window() <= 12);
    }

    #[test]
    fn window_and_backoff() {
        let mut p = Pacer::new(20_000);
        let start = p.target_kbps;
        let mut t = 0u64;
        for id in 0..3u32 {
            p.on_sent(id, t, 30_000);
        }
        assert!(!p.may_send());
        p.on_ack(1, t + 10_000);
        assert_eq!(p.in_flight(), 1);
        assert_eq!(p.window(), 3, "short round trip keeps the window small");
        // A long run of fast acks raises the target.
        for id in 3..200u32 {
            t += 16_000;
            p.on_sent(id, t, 20_000);
            p.on_ack(id, t + 10_000);
        }
        assert!(p.target_kbps > start);
        let high = p.target_kbps;
        // Then delays balloon: the target must drop.
        for id in 200..260u32 {
            t += 16_000;
            p.on_sent(id, t, 20_000);
            p.on_ack(id, t + 200_000);
        }
        assert!(p.target_kbps < high);
    }

    #[test]
    fn fast_link_big_keyframe_does_not_poison_base() {
        // 25 ms WAN RTT on a 100 Mbps link, starting at 10 Mbps: a 40 KB keyframe
        // takes ~28 ms total, NOT congested. Previously tx_us (32 ms) drove base to 0
        // and made every subsequent 25 ms frame look congested!
        let mut p = Pacer::new(50_000);
        let start = p.target_kbps;
        let mut t = 0u64;
        p.on_sent(0, t, 40_000);
        p.on_ack(0, t + 28_000);
        for id in 1..60u32 {
            t += 16_667;
            p.on_sent(id, t, 2_000);
            p.on_ack(id, t + 25_000);
        }
        assert!(p.target_kbps > start, "target collapsed from {start} to {}", p.target_kbps);
    }
}
