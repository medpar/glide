//! The Mac's microphone and camera on the PC (1.3.0): the parts every
//! platform shares. The Mac sends its microphone as Opus and its camera as
//! H.264; on Windows the agent plays the microphone into a virtual audio
//! cable and puts the camera's pictures where the Glide Camera source in
//! Frame Server reads them (win/devices.rs).

#![cfg_attr(not(windows), allow(dead_code))]

use anyhow::{Result, anyhow};
use glide_core::{CameraFormat, DeviceState};
use openh264::OpenH264API;
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::formats::YUVSource;

/// What the PC reports to the Mac.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub mic: DeviceState,
    pub camera: DeviceState,
    pub camera_format: Option<CameraFormat>,
}

/// Decodes the Mac's camera into NV12 pictures.
pub struct CameraDecoder {
    dec: Decoder,
    nv12: Vec<u8>,
    /// A keyframe is needed before pictures can be decoded again.
    pub need_key: bool,
}

impl CameraDecoder {
    pub fn new() -> Result<CameraDecoder> {
        let dec = Decoder::with_api_config(OpenH264API::from_source(), DecoderConfig::new())?;
        Ok(CameraDecoder { dec, nv12: Vec::new(), need_key: true })
    }

    /// Decode one frame (Annex B). Returns the picture as tightly packed
    /// NV12 with its size, or None when the decoder has nothing to show yet.
    pub fn decode(&mut self, frame: &[u8], keyframe: bool) -> Result<Option<(u32, u32, &[u8])>> {
        if self.need_key && !keyframe {
            return Ok(None);
        }
        let yuv = match self.dec.decode(frame) {
            Ok(Some(yuv)) => yuv,
            Ok(None) => return Ok(None),
            Err(e) => {
                self.need_key = true;
                return Err(anyhow!("camera decode: {e}"));
            }
        };
        self.need_key = false;
        let (w, h) = yuv.dimensions();
        let (w, h) = (w & !1, h & !1);
        if w == 0 || h == 0 {
            return Ok(None);
        }
        let (ys, us, vs) = yuv.strides();
        let (y, u, v) = (yuv.y(), yuv.u(), yuv.v());
        self.nv12.resize(w * h * 3 / 2, 0);
        let (luma, chroma) = self.nv12.split_at_mut(w * h);
        for row in 0..h {
            luma[row * w..row * w + w].copy_from_slice(&y[row * ys..row * ys + w]);
        }
        for row in 0..h / 2 {
            let out = &mut chroma[row * w..row * w + w];
            let (ur, vr) = (&u[row * us..row * us + w / 2], &v[row * vs..row * vs + w / 2]);
            let mut oc = out.chunks_exact_mut(16);
            let mut uc = ur.chunks_exact(8);
            let mut vc = vr.chunks_exact(8);
            for ((o, u8s), v8s) in (&mut oc).zip(&mut uc).zip(&mut vc) {
                for k in 0..8 {
                    o[k * 2] = u8s[k];
                    o[k * 2 + 1] = v8s[k];
                }
            }
            for ((o, &ub), &vb) in oc.into_remainder().chunks_exact_mut(2).zip(uc.remainder()).zip(vc.remainder()) {
                o[0] = ub;
                o[1] = vb;
            }
        }
        Ok(Some((w as u32, h as u32, &self.nv12)))
    }
}

/// Rate-limits keyframe requests to the Mac.
pub struct KeyRequests {
    last: Option<std::time::Instant>,
}

impl KeyRequests {
    pub fn new() -> KeyRequests {
        KeyRequests { last: None }
    }

    pub fn allow(&mut self) -> bool {
        let now = std::time::Instant::now();
        if self.last.is_some_and(|t| now.duration_since(t) < std::time::Duration::from_millis(700)) {
            return false;
        }
        self.last = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h264::SoftEncoder;

    #[test]
    fn camera_frames_decode_to_nv12() {
        let (w, h) = (320usize, 180usize);
        let mut enc = SoftEncoder::new(w, h, 800, 30.0).unwrap();
        let mut dec = CameraDecoder::new().unwrap();
        let y = vec![200u8; w * h];
        let u = vec![90u8; w * h / 4];
        let v = vec![160u8; w * h / 4];
        // A frame before any keyframe is skipped.
        assert!(dec.decode(&[0, 0, 0, 1, 0x41, 0x9a], false).unwrap().is_none());
        enc.force_keyframe();
        let (data, key) = enc.encode(&y, &u, &v, (w, w / 2, w / 2)).unwrap();
        assert!(key);
        let (dw, dh, nv12) = dec.decode(&data, true).unwrap().expect("a picture");
        assert_eq!((dw, dh), (w as u32, h as u32));
        assert_eq!(nv12.len(), w * h * 3 / 2);
        let mid = nv12[w * h / 2 + w / 2] as i32;
        assert!((mid - 200).abs() < 8, "luma {mid}");
        let uv = &nv12[w * h + w * (h / 4) + w / 2..];
        assert!((uv[0] as i32 - 90).abs() < 8 && (uv[1] as i32 - 160).abs() < 8, "chroma {} {}", uv[0], uv[1]);
    }

    #[test]
    fn benchmark_camera_decode_and_nv12() {
        let (w, h) = (1280usize, 720usize);
        let mut enc = SoftEncoder::new(w, h, 2500, 30.0).unwrap();
        let mut dec = CameraDecoder::new().unwrap();
        let y: Vec<u8> = (0..w * h).map(|i| ((i % w + (i / w)) % 200 + 16) as u8).collect();
        let u = vec![100u8; w * h / 4];
        let v = vec![150u8; w * h / 4];
        let mut frames = Vec::new();
        for f in 0..30 {
            if f == 0 {
                enc.force_keyframe();
            }
            frames.push(enc.encode(&y, &u, &v, (w, w / 2, w / 2)).unwrap());
        }
        let t0 = std::time::Instant::now();
        let mut decoded = 0;
        for (data, key) in &frames {
            if dec.decode(data, *key).unwrap().is_some() {
                decoded += 1;
            }
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0 / decoded.max(1) as f64;
        eprintln!("BENCH camera 720p30 decode+NV12: {ms:.2} ms/frame ({decoded}/30 frames)");
        assert_eq!(decoded, 30);
    }
}
