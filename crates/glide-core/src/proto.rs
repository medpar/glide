//! Wire protocol shared by the Mac client and the Windows host.
//!
//! Control traffic is a single `Msg` enum serialized with postcard. Video and
//! audio use fixed little-endian binary headers so payloads are never copied
//! through serde.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// Bumped on incompatible changes. Peers refuse a different major protocol.
pub const PROTO_VERSION: u16 = 1;

/// Packet classes (first plaintext byte of every encrypted packet).
pub mod class {
    /// Reliable, ordered control message (`Msg`), carries a sequence number.
    pub const MSG: u8 = 1;
    /// Encoded video frame (`VideoHeader` + bitstream).
    pub const VIDEO: u8 = 2;
    /// Opus audio packet (`AudioHeader` + payload).
    pub const AUDIO: u8 = 3;
    /// Unreliable control message (`Msg`), e.g. pointer moves and frame acks.
    pub const DGRAM: u8 = 4;
    /// Client → host, 1.3.0: the Mac's microphone, Opus (`AudioHeader` + payload).
    pub const MIC: u8 = 5;
    /// Client → host, 1.3.0: the Mac's camera, H.264 (`VideoHeader` + Annex B).
    pub const CAMERA: u8 = 6;
    /// Host → client, 1.3.0: a frame of an extra display: its number (1, 2…),
    /// then `VideoHeader` + bitstream.
    pub const DISPLAY_VIDEO: u8 = 7;
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    pub fn as_u8(self) -> u8 {
        match self {
            Codec::H264 => 0,
            Codec::Hevc => 1,
        }
    }
    pub fn from_u8(v: u8) -> Codec {
        if v == 1 { Codec::Hevc } else { Codec::H264 }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    /// Windows DPI scale in percent (100, 125, 150…).
    pub scale_percent: u32,
    pub primary: bool,
    /// Resolutions the display supports at its current refresh rate.
    pub modes: Vec<(u32, u32)>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopState {
    /// Normal interactive desktop.
    Normal,
    /// The session is locked (lock screen shown).
    Locked,
    /// A secure desktop is active (UAC prompt, Ctrl+Alt+Del screen).
    Secure,
    /// Nobody is signed in (sign-in screen after a reboot).
    SignedOut,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct HostInfo {
    /// Computer name.
    pub name: String,
    /// Signed-in user, empty at the sign-in screen.
    pub user: String,
    pub os: String,
    pub version: String,
    pub displays: Vec<DisplayInfo>,
    pub active_display: u32,
    pub desktop: DesktopState,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Normalised coordinate space: 0..=65535 maps onto the active remote display.
pub const COORD_MAX: u16 = u16::MAX;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum InputEvent {
    /// Absolute pointer position. `seq` lets the host drop stale datagrams.
    MouseMove { x: u16, y: u16, seq: u16 },
    MouseButton { button: MouseButton, down: bool, x: u16, y: u16 },
    /// Wheel deltas in Windows units (120 = one notch). +y scrolls up, +x scrolls right.
    Wheel { dx: i16, dy: i16 },
    /// PC/AT set-1 scancode. Bit 0x100 marks the E0 (extended) prefix.
    Key { scancode: u16, down: bool },
    /// Text typed through the Mac keyboard layout (Unicode keyboard mode).
    Text { text: String },
    /// Release every key and button the host believes is held.
    ReleaseAll,
    /// Synchronise lock keys with the Mac's state.
    LockKeys { caps: bool, num: bool },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CursorShape {
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    /// Straight (non-premultiplied) RGBA8.
    pub rgba: Vec<u8>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipKind {
    /// UTF-8 plain text.
    Text,
    /// UTF-8 HTML fragment.
    Html,
    /// RTF document.
    Rtf,
    /// PNG image.
    Png,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ClipItem {
    pub kind: ClipKind,
    pub data: Vec<u8>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardMode {
    Bidirectional,
    LocalToRemote,
    RemoteToLocal,
    Disabled,
}

impl ClipboardMode {
    pub fn to_remote(self) -> bool {
        matches!(self, ClipboardMode::Bidirectional | ClipboardMode::LocalToRemote)
    }
    pub fn to_local(self) -> bool {
        matches!(self, ClipboardMode::Bidirectional | ClipboardMode::RemoteToLocal)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundMode {
    /// Stream the PC's audio to the Mac.
    OnThisMac,
    /// Leave audio on the PC only.
    OnRemote,
    /// Older clients; treated like `OnRemote`.
    Never,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct StartParams {
    pub display: Option<u32>,
    pub max_fps: u8,
    /// Codecs the client can decode, best first.
    pub codecs: Vec<Codec>,
    pub sound: SoundMode,
    pub clipboard: ClipboardMode,
    /// Upper bound for the encoder bitrate; 0 = automatic.
    pub max_bitrate_kbps: u32,
    /// Ask the host to switch the display to this resolution while connected.
    pub resolution: Option<(u32, u32)>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct HostStats {
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub target_kbps: u32,
    pub encode_ms: f32,
    pub encoder: String,
    pub width: u32,
    pub height: u32,
}

/// The PC's virtual microphone or camera (1.3.0).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum DeviceState {
    /// The PC can't offer it, and why (shown on the Mac).
    Unavailable(String),
    /// Ready; no app on the PC is using it.
    Ready,
    /// An app on the PC is using it: the Mac should send it.
    InUse,
}

/// The picture an app on the PC asked the virtual camera for.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraFormat {
    pub width: u16,
    pub height: u16,
    pub fps: u8,
}

/// A network adapter that can wake the PC with a magic packet (1.3.0).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct WakeAdapter {
    pub mac: [u8; 6],
    /// IPv4 address and prefix length, when it has one.
    pub ipv4: Option<([u8; 4], u8)>,
    /// Ethernet rather than Wi-Fi (Wi-Fi rarely wakes a PC).
    pub wired: bool,
    /// Windows lets this adapter wake the PC.
    pub armed: bool,
}

/// One of the Mac's other screens, shown on an extra virtual monitor (1.3.0).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplaySpec {
    pub width: u32,
    pub height: u32,
    /// Windows DPI scale in percent.
    pub scale_percent: u32,
    /// Top-left corner in pixels, relative to the main display's top-left.
    pub x: i32,
    pub y: i32,
    /// Refresh rate (60 or 120).
    pub hz: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairReason {
    /// This Mac has never been paired with the PC.
    Unknown,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReason {
    WrongPassword,
    TooManyAttempts,
    PairingDisabled,
    Incompatible,
    Busy,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Msg {
    // ---- authentication (inside the encrypted channel) ----
    Hello { proto: u16, version: String, name: String, os: String },
    Welcome { host: HostInfo, paired_now: bool },
    PairingRequired { reason: PairReason },
    PairStart { spake: Vec<u8> },
    PairReply { spake: Vec<u8> },
    PairConfirm { mac: Vec<u8> },
    Denied { reason: DenyReason },

    // ---- session control ----
    Start(StartParams),
    HostInfo(HostInfo),
    SelectDisplay { id: u32 },
    SetResolution { id: u32, width: u32, height: u32 },
    RestoreResolution { id: u32 },
    RequestKeyframe,
    Cursor { id: u64, visible: bool, shape: Option<CursorShape> },
    Clipboard { items: Vec<ClipItem> },
    Input(InputEvent),
    Ping { t_us: u64 },
    Pong { t_us: u64, host_us: u64 },
    FrameAck { id: u32 },
    Stats(HostStats),
    /// Type a stored credential into the Windows lock / sign-in screen.
    Unlock { secret: String },
    /// Ctrl+Alt+Del.
    SecureAttention,
    SetAudio { sound: SoundMode },
    SetClipboardMode { mode: ClipboardMode },
    SetMaxBitrate { kbps: u32 },

    // ---- direct path negotiation ----
    Candidates { token: [u8; 16], addrs: Vec<String> },
    DirectReady,

    Bye { reason: String },

    // ---- byte tunnels (1.1.0 and later) ----
    // Send these only to a PC whose `HostInfo.version` is at least
    // `TUNNELS_SINCE`: an older one can't decode them.
    /// Client → host, in place of `Start`: carry a byte stream to `service`
    /// ("ssh") instead of a remote desktop.
    OpenTunnel { service: String },
    /// Host → client: the tunnel is open.
    TunnelOpened,
    /// Host → client: the tunnel can't be opened, and why.
    TunnelRefused { reason: String },
    /// Bytes of the tunnel, both ways, in order.
    TunnelData(Vec<u8>),
    /// The sender has nothing more to send.
    TunnelEof,

    // ---- display & video stream configuration (1.2.0 and later) ----
    // Send only to a PC whose `HostInfo.version` is at least `CONFIGURE_SINCE`.
    /// Client → host: desired virtual display size, Windows DPI scale, refresh
    /// rate and colour range. Sent before `Start` and whenever the window
    /// resizes, moves to another screen, or changes scale.
    ConfigureStream {
        resolution: Option<(u32, u32)>,
        /// Desired Windows DPI scale in percent (e.g. 100, 200); 0 = keep/100.
        scale_percent: u32,
        /// Target frame rate (e.g. 60, 120); 0 = unchanged.
        max_fps: u8,
        /// Client renders full-range BT.709 YUV (`video_flags::FULL_RANGE`).
        full_range: bool,
    },

    // ---- 1.3.0 and later ----
    // Send each of these only to a peer whose version is at least the gate
    // named on it (`HostInfo.version` for the PC, `Hello.version` for the Mac).
    /// Host → client (`WAKE_SINCE`): adapters that can wake the PC, so the
    /// Mac can send a magic packet later when the PC is asleep.
    WakeInfo { adapters: Vec<WakeAdapter> },
    /// Client → host (`DEVICES_SINCE`): which of the Mac's devices the PC
    /// may use as its own microphone and camera.
    OfferDevices { mic: bool, camera: bool },
    /// Host → client (`DEVICES_SINCE`): the PC's virtual microphone and
    /// camera, and the picture size an app asked the camera for.
    Devices { mic: DeviceState, camera: DeviceState, camera_format: Option<CameraFormat> },
    /// Host → client (`DEVICES_SINCE`): the camera stream needs a keyframe.
    CameraKeyframe,
    /// Client → host (`DISPLAYS_SINCE`): show the desktop also on one extra
    /// virtual monitor per entry (displays 1, 2…), beside the main one.
    ConfigureExtraDisplays { displays: Vec<DisplaySpec> },
    /// Client → host (`DISPLAYS_SINCE`): input on extra display `display`,
    /// with coordinates normalised to that display.
    InputOn { display: u8, event: InputEvent },
    /// Client → host (`DISPLAYS_SINCE`): frame `id` of extra display `display` arrived.
    DisplayFrameAck { display: u8, id: u32 },
    /// Client → host (`DISPLAYS_SINCE`): extra display `display` needs a keyframe.
    DisplayKeyframe { display: u8 },
}

impl Msg {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(self).expect("Msg serialises")
    }
    pub fn decode(b: &[u8]) -> Result<Msg> {
        Ok(postcard::from_bytes(b)?)
    }
}

pub mod video_flags {
    pub const KEYFRAME: u8 = 1;
    /// Re-encode of an unchanged screen to sharpen quality.
    pub const REFINE: u8 = 2;
    /// Pixels are full-range BT.709 (0..255 or 0..1023) instead of studio range.
    pub const FULL_RANGE: u8 = 4;
    /// Bitstream carries 10-bit HEVC Main10 (P010) instead of 8-bit (NV12).
    pub const TEN_BIT: u8 = 8;
}

/// Fixed header in front of every encoded frame (Annex B bitstream follows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoHeader {
    pub frame_id: u32,
    pub flags: u8,
    pub codec: Codec,
    pub width: u16,
    pub height: u16,
    /// Host monotonic clock (µs) when the frame was captured.
    pub capture_us: u64,
    /// Time spent converting + encoding (µs).
    pub encode_us: u32,
}

impl VideoHeader {
    pub const LEN: usize = 22;

    pub fn is_keyframe(&self) -> bool {
        self.flags & video_flags::KEYFRAME != 0
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.frame_id.to_le_bytes());
        out.push(self.flags);
        out.push(self.codec.as_u8());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.capture_us.to_le_bytes());
        out.extend_from_slice(&self.encode_us.to_le_bytes());
    }

    pub fn read(b: &[u8]) -> Result<(VideoHeader, &[u8])> {
        if b.len() < Self::LEN {
            bail!("short video header");
        }
        let h = VideoHeader {
            frame_id: u32::from_le_bytes(b[0..4].try_into()?),
            flags: b[4],
            codec: Codec::from_u8(b[5]),
            width: u16::from_le_bytes(b[6..8].try_into()?),
            height: u16::from_le_bytes(b[8..10].try_into()?),
            capture_us: u64::from_le_bytes(b[10..18].try_into()?),
            encode_us: u32::from_le_bytes(b[18..22].try_into()?),
        };
        Ok((h, &b[Self::LEN..]))
    }
}

/// Audio is always Opus, 48 kHz stereo, 10 ms frames.
pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: usize = 2;
pub const AUDIO_FRAME_SAMPLES: usize = 480;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHeader {
    pub seq: u32,
}

impl AudioHeader {
    pub const LEN: usize = 4;
    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.seq.to_le_bytes());
    }
    pub fn read(b: &[u8]) -> Result<(AudioHeader, &[u8])> {
        if b.len() < Self::LEN {
            bail!("short audio header");
        }
        Ok((AudioHeader { seq: u32::from_le_bytes(b[0..4].try_into()?) }, &b[Self::LEN..]))
    }
}

/// Human-friendly host ID formatting: "482913557" → "482 913 557".
pub fn format_id(id: &str) -> String {
    let digits: Vec<char> = id.chars().filter(|c| c.is_ascii_digit()).collect();
    digits
        .chunks(3)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Accepts "482 913 557", "482-913-557", … and returns the bare digits.
pub fn normalize_id(input: &str) -> Option<String> {
    let digits: String = input.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() == 9 { Some(digits) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_header_roundtrip() {
        let h = VideoHeader {
            frame_id: 42,
            flags: video_flags::KEYFRAME,
            codec: Codec::Hevc,
            width: 2560,
            height: 1600,
            capture_us: 123_456_789,
            encode_us: 3_100,
        };
        let mut b = Vec::new();
        h.write(&mut b);
        b.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        let (h2, rest) = VideoHeader::read(&b).unwrap();
        assert_eq!(h, h2);
        assert_eq!(rest, &[0, 0, 0, 1, 0x65]);
    }

    #[test]
    fn msg_roundtrip() {
        let m = Msg::Input(InputEvent::Key { scancode: 0x11D, down: true });
        assert_eq!(Msg::decode(&m.encode()).unwrap(), m);
        let c = Msg::ConfigureStream {
            resolution: Some((3024, 1890)),
            scale_percent: 200,
            max_fps: 120,
            full_range: true,
        };
        assert_eq!(Msg::decode(&c.encode()).unwrap(), c);
    }

    /// Postcard writes a variant's position, not its name: moving or removing
    /// a variant would make every older peer read the wrong message.
    #[test]
    fn variants_keep_their_place_on_the_wire() {
        assert_eq!(Msg::RequestKeyframe.encode(), vec![12]);
        assert_eq!(Msg::FrameAck { id: 5 }.encode(), vec![18, 5]);
        assert_eq!(Msg::SecureAttention.encode(), vec![21]);
        assert_eq!(Msg::DirectReady.encode(), vec![26]);
        assert_eq!(Msg::TunnelEof.encode(), vec![32]);
        assert_eq!(Msg::ConfigureStream { resolution: None, scale_percent: 0, max_fps: 0, full_range: false }.encode()[0], 33);
        assert_eq!(Msg::WakeInfo { adapters: vec![] }.encode(), vec![34, 0]);
        assert_eq!(Msg::OfferDevices { mic: true, camera: false }.encode(), vec![35, 1, 0]);
        assert_eq!(Msg::Devices { mic: DeviceState::Ready, camera: DeviceState::InUse, camera_format: None }.encode(), vec![36, 1, 2, 0]);
        assert_eq!(Msg::CameraKeyframe.encode(), vec![37]);
        assert_eq!(Msg::ConfigureExtraDisplays { displays: vec![] }.encode(), vec![38, 0]);
        assert_eq!(Msg::InputOn { display: 1, event: InputEvent::ReleaseAll }.encode(), vec![39, 1, 5]);
        assert_eq!(Msg::DisplayFrameAck { display: 1, id: 2 }.encode(), vec![40, 1, 2]);
        assert_eq!(Msg::DisplayKeyframe { display: 2 }.encode(), vec![41, 2]);
        assert_eq!(Msg::Input(InputEvent::Wheel { dx: 0, dy: 1 }).encode(), vec![15, 2, 0, 2]);
    }

    #[test]
    fn ids() {
        assert_eq!(format_id("482913557"), "482 913 557");
        assert_eq!(normalize_id(" 482-913 557 ").as_deref(), Some("482913557"));
        assert_eq!(normalize_id("12345"), None);
    }
}
