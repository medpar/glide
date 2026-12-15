//! Software H.264 (OpenH264): the synthetic host and the Windows fallback
//! when no hardware encoder is available.

use anyhow::Result;
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode, SpsPpsStrategy,
    UsageType,
};
use openh264::formats::YUVSlices;

pub struct SoftEncoder {
    enc: Encoder,
    pub width: usize,
    pub height: usize,
    kbps: u32,
}

impl SoftEncoder {
    pub fn new(width: usize, height: usize, kbps: u32, fps: f32) -> Result<SoftEncoder> {
        let threads = std::thread::available_parallelism().map(|n| n.get().min(4) as u16).unwrap_or(2);
        let cfg = EncoderConfig::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(kbps * 1000))
            .max_frame_rate(FrameRate::from_hz(fps))
            .skip_frames(false)
            .intra_frame_period(IntraFramePeriod::auto())
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            .complexity(Complexity::Low)
            .num_threads(threads);
        let enc = Encoder::with_api_config(OpenH264API::from_source(), cfg)?;
        Ok(SoftEncoder { enc, width, height, kbps })
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        if kbps == self.kbps {
            return;
        }
        self.kbps = kbps;
        let mut info = openh264_sys2::TagBitrateInfo { iLayer: openh264_sys2::SPATIAL_LAYER_ALL, iBitrate: (kbps * 1000) as i32 };
        // SAFETY: valid option id with the matching struct; the encoder is initialized.
        unsafe {
            self.enc
                .raw_api()
                .set_option(openh264_sys2::ENCODER_OPTION_BITRATE, &mut info as *mut _ as *mut std::ffi::c_void);
        }
    }

    pub fn force_keyframe(&mut self) {
        self.enc.force_intra_frame();
    }

    /// Encode an I420 picture. Returns the Annex-B bitstream and whether it is a keyframe.
    pub fn encode(&mut self, y: &[u8], u: &[u8], v: &[u8], strides: (usize, usize, usize)) -> Result<(Vec<u8>, bool)> {
        let src = YUVSlices::new((y, u, v), (self.width, self.height), strides);
        let bs = self.enc.encode(&src)?;
        let key = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
        Ok((bs.to_vec(), key))
    }
}

/// BGRA -> I420 (BT.709 limited range), for the software path.
pub fn bgra_to_i420(bgra: &[u8], stride: usize, w: usize, h: usize, y: &mut [u8], u: &mut [u8], v: &mut [u8]) {
    let cw = w / 2;
    for row in 0..h {
        let src = &bgra[row * stride..row * stride + w * 4];
        let dst = &mut y[row * w..row * w + w];
        for (x, px) in src.chunks_exact(4).enumerate() {
            let (b, g, r) = (px[0] as i32, px[1] as i32, px[2] as i32);
            dst[x] = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
        }
    }
    for row in 0..h / 2 {
        let r0 = &bgra[(row * 2) * stride..];
        let r1 = &bgra[(row * 2 + 1) * stride..];
        for x in 0..cw {
            let mut sb = 0;
            let mut sg = 0;
            let mut sr = 0;
            for p in [&r0[x * 8..x * 8 + 4], &r0[x * 8 + 4..x * 8 + 8], &r1[x * 8..x * 8 + 4], &r1[x * 8 + 4..x * 8 + 8]] {
                sb += p[0] as i32;
                sg += p[1] as i32;
                sr += p[2] as i32;
            }
            let (b, g, r) = (sb / 4, sg / 4, sr / 4);
            u[row * cw + x] = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            v[row * cw + x] = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
        }
    }
}
