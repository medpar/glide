//! VideoToolbox: the Mac's media engine encodes the captured frames as they
//! are (IOSurfaces the GPU wrote, no copies), with the low-latency rate
//! control FaceTime uses where the Mac has it. Frames come back as Annex B
//! with the parameter sets in front of every keyframe, as on Windows.

use anyhow::{Result, bail};
use glide_core::Codec;
use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetH264ParameterSetAtIndex, CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
    kCMSampleAttachmentKey_NotSync, kCMTimeInvalid, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVPixelBuffer, kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
};
use objc2_video_toolbox::*;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

/// Which of the Mac's encoders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The media engine with low-latency rate control: no frame waits for
    /// another, and every frame stays close to the bitrate.
    LowLatency,
    /// The media engine with the ordinary real-time rate control.
    Hardware,
}

/// What the encoder hands back for one frame: Annex B and whether it is a
/// keyframe, or nothing when it dropped the frame.
type Output = std::result::Result<Option<(Vec<u8>, bool)>, String>;

struct Callback {
    tx: Sender<Output>,
    hevc: bool,
}

pub struct VtEncoder {
    session: CFRetained<VTCompressionSession>,
    callback: *mut Callback,
    rx: Receiver<Output>,
    pub codec: Codec,
    pub kind: Kind,
    pub fps: u32,
    pub full_range: bool,
    kbps: u32,
}

// SAFETY: the session is used from one thread at a time; the callback state
// is only touched by VideoToolbox's output callback until Drop frees it.
unsafe impl Send for VtEncoder {}

impl VtEncoder {
    pub fn new(codec: Codec, kind: Kind, width: u32, height: u32, fps: u32, kbps: u32, full_range: bool) -> Result<VtEncoder> {
        let codec_type = match codec {
            Codec::H264 => kCMVideoCodecType_H264,
            Codec::Hevc => kCMVideoCodecType_HEVC,
        };
        let yes: &CFType = CFBoolean::new(true).as_ref();
        // SAFETY: the keys are VideoToolbox's constant strings.
        let spec = unsafe {
            match kind {
                Kind::LowLatency => CFDictionary::<CFString, CFType>::from_slices(
                    &[kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder, kVTVideoEncoderSpecification_EnableLowLatencyRateControl],
                    &[yes, yes],
                ),
                Kind::Hardware => {
                    CFDictionary::<CFString, CFType>::from_slices(&[kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder], &[yes])
                }
            }
        };
        let (tx, rx) = channel();
        let callback = Box::into_raw(Box::new(Callback { tx, hevc: codec == Codec::Hevc }));
        let mut session: *mut VTCompressionSession = std::ptr::null_mut();
        // SAFETY: `callback` outlives the session (Drop invalidates it first).
        let status = unsafe {
            VTCompressionSession::create(
                None,
                width as i32,
                height as i32,
                codec_type,
                Some(spec.as_opaque()),
                None,
                None,
                Some(output),
                callback.cast(),
                NonNull::from(&mut session),
            )
        };
        let Some(session) = NonNull::new(session).filter(|_| status == 0) else {
            // SAFETY: no session holds the callback state.
            drop(unsafe { Box::from_raw(callback) });
            bail!("{kind:?} {codec:?} encoder unavailable ({status})");
        };
        // SAFETY: a session we own (Create rule).
        let session = unsafe { CFRetained::from_raw(session) };
        let enc = VtEncoder { session, callback, rx, codec, kind, fps, full_range, kbps };
        enc.configure()?;
        Ok(enc)
    }

    fn configure(&self) -> Result<()> {
        let yes: &CFType = CFBoolean::new(true).as_ref();
        let no: &CFType = CFBoolean::new(false).as_ref();
        // SAFETY: VideoToolbox's constant keys and values.
        unsafe {
            self.require(kVTCompressionPropertyKey_RealTime, yes)?;
            self.require(kVTCompressionPropertyKey_AllowFrameReordering, no)?;
            let profile = match (self.codec, self.kind) {
                (Codec::H264, Kind::LowLatency) => kVTProfileLevel_H264_ConstrainedHigh_AutoLevel,
                (Codec::H264, Kind::Hardware) => kVTProfileLevel_H264_High_AutoLevel,
                (Codec::Hevc, _) => kVTProfileLevel_HEVC_Main_AutoLevel,
            };
            if self.set(kVTCompressionPropertyKey_ProfileLevel, profile.as_ref()) != 0 && self.codec == Codec::H264 {
                self.set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel.as_ref());
            }
            self.require(kVTCompressionPropertyKey_AverageBitRate, &CFNumber::new_i64(self.kbps as i64 * 1000))?;
            self.set(kVTCompressionPropertyKey_ExpectedFrameRate, &CFNumber::new_i32(self.fps as i32));
            // Keyframes only when the viewer asks for one, as on Windows.
            self.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, &CFNumber::new_i32(self.fps as i32 * 600));
            self.set(kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, &CFNumber::new_f64(600.0));
            if self.codec == Codec::H264 && self.kind == Kind::Hardware {
                self.set(kVTCompressionPropertyKey_H264EntropyMode, kVTH264EntropyMode_CABAC.as_ref());
            }
            // Where the encoder has it (HEVC without low-latency rate control),
            // this takes a third or more off every frame's encode time.
            self.set(kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, yes);
            self.set(kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2.as_ref());
            self.set(kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2.as_ref());
            self.set(kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2.as_ref());
            let status = self.session.prepare_to_encode_frames();
            if status != 0 {
                bail!("preparing the encoder failed ({status})");
            }
        }
        Ok(())
    }

    fn set(&self, key: &CFString, value: &CFType) -> i32 {
        // SAFETY: a valid session, key and value.
        unsafe { VTSessionSetProperty(&self.session, key, Some(value)) }
    }

    fn require(&self, key: &CFString, value: &CFType) -> Result<()> {
        match self.set(key, value) {
            0 => Ok(()),
            status => bail!("the encoder refused {key} ({status})"),
        }
    }

    pub fn name(&self) -> String {
        let kind = match self.kind {
            Kind::LowLatency => "low latency",
            Kind::Hardware => "hardware",
        };
        format!("VideoToolbox {kind} ({:?})", self.codec)
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        if kbps != self.kbps {
            self.kbps = kbps;
            // SAFETY: a VideoToolbox constant key.
            self.set(unsafe { kVTCompressionPropertyKey_AverageBitRate }, &CFNumber::new_i64(kbps as i64 * 1000));
        }
    }

    /// Encodes one frame and waits for it; `at_us` is its time, which must
    /// grow from frame to frame (the rate control spreads bits over time).
    pub fn encode(&mut self, frame: &CVPixelBuffer, at_us: u64, key: bool) -> Result<Option<(Vec<u8>, bool)>> {
        while self.rx.try_recv().is_ok() {}
        // SAFETY: a VideoToolbox constant key.
        let props = key.then(|| CFDictionary::<CFString, CFType>::from_slices(&[unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame }], &[CFBoolean::new(true).as_ref()]));
        // SAFETY: a valid session and frame; the callback state lives as long as the session.
        let status = unsafe {
            self.session.encode_frame(
                frame,
                CMTime::new(at_us as i64, 1_000_000),
                kCMTimeInvalid,
                props.as_deref().map(|p| p.as_opaque()),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            bail!("encoding failed ({status})");
        }
        match self.rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(out)) => Ok(out),
            Ok(Err(e)) => bail!(e),
            Err(_) => bail!("the encoder didn't answer"),
        }
    }
}

impl Drop for VtEncoder {
    fn drop(&mut self) {
        // SAFETY: after Invalidate no callback runs, so the state can go.
        unsafe {
            self.session.complete_frames(kCMTimeInvalid);
            self.session.invalidate();
            drop(Box::from_raw(self.callback));
        }
    }
}

unsafe extern "C-unwind" fn output(refcon: *mut c_void, _frame: *mut c_void, status: i32, flags: VTEncodeInfoFlags, sample: *mut CMSampleBuffer) {
    // SAFETY: the state VtEncoder::new passed, alive until the session is invalidated.
    let cb = unsafe { &*(refcon as *const Callback) };
    let out = if status != 0 {
        Err(format!("encoding failed ({status})"))
    } else if flags.contains(VTEncodeInfoFlags::FrameDropped) || sample.is_null() {
        Ok(None)
    } else {
        // SAFETY: VideoToolbox's sample buffer, valid during the callback.
        annex_b(unsafe { &*sample }, cb.hevc).map(Some)
    };
    let _ = cb.tx.send(out);
}

const START: [u8; 4] = [0, 0, 0, 1];

/// Length-prefixed NAL units (as VideoToolbox writes them) to Annex B, with
/// the parameter sets in front when it is a keyframe.
fn annex_b(sample: &CMSampleBuffer, hevc: bool) -> std::result::Result<(Vec<u8>, bool), String> {
    // SAFETY: CoreMedia getters on a valid sample buffer.
    let (block, format) = unsafe { (sample.data_buffer(), sample.format_description()) };
    let block = block.ok_or("no data in the encoded frame")?;
    // SAFETY: as above.
    let len = unsafe { block.data_length() };
    let mut data = vec![0u8; len];
    if len > 0 {
        // SAFETY: `data` holds `len` bytes.
        let r = unsafe { block.copy_data_bytes(0, len, NonNull::new_unchecked(data.as_mut_ptr().cast())) };
        if r != 0 {
            return Err(format!("reading the encoded frame failed ({r})"));
        }
    }
    let key = is_sync(sample);
    let mut out = Vec::with_capacity(len + 256);
    let mut prefix = 4usize;
    if let Some(format) = &format {
        let mut count = 0usize;
        let mut header = 4i32;
        let get = |i: usize, ptr: *mut *const u8, size: *mut usize, count: *mut usize, header: *mut i32| {
            // SAFETY: valid out-pointers; the format description is retained.
            unsafe {
                if hevc {
                    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(format, i, ptr, size, count, header)
                } else {
                    CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, i, ptr, size, count, header)
                }
            }
        };
        if get(0, std::ptr::null_mut(), std::ptr::null_mut(), &mut count, &mut header) == 0 {
            prefix = header.clamp(1, 4) as usize;
            if key {
                for i in 0..count {
                    let (mut ptr, mut size) = (std::ptr::null(), 0usize);
                    if get(i, &mut ptr, &mut size, std::ptr::null_mut(), std::ptr::null_mut()) == 0 && !ptr.is_null() {
                        out.extend_from_slice(&START);
                        // SAFETY: CoreMedia's pointer to `size` bytes inside the format description.
                        out.extend_from_slice(unsafe { std::slice::from_raw_parts(ptr, size) });
                    }
                }
            }
        }
    }
    let mut i = 0;
    while i + prefix <= data.len() {
        let n = data[i..i + prefix].iter().fold(0usize, |n, &b| (n << 8) | b as usize);
        i += prefix;
        if n == 0 || i + n > data.len() {
            break;
        }
        out.extend_from_slice(&START);
        out.extend_from_slice(&data[i..i + n]);
        i += n;
    }
    Ok((out, key))
}

/// Whether a sample is a sync frame: VideoToolbox marks the others NotSync.
fn is_sync(sample: &CMSampleBuffer) -> bool {
    // SAFETY: CoreMedia getter; the array holds one dictionary per sample.
    let Some(list) = (unsafe { sample.sample_attachments_array(false) }) else { return true };
    let list: &CFArray<CFDictionary<CFString, CFType>> = unsafe { list.cast_unchecked() };
    let Some(first) = list.get(0) else { return true };
    // SAFETY: a CoreMedia constant key.
    let not_sync = first.get(unsafe { kCMSampleAttachmentKey_NotSync }).and_then(|v| v.downcast_ref::<CFBoolean>().map(|b| b.as_bool()));
    !not_sync.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_video::{
        CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferLockBaseAddress,
        CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    };

    /// An IOSurface-backed NV12 frame with a pattern that moves with `t`.
    fn frame(w: usize, h: usize, t: usize) -> CFRetained<CVPixelBuffer> {
        let empty = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
        let attrs = CFDictionary::<CFString, CFType>::from_slices(&[unsafe { kCVPixelBufferIOSurfacePropertiesKey }], &[empty.as_ref()]);
        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
        let r = unsafe {
            CVPixelBufferCreate(None, w, h, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, Some(attrs.as_opaque()), NonNull::from(&mut out))
        };
        assert_eq!(r, 0);
        let buf = unsafe { CFRetained::from_raw(NonNull::new(out).unwrap()) };
        unsafe {
            CVPixelBufferLockBaseAddress(&buf, CVPixelBufferLockFlags(0));
            for plane in 0..2 {
                let base = CVPixelBufferGetBaseAddressOfPlane(&buf, plane) as *mut u8;
                let stride = CVPixelBufferGetBytesPerRowOfPlane(&buf, plane);
                let rows = if plane == 0 { h } else { h / 2 };
                for y in 0..rows {
                    let row = std::slice::from_raw_parts_mut(base.add(y * stride), w);
                    for (x, p) in row.iter_mut().enumerate() {
                        *p = if plane == 0 { ((x + y + t * 8) % 256) as u8 } else { 128 };
                    }
                }
            }
            CVPixelBufferUnlockBaseAddress(&buf, CVPixelBufferLockFlags(0));
        }
        buf
    }

    fn best(codec: Codec, w: usize, h: usize) -> Option<VtEncoder> {
        [Kind::LowLatency, Kind::Hardware].into_iter().find_map(|kind| VtEncoder::new(codec, kind, w as u32, h as u32, 60, 8_000, true).ok())
    }

    /// VideoToolbox's H.264 decodes as Annex B, with keyframes exactly when
    /// asked. Runs where the Mac has a hardware encoder (no permission is
    /// needed).
    #[test]
    fn hardware_output_decodes() {
        let (w, h) = (640usize, 360usize);
        let Some(mut enc) = best(Codec::H264, w, h) else {
            eprintln!("no hardware H.264 encoder here; skipped");
            return;
        };
        eprintln!("{}", enc.name());
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let mut keys = 0;
        for t in 0..12usize {
            let (data, key) = enc.encode(&frame(w, h, t), 1_000 + t as u64 * 16_667, t == 0 || t == 7).unwrap().expect("a frame");
            assert_eq!(&data[..4], &START);
            // A keyframe starts with its SPS (type 7), as the viewer needs.
            assert_eq!(data[4] & 0x1f == 7, key, "frame {t}");
            keys += key as u32;
            assert_eq!(key, t == 0 || t == 7, "frame {t}");
            enc.set_bitrate(if t % 2 == 0 { 20_000 } else { 8_000 });
            let decoded = decoder.decode(&data).unwrap();
            assert!(decoded.is_some(), "frame {t} decodes");
        }
        assert_eq!(keys, 2);
    }

    /// HEVC keyframes start with the VPS (type 32), then SPS and PPS.
    #[test]
    fn hevc_keyframes_carry_parameter_sets() {
        let (w, h) = (640usize, 360usize);
        let Some(mut enc) = best(Codec::Hevc, w, h) else {
            eprintln!("no hardware HEVC encoder here; skipped");
            return;
        };
        eprintln!("{}", enc.name());
        for t in 0..4usize {
            let (data, key) = enc.encode(&frame(w, h, t), 1_000 + t as u64 * 16_667, t == 0).unwrap().expect("a frame");
            assert_eq!(&data[..4], &START);
            assert_eq!(key, t == 0, "frame {t}");
            assert_eq!((data[4] >> 1) & 0x3f == 32, key, "frame {t}");
        }
    }
}
