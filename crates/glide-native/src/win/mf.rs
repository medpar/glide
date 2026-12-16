//! Media Foundation's H.264 and HEVC decoders. With the session's device
//! (DXVA) they decode on the GPU and each picture is copied, still on the
//! GPU, into a texture the renderer samples; without it (no video support,
//! as on GPU-less machines) they decode in software and the planes are
//! uploaded. Low-latency mode: a picture comes out for every access unit.

use super::decode::{Pool, Upload};
use super::gpu::Gpu;
use super::render::Picture;
use anyhow::{Context, Result, bail};
use std::sync::{Arc, OnceLock};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, HRESULT, Interface, s, w};

/// 60 fps in 100 ns units: sample times only have to increase.
const FRAME_TIME: i64 = 166_667;

type Proc = unsafe extern "system" fn() -> isize;
type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;
type EnumEx = unsafe extern "system" fn(
    GUID,
    MFT_ENUM_FLAG,
    *const MFT_REGISTER_TYPE_INFO,
    *const MFT_REGISTER_TYPE_INFO,
    *mut *mut Option<IMFActivate>,
    *mut u32,
) -> HRESULT;
type Create<T> = unsafe extern "system" fn(*mut Option<T>) -> HRESULT;
type CreateBuffer = unsafe extern "system" fn(u32, *mut Option<IMFMediaBuffer>) -> HRESULT;
type CreateManager = unsafe extern "system" fn(*mut u32, *mut Option<IMFDXGIDeviceManager>) -> HRESULT;

/// Media Foundation's functions, looked up when first needed: Windows N
/// editions don't have it, and the app has to start there too.
struct Api {
    enum_ex: EnumEx,
    media_type: Create<IMFMediaType>,
    sample: Create<IMFSample>,
    memory_buffer: CreateBuffer,
    device_manager: CreateManager,
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let module: HMODULE = LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let startup = std::mem::transmute::<Proc, Startup>(GetProcAddress(module, s!("MFStartup"))?);
        startup(MF_VERSION, MFSTARTUP_FULL).ok().ok()?;
        Some(Api {
            enum_ex: std::mem::transmute::<Proc, EnumEx>(GetProcAddress(module, s!("MFTEnumEx"))?),
            media_type: std::mem::transmute::<Proc, Create<IMFMediaType>>(GetProcAddress(module, s!("MFCreateMediaType"))?),
            sample: std::mem::transmute::<Proc, Create<IMFSample>>(GetProcAddress(module, s!("MFCreateSample"))?),
            memory_buffer: std::mem::transmute::<Proc, CreateBuffer>(GetProcAddress(module, s!("MFCreateMemoryBuffer"))?),
            device_manager: std::mem::transmute::<Proc, CreateManager>(GetProcAddress(module, s!("MFCreateDXGIDeviceManager"))?),
        })
    })
    .as_ref()
}

/// Calls one of Media Foundation's `MFCreate…(…, out)` functions.
fn create<T>(f: impl FnOnce(*mut Option<T>) -> HRESULT) -> Result<T> {
    let mut out = None;
    f(&mut out).ok()?;
    out.context("Media Foundation returned nothing")
}

fn new_sample() -> Result<IMFSample> {
    let api = api().context("no Media Foundation")?;
    create(|o| unsafe { (api.sample)(o) })
}

fn new_buffer(size: u32) -> Result<IMFMediaBuffer> {
    let api = api().context("no Media Foundation")?;
    create(|o| unsafe { (api.memory_buffer)(size, o) })
}

fn codec_subtype(hevc: bool) -> GUID {
    if hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 }
}

fn decoders(hevc: bool, ten_bit: bool) -> Vec<IMFActivate> {
    let Some(api) = api() else { return Vec::new() };
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: codec_subtype(hevc) };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: if ten_bit { MFVideoFormat_P010 } else { MFVideoFormat_NV12 },
    };
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    if unsafe { (api.enum_ex)(MFT_CATEGORY_VIDEO_DECODER, flags, &input, &output, &mut activates, &mut count) }.is_err() {
        return Vec::new();
    }
    if activates.is_null() {
        return Vec::new();
    }
    unsafe {
        let list = std::slice::from_raw_parts_mut(activates, count as usize).iter_mut().filter_map(|a| a.take()).collect();
        CoTaskMemFree(Some(activates as *const _));
        list
    }
}

/// HEVC is offered to PCs only when this computer decodes it, 8- and
/// 10-bit, on its GPU: a PC that supports HEVC may send either.
pub fn hevc_supported() -> bool {
    let Ok(gpu) = Gpu::new() else { return false };
    let Ok(video) = gpu.device.cast::<ID3D11VideoDevice>() else { return false };
    let profiles: Vec<GUID> =
        (0..unsafe { video.GetVideoDecoderProfileCount() }).filter_map(|i| unsafe { video.GetVideoDecoderProfile(i) }.ok()).collect();
    profiles.contains(&D3D11_DECODER_PROFILE_HEVC_VLD_MAIN)
        && profiles.contains(&D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10)
        && !decoders(true, false).is_empty()
}

pub struct MfDecoder {
    transform: IMFTransform,
    gpu: Gpu,
    /// On the GPU (the device manager is kept alive with the decoder).
    _manager: Option<IMFDXGIDeviceManager>,
    ten_bit: bool,
    provides_samples: bool,
    out_size: u32,
    /// The decoder's output rows, for system-memory pictures.
    out_height: u32,
    time: i64,
    copies: Pool,
    uploads: Upload,
    pub name: String,
}

impl MfDecoder {
    /// A decoder for `hevc`/H.264 pictures of `width`×`height`; on the GPU
    /// when `gpu_decode`.
    pub fn open(gpu: &Gpu, hevc: bool, ten_bit: bool, width: u32, height: u32, gpu_decode: bool) -> Result<MfDecoder> {
        let mut last = None;
        for activate in decoders(hevc, ten_bit) {
            match Self::open_one(&activate, gpu, hevc, ten_bit, width, height, gpu_decode) {
                Ok(d) => return Ok(d),
                Err(e) => {
                    unsafe {
                        let _ = activate.ShutdownObject();
                    }
                    last = Some(e);
                }
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("no {} decoder", if hevc { "HEVC" } else { "H.264" })))
    }

    fn open_one(activate: &IMFActivate, gpu: &Gpu, hevc: bool, ten_bit: bool, width: u32, height: u32, gpu_decode: bool) -> Result<MfDecoder> {
        let name = unsafe {
            let mut p = windows::core::PWSTR::null();
            let mut len = 0u32;
            if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut len).is_ok() {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            } else {
                "Media Foundation decoder".into()
            }
        };
        let transform: IMFTransform = unsafe { activate.ActivateObject()? };
        let attrs = unsafe { transform.GetAttributes()? };
        unsafe {
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            if let Ok(api) = transform.cast::<ICodecAPI>() {
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            }
        }
        let manager = if gpu_decode {
            if unsafe { attrs.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) == 0 {
                bail!("{name} can't decode on Direct3D 11");
            }
            let api = api().context("no Media Foundation")?;
            let mut token = 0u32;
            let manager = create(|o| unsafe { (api.device_manager)(&mut token, o) })?;
            unsafe {
                manager.ResetDevice(&gpu.device, token)?;
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize).context("decoder rejected the device")?;
            }
            Some(manager)
        } else {
            None
        };

        let api = api().context("no Media Foundation")?;
        let input = create(|o| unsafe { (api.media_type)(o) })?;
        unsafe {
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &codec_subtype(hevc))?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &input, 0).context("SetInputType")?;
        }
        let mut dec = MfDecoder {
            transform,
            gpu: gpu.clone(),
            _manager: manager,
            ten_bit,
            provides_samples: false,
            out_size: 0,
            out_height: height,
            time: 0,
            copies: Pool::default(),
            uploads: Upload::default(),
            name: format!("{name} ({})", if gpu_decode { "Direct3D 11" } else { "software" }),
        };
        dec.set_output_type()?;
        unsafe {
            dec.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            dec.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(dec)
    }

    /// NV12 (or P010) out; again after each stream change.
    fn set_output_type(&mut self) -> Result<()> {
        let want = if self.ten_bit { MFVideoFormat_P010 } else { MFVideoFormat_NV12 };
        for i in 0.. {
            let t = match unsafe { self.transform.GetOutputAvailableType(0, i) } {
                Ok(t) => t,
                Err(_) => bail!("decoder offers no {} output", if self.ten_bit { "P010" } else { "NV12" }),
            };
            if unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(want) {
                unsafe { self.transform.SetOutputType(0, &t, 0).context("SetOutputType")? };
                if let Ok(size) = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE) } {
                    self.out_height = size as u32;
                }
                break;
            }
        }
        let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
        self.provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        self.out_size = info.cbSize;
        Ok(())
    }

    /// One access unit in; the picture it decodes to, `width`×`height`.
    pub fn decode(&mut self, data: &[u8], key: bool, width: u32, height: u32) -> Result<Option<Arc<Picture>>> {
        let buffer = new_buffer(data.len() as u32)?;
        let sample = new_sample()?;
        unsafe {
            let mut p = std::ptr::null_mut();
            buffer.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(FRAME_TIME)?;
            if key {
                sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
            }
        }
        self.time += FRAME_TIME;
        let mut out = None;
        if let Err(e) = unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            if e.code() != MF_E_NOTACCEPTING {
                return Err(e).context("ProcessInput");
            }
            out = self.drain(width, height)?;
            unsafe { self.transform.ProcessInput(0, &sample, 0).context("ProcessInput")? };
        }
        Ok(self.drain(width, height)?.or(out))
    }

    /// Every picture the decoder has ready; the newest.
    fn drain(&mut self, width: u32, height: u32) -> Result<Option<Arc<Picture>>> {
        let mut newest = None;
        loop {
            let sample = if self.provides_samples {
                None
            } else {
                let s = new_sample()?;
                unsafe { s.AddBuffer(&new_buffer(self.out_size.max(1))?)? };
                Some(s)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let r = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            let [b] = &mut buffers;
            let sample = unsafe { std::mem::ManuallyDrop::take(&mut b.pSample) };
            unsafe { std::mem::ManuallyDrop::drop(&mut b.pEvents) };
            match r {
                Ok(()) => {
                    if let Some(s) = sample {
                        newest = Some(self.picture(&s, width, height)?);
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(newest),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.set_output_type()?,
                Err(e) => return Err(e).context("ProcessOutput"),
            }
        }
    }

    fn picture(&mut self, sample: &IMFSample, width: u32, height: u32) -> Result<Arc<Picture>> {
        let buffer = unsafe { sample.GetBufferByIndex(0)? };
        if let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>() {
            let mut texture: Option<ID3D11Texture2D> = None;
            unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut texture as *mut _ as *mut _)? };
            let texture = texture.context("decoder texture")?;
            let index = unsafe { dxgi.GetSubresourceIndex()? };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { texture.GetDesc(&mut desc) };
            let (w, h) = (width.min(desc.Width) & !1, height.min(desc.Height) & !1);
            let pic = self.copies.take(&self.gpu, w, h, desc.Format)?;
            let area = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
            unsafe { self.gpu.context.CopySubresourceRegion(&pic.textures[0], 0, 0, 0, 0, &texture, index, Some(&area)) };
            return Ok(pic);
        }
        // Decoded in software: NV12 or P010 rows in system memory.
        let two_d = buffer.cast::<IMF2DBuffer>().ok();
        let mut base = std::ptr::null_mut();
        let mut pitch = 0i32;
        let mut len = 0u32;
        unsafe {
            match &two_d {
                Some(b) => b.Lock2D(&mut base, &mut pitch)?,
                None => buffer.Lock(&mut base, None, Some(&mut len))?,
            }
        }
        let bytes = if self.ten_bit { 2 } else { 1 };
        if two_d.is_none() {
            pitch = (width * bytes) as i32;
        }
        let rows = self.out_height.max(height) as usize;
        let pic = unsafe {
            let luma = std::slice::from_raw_parts(base as *const u8, pitch as usize * rows);
            let chroma = std::slice::from_raw_parts(base.add(pitch as usize * rows) as *const u8, pitch as usize * rows / 2);
            self.uploads.upload(&self.gpu, width & !1, height & !1, self.ten_bit, luma, pitch as usize, chroma, pitch as usize)
        };
        unsafe {
            let _ = match &two_d {
                Some(b) => b.Unlock2D(),
                None => buffer.Unlock(),
            };
        }
        pic
    }
}

impl Drop for MfDecoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            // The device manager goes with the decoder; release its hold on it first.
            if self._manager.is_some() {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
        }
    }
}

/// DXGI formats of a decoded NV12/P010 texture's planes, for shaders.
pub fn plane_formats(format: DXGI_FORMAT) -> (DXGI_FORMAT, DXGI_FORMAT) {
    if format == DXGI_FORMAT_P010 { (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM) } else { (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM) }
}
