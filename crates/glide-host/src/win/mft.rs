//! Hardware H.264/HEVC encoding through Media Foundation (Intel Quick Sync,
//! NVIDIA NVENC, AMD AMF), fed with NV12 textures straight from the GPU.

use anyhow::{Context, Result, bail};
use glide_core::Codec;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

struct SendBox<T>(T);
unsafe impl<T> Send for SendBox<T> {}

enum MfEvent {
    NeedInput,
    HaveOutput,
    Error(String),
}

/// Rate-control buffer: generous enough for crisp Retina Main10 keyframes and
/// rapid scrolls (sized from at least 50 Mbps since some encoders reset if VBV
/// changes mid-stream when the direct LAN path comes up).
fn vbv_bits(kbps: u32, fps: u32) -> u32 {
    let base = kbps.max(50_000) as u64;
    (base * 1000 / fps.max(1) as u64 * 4).min(u32::MAX as u64) as u32
}

pub struct MfEncoder {
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    events: Option<Receiver<MfEvent>>,
    _event_thread: Option<std::thread::JoinHandle<()>>,
    need_input: u32,
    in_id: u32,
    out_id: u32,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub full_range: bool,
    pub ten_bit: bool,
    kbps: u32,
    frame: i64,
    seq_header: Vec<u8>,
    /// Output that carried no picture (parameter sets or SEI on their own),
    /// kept to go in front of the next picture.
    prefix: Vec<u8>,
    provides_samples: bool,
    out_size: u32,
    pub name: String,
    _manager: IMFDXGIDeviceManager,
}

pub fn startup() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    });
}

fn var_u32(v: u32) -> VARIANT {
    VARIANT::from(v)
}

fn var_bool(v: bool) -> VARIANT {
    VARIANT::from(v)
}

impl MfEncoder {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: &ID3D11Device,
        codec: Codec,
        width: u32,
        height: u32,
        fps: u32,
        kbps: u32,
        full_range: bool,
        ten_bit: bool,
    ) -> Result<MfEncoder> {
        startup();
        let ten_bit = ten_bit && codec == Codec::Hevc;
        let in_subtype = if ten_bit { MFVideoFormat_P010 } else { MFVideoFormat_NV12 };
        let subtype = match codec {
            Codec::H264 => MFVideoFormat_H264,
            Codec::Hevc => MFVideoFormat_HEVC,
        };
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: in_subtype };
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype };
        let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut activates,
                &mut count,
            )?;
        }
        let list: Vec<IMFActivate> = unsafe {
            let slice = std::slice::from_raw_parts_mut(activates, count as usize);
            let v = slice.iter_mut().filter_map(|a| a.take()).collect();
            CoTaskMemFree(Some(activates as *const _));
            v
        };
        if list.is_empty() {
            bail!("no hardware {codec:?}{} encoder", if ten_bit { " 10-bit" } else { "" });
        }
        let mut last_err = None;
        for activate in list {
            match Self::open(&activate, device, codec, subtype, in_subtype, width, height, fps, kbps, full_range, ten_bit) {
                Ok(e) => return Ok(e),
                Err(e) => {
                    tracing::info!("encoder candidate rejected: {e:#}");
                    unsafe {
                        let _ = activate.ShutdownObject();
                    }
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap())
    }

    #[allow(clippy::too_many_arguments)]
    fn open(
        activate: &IMFActivate,
        device: &ID3D11Device,
        codec: Codec,
        subtype: GUID,
        in_subtype: GUID,
        width: u32,
        height: u32,
        fps: u32,
        kbps: u32,
        want_full_range: bool,
        ten_bit: bool,
    ) -> Result<MfEncoder> {
        let name = unsafe {
            let mut len = 0u32;
            let mut p = windows::core::PWSTR::null();
            if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut len).is_ok() {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            } else {
                "Hardware encoder".to_string()
            }
        };
        let transform: IMFTransform = unsafe { activate.ActivateObject()? };
        let attrs = unsafe { transform.GetAttributes()? };
        let is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) } == 1;
        unsafe {
            if is_async {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        }

        let mut token = 0u32;
        let mut manager = None;
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager)? };
        let manager = manager.context("device manager")?;
        unsafe {
            manager.ResetDevice(device, token)?;
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("encoder rejected our D3D device")?;
        }

        let codec_api: Option<ICodecAPI> = transform.cast().ok();
        if let Some(api) = &codec_api {
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &var_bool(true));
                let _ = api.SetValue(&CODECAPI_AVEncCommonLowLatency, &var_bool(true));
                let _ = api.SetValue(&CODECAPI_AVEncCommonRealTime, &var_bool(true));
                let _ = api.SetValue(&CODECAPI_AVEncCommonAllowFrameDrops, &var_bool(false));
                let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &var_u32(eAVEncCommonRateControlMode_CBR.0 as u32));
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(kbps.saturating_mul(1000)));
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &var_u32(0));
                let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &var_u32(fps * 600));
                // Balanced real-time quality/speed (42 maps to Intel QSV TU4
                // Balanced instead of slow TU2 at 70 or coarse TU6 at 30),
                // delivering crisp text prediction while staying at a few ms.
                let _ = api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &var_u32(42));
                let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &var_u32(vbv_bits(kbps, fps)));
                // Allow near-lossless QPs (down to 4) on still text and high-bitrate
                // LAN refinement frames, while capping MaxQP for legible scrolls.
                let _ = api.SetValue(&CODECAPI_AVEncVideoMinQP, &var_u32(4));
                let _ = api.SetValue(&CODECAPI_AVEncVideoMaxQP, &var_u32(38));
                if codec == Codec::H264 {
                    let _ = api.SetValue(&CODECAPI_AVEncH264CABACEnable, &var_bool(true));
                }
            }
        }

        let (in_id, out_id) = (0u32, 0u32);
        let frame_size = ((width as u64) << 32) | height as u64;
        let frame_rate = ((fps as u64) << 32) | 1;
        let profile = match (codec, ten_bit) {
            (Codec::H264, _) => eAVEncH264VProfile_High.0 as u32,
            (Codec::Hevc, true) => eAVEncH265VProfile_Main_420_10.0 as u32,
            (Codec::Hevc, false) => eAVEncH265VProfile_Main_420_8.0 as u32,
        };
        let configure_types = |with_color: bool, full_range: bool| -> Result<()> {
            unsafe {
                let out_type = MFCreateMediaType()?;
                out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                out_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                out_type.SetUINT32(&MF_MT_AVG_BITRATE, kbps.saturating_mul(1000))?;
                out_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
                out_type.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
                out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
                if with_color {
                    let range = if full_range { MFNominalRange_0_255 } else { MFNominalRange_16_235 };
                    let _ = out_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
                    let _ = out_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
                    let _ = out_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
                    let _ = out_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, range.0 as u32);
                }
                transform.SetOutputType(out_id, &out_type, 0).context("SetOutputType")?;

                let in_type = MFCreateMediaType()?;
                in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                in_type.SetGUID(&MF_MT_SUBTYPE, &in_subtype)?;
                in_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
                in_type.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
                in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                if with_color {
                    let range = if full_range { MFNominalRange_0_255 } else { MFNominalRange_16_235 };
                    let _ = in_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
                    let _ = in_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
                    let _ = in_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
                    let _ = in_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, range.0 as u32);
                }
                transform.SetInputType(in_id, &in_type, 0).context("SetInputType")?;
            }
            Ok(())
        };
        let mut actual_full_range = want_full_range;
        if configure_types(true, want_full_range).is_err() {
            actual_full_range = false;
            if !want_full_range || configure_types(true, false).is_err() {
                // Picky MFT driver rejected explicit color attributes: fall back cleanly.
                configure_types(false, false)?;
            }
        }
        let seq_header = unsafe { sequence_header(&transform, out_id) };
        let info = unsafe { transform.GetOutputStreamInfo(out_id)? };
        let provides_samples =
            info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32) != 0;

        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        let (events, thread) = if is_async {
            let generator: IMFMediaEventGenerator = transform.cast()?;
            let (tx, rx) = channel();
            let g = SendBox(generator);
            let t = std::thread::Builder::new().name("mft-events".into()).spawn(move || event_loop(g, tx))?;
            (Some(rx), Some(t))
        } else {
            (None, None)
        };

        Ok(MfEncoder {
            transform,
            codec_api,
            events,
            _event_thread: thread,
            need_input: if is_async { 0 } else { 1 },
            in_id,
            out_id,
            codec,
            width,
            height,
            fps,
            full_range: actual_full_range,
            ten_bit,
            kbps,
            frame: 0,
            seq_header,
            prefix: Vec::new(),
            provides_samples,
            out_size: info.cbSize.max(width * height),
            name,
            _manager: manager,
        })
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        if kbps == self.kbps {
            return;
        }
        self.kbps = kbps;
        if let Some(api) = &self.codec_api {
            unsafe {
                // Only the rate changes on the fly: some encoders restart (and
                // send a keyframe) when the buffer size changes mid-stream.
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(kbps.saturating_mul(1000)));
            }
        }
    }

    /// Encode one NV12 texture. Returns the Annex-B bitstream and whether it is a keyframe.
    pub fn encode(&mut self, nv12: &ID3D11Texture2D, keyframe: bool) -> Result<Option<(Vec<u8>, bool)>> {
        if keyframe {
            if let Some(api) = &self.codec_api {
                unsafe {
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &var_u32(1));
                }
            }
        }
        let duration = 10_000_000i64 / self.fps.max(1) as i64;
        let sample = unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12, 0, false)?;
            if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
                let len = b2.GetContiguousLength()?;
                buffer.SetCurrentLength(len)?;
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.frame * duration)?;
            sample.SetSampleDuration(duration)?;
            sample
        };
        self.frame += 1;

        if self.events.is_none() {
            unsafe { self.transform.ProcessInput(self.in_id, &sample, 0)? };
            return self.drain_sync();
        }

        // Asynchronous MFT: wait until it asks for input, feed it, then wait for the output.
        // Low-latency mode makes the hardware encoders return one picture per input; one
        // that holds frames back or stalls is reported as an error, and the caller rebuilds
        // the pipeline or falls back to software. The first picture may take a while
        // because some drivers initialise lazily.
        let patience = Duration::from_millis(if self.frame == 1 { 2000 } else { 500 });
        let mut out = None;
        let start = std::time::Instant::now();
        while self.need_input == 0 {
            self.wait_event(&mut out, Duration::from_millis(100))?;
            if self.need_input == 0 && start.elapsed() > patience {
                bail!("encoder stopped asking for input");
            }
        }
        unsafe { self.transform.ProcessInput(self.in_id, &sample, 0)? };
        self.need_input -= 1;
        let start = std::time::Instant::now();
        while out.is_none() {
            self.wait_event(&mut out, Duration::from_millis(100))?;
            if out.is_none() && start.elapsed() > patience {
                bail!("encoder produced no output");
            }
        }
        Ok(out)
    }

    fn wait_event(&mut self, out: &mut Option<(Vec<u8>, bool)>, timeout: Duration) -> Result<bool> {
        let rx = self.events.as_ref().unwrap();
        match rx.recv_timeout(timeout) {
            Ok(MfEvent::NeedInput) => self.need_input += 1,
            Ok(MfEvent::HaveOutput) => {
                if let Some(o) = self.output()? {
                    *out = Some(o);
                }
            }
            Ok(MfEvent::Error(e)) => bail!("encoder error: {e}"),
            Err(RecvTimeoutError::Timeout) => return Ok(false),
            Err(RecvTimeoutError::Disconnected) => bail!("encoder event thread ended"),
        }
        Ok(true)
    }

    fn drain_sync(&mut self) -> Result<Option<(Vec<u8>, bool)>> {
        let mut result = None;
        loop {
            match self.output() {
                Ok(Some(o)) => result = Some(o),
                Ok(None) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(result)
    }

    fn output(&mut self) -> Result<Option<(Vec<u8>, bool)>> {
        loop {
            let sample = if self.provides_samples {
                None
            } else {
                unsafe {
                    let s = MFCreateSample()?;
                    let b = MFCreateMemoryBuffer(self.out_size)?;
                    s.AddBuffer(&b)?;
                    Some(s)
                }
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.out_id,
                pSample: std::mem::ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let r = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            let [mut b] = buffers;
            let sample = unsafe { std::mem::ManuallyDrop::take(&mut b.pSample) };
            unsafe { std::mem::ManuallyDrop::drop(&mut b.pEvents) };
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    unsafe {
                        let t = self.transform.GetOutputAvailableType(self.out_id, 0)?;
                        self.transform.SetOutputType(self.out_id, &t, 0)?;
                        self.seq_header = sequence_header(&self.transform, self.out_id);
                        let info = self.transform.GetOutputStreamInfo(self.out_id)?;
                        self.out_size = info.cbSize.max(self.width * self.height);
                    }
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
            let Some(sample) = sample else { return Ok(None) };
            let key = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) } == 1;
            let mut data = unsafe {
                let buf = sample.ConvertToContiguousBuffer()?;
                let mut ptr = std::ptr::null_mut();
                let mut len = 0u32;
                buf.Lock(&mut ptr, None, Some(&mut len))?;
                let v = std::slice::from_raw_parts(ptr, len as usize).to_vec();
                buf.Unlock()?;
                v
            };
            if !has_picture(&data, self.codec) {
                self.prefix.extend_from_slice(&data);
                return Ok(None);
            }
            if !self.prefix.is_empty() {
                let mut with = std::mem::take(&mut self.prefix);
                with.extend_from_slice(&data);
                data = with;
            }
            let key = key || has_parameter_sets(&data, self.codec);
            if key && !has_parameter_sets(&data, self.codec) && !self.seq_header.is_empty() {
                let mut with = self.seq_header.clone();
                with.extend_from_slice(&data);
                data = with;
            }
            return Ok(Some((data, key)));
        }
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.transform.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
        }
    }
}

fn event_loop(g: SendBox<IMFMediaEventGenerator>, tx: Sender<MfEvent>) {
    let g = g.0;
    loop {
        let ev = match unsafe { g.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) } {
            Ok(e) => e,
            Err(e) => {
                let _ = tx.send(MfEvent::Error(e.to_string()));
                return;
            }
        };
        let kind = unsafe { ev.GetType().unwrap_or(0) };
        let msg = if kind == METransformNeedInput.0 as u32 {
            MfEvent::NeedInput
        } else if kind == METransformHaveOutput.0 as u32 {
            MfEvent::HaveOutput
        } else {
            continue;
        };
        if tx.send(msg).is_err() {
            return;
        }
    }
}

unsafe fn sequence_header(t: &IMFTransform, out_id: u32) -> Vec<u8> {
    unsafe {
        let Ok(ty) = t.GetOutputCurrentType(out_id) else { return Vec::new() };
        let Ok(size) = ty.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else { return Vec::new() };
        let mut v = vec![0u8; size as usize];
        let mut got = 0u32;
        if ty.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut v, Some(&mut got)).is_err() {
            return Vec::new();
        }
        v.truncate(got as usize);
        v
    }
}

/// Whether an Annex-B access unit carries SPS (H.264) or VPS (HEVC).
pub fn has_parameter_sets(data: &[u8], codec: Codec) -> bool {
    any_nal(data, |nal| match codec {
        Codec::H264 => nal & 0x1f == 7,
        Codec::Hevc => (nal >> 1) & 0x3f == 32,
    })
}

/// Whether an Annex-B access unit carries a coded picture (a VCL NAL unit).
pub fn has_picture(data: &[u8], codec: Codec) -> bool {
    any_nal(data, |nal| match codec {
        Codec::H264 => (1..=5).contains(&(nal & 0x1f)),
        Codec::Hevc => (nal >> 1) & 0x3f < 32,
    })
}

fn any_nal(data: &[u8], test: impl Fn(u8) -> bool) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if test(data[i + 3]) {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nal_classification() {
        let sps_pps = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3];
        let idr = [0, 0, 0, 1, 0x65, 0x88, 0x84];
        assert!(has_parameter_sets(&sps_pps, Codec::H264));
        assert!(!has_picture(&sps_pps, Codec::H264));
        assert!(has_picture(&idr, Codec::H264));
        // HEVC: VPS (32) alone, then an IDR_W_RADL slice (19).
        let vps = [0, 0, 1, 32 << 1, 1, 0xc];
        let slice = [0, 0, 1, 19 << 1, 1, 0xaf];
        assert!(has_parameter_sets(&vps, Codec::Hevc));
        assert!(!has_picture(&vps, Codec::Hevc));
        assert!(has_picture(&slice, Codec::Hevc));
    }
}

pub fn probe(device: &ID3D11Device, codec: Codec) -> bool {
    MfEncoder::new(device, codec, 1280, 720, 30, 4000, false, false).is_ok()
}
