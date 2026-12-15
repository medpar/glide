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
/// Processes 2 rows at a time in one cache-friendly pass without per-pixel bounds checks.
pub fn bgra_to_i420(bgra: &[u8], stride: usize, w: usize, h: usize, y: &mut [u8], u: &mut [u8], v: &mut [u8]) {
    let cw = w / 2;
    let pairs = h / 2;
    for row in 0..pairs {
        let r0 = &bgra[(row * 2) * stride..(row * 2) * stride + w * 4];
        let r1 = &bgra[(row * 2 + 1) * stride..(row * 2 + 1) * stride + w * 4];
        let (y0, y1) = y[(row * 2) * w..(row * 2 + 2) * w].split_at_mut(w);
        let u_row = &mut u[row * cw..row * cw + cw];
        let v_row = &mut v[row * cw..row * cw + cw];

        for ((((p0, p1), dy0), dy1), (du, dv)) in r0
            .chunks_exact(8)
            .zip(r1.chunks_exact(8))
            .zip(y0.chunks_exact_mut(2))
            .zip(y1.chunks_exact_mut(2))
            .zip(u_row.iter_mut().zip(v_row.iter_mut()))
        {
            let (b00, g00, r00) = (p0[0] as i32, p0[1] as i32, p0[2] as i32);
            let (b01, g01, r01) = (p0[4] as i32, p0[5] as i32, p0[6] as i32);
            let (b10, g10, r10) = (p1[0] as i32, p1[1] as i32, p1[2] as i32);
            let (b11, g11, r11) = (p1[4] as i32, p1[5] as i32, p1[6] as i32);

            dy0[0] = (((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16) as u8;
            dy0[1] = (((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16) as u8;
            dy1[0] = (((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16) as u8;
            dy1[1] = (((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16) as u8;

            let b = (b00 + b01 + b10 + b11) >> 2;
            let g = (g00 + g01 + g10 + g11) >> 2;
            let r = (r00 + r01 + r10 + r11) >> 2;
            *du = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            *dv = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_i420_matches_bt709_studio() {
        // 2x2 white, then 2x2 black, 4x2 total
        let mut bgra = vec![0u8; 4 * 2 * 4];
        for y in 0..2 {
            for x in 0..2 {
                let i = (y * 4 + x) * 4;
                bgra[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        let (mut y_p, mut u_p, mut v_p) = (vec![0u8; 8], vec![0u8; 2], vec![0u8; 2]);
        bgra_to_i420(&bgra, 16, 4, 2, &mut y_p, &mut u_p, &mut v_p);
        assert_eq!(y_p, [235, 235, 16, 16, 235, 235, 16, 16]);
        assert_eq!(u_p, [127, 128]);
        assert_eq!(v_p, [128, 128]);
    }
}
