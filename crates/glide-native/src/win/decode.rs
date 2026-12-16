//! Turns the PC's Annex B access units into pictures for the renderer, on
//! the decode thread. Media Foundation on the GPU first, then Media
//! Foundation in software, then OpenH264 (H.264 only), so a picture comes
//! through on any Windows. After an error it waits for a keyframe, asking
//! the PC for one at most every 250 ms, as the Mac's decoder does.

use super::Glide;
use super::gpu::Gpu;
use super::mf::{self, MfDecoder};
use super::render::{Frame, Frames, Picture};
use anyhow::{Context, Result};
use glide_client::ffi::GlideVideoInfo;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const KEYFRAME: u32 = 1;
const FULL_RANGE: u32 = 4;
const TEN_BIT: u32 = 8;
const HEVC: u32 = 1;

struct Packet {
    codec: u32,
    flags: u32,
    width: u32,
    height: u32,
    data: Vec<u8>,
    arrival: Instant,
}

enum Msg {
    Packet(Packet),
    Stop,
}

/// glide-client's side: access units as they arrive.
#[derive(Clone)]
pub struct Input(Sender<Msg>);

impl Input {
    pub fn submit(&self, info: &GlideVideoInfo, data: &[u8]) {
        let _ = self.0.send(Msg::Packet(Packet {
            codec: info.codec,
            flags: info.flags,
            width: info.width,
            height: info.height,
            data: data.to_vec(),
            arrival: Instant::now(),
        }));
    }
}

pub struct Decoder {
    tx: Sender<Msg>,
    thread: Option<std::thread::JoinHandle<()>>,
    name: Arc<Mutex<String>>,
}

impl Decoder {
    pub fn start(gpu: Option<Gpu>, frames: Frames, glide: Arc<Glide>) -> Decoder {
        let (tx, rx) = channel();
        let name = Arc::new(Mutex::new(String::new()));
        let shown = name.clone();
        let thread = std::thread::Builder::new()
            .name("glide-decode".into())
            .spawn(move || run(rx, gpu, frames, glide, shown))
            .expect("decode thread");
        Decoder { tx, thread: Some(thread), name }
    }

    pub fn input(&self) -> Input {
        Input(self.tx.clone())
    }

    /// The decoder in use ("… (Direct3D 11)", "… (software)", "OpenH264"),
    /// empty before the first picture.
    pub fn name(&self) -> String {
        self.name.lock().unwrap().clone()
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

enum Backend {
    Mf(MfDecoder),
    OpenH264(openh264::decoder::Decoder, Upload),
}

impl Backend {
    fn decode(&mut self, gpu: &Gpu, p: &Packet, key: bool) -> Result<Option<Arc<Picture>>> {
        match self {
            Backend::Mf(d) => d.decode(&p.data, key, p.width, p.height),
            Backend::OpenH264(d, upload) => {
                use openh264::formats::YUVSource;
                let Some(yuv) = d.decode(&p.data).map_err(|e| anyhow::anyhow!("OpenH264: {e}"))? else { return Ok(None) };
                let (w, h) = yuv.dimensions();
                let (ys, us, vs) = yuv.strides();
                // The shader takes chroma as interleaved pairs, as in NV12.
                let (cw, ch) = (w / 2, h / 2);
                let mut uv = vec![0u8; cw * ch * 2];
                for row in 0..ch {
                    let (u, v) = (&yuv.u()[row * us..row * us + cw], &yuv.v()[row * vs..row * vs + cw]);
                    for (i, pair) in uv[row * cw * 2..(row + 1) * cw * 2].chunks_exact_mut(2).enumerate() {
                        pair[0] = u[i];
                        pair[1] = v[i];
                    }
                }
                upload.upload(gpu, w as u32 & !1, h as u32 & !1, false, yuv.y(), ys, &uv, cw * 2).map(Some)
            }
        }
    }

    fn name(&self) -> String {
        match self {
            Backend::Mf(d) => d.name.clone(),
            Backend::OpenH264(..) => "OpenH264".into(),
        }
    }
}

/// Whether the access unit starts a picture the decoder can begin with.
fn has_idr(data: &[u8], hevc: bool) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let h = data[i + 3];
            let idr = if hevc { (16..=21).contains(&((h >> 1) & 0x3F)) } else { h & 0x1F == 5 };
            if idr {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// How a stream is decoded, best first. A level that keeps failing gives
/// way to the next.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Level {
    MfGpu,
    MfSoftware,
    OpenH264,
}

fn open(gpu: &Gpu, p: &Packet, from: Level) -> Option<Backend> {
    let hevc = p.codec == HEVC;
    let ten_bit = p.flags & TEN_BIT != 0;
    // GPU decoding needs pictures the shader can sample.
    let planar = if ten_bit { DXGI_FORMAT_P010 } else { DXGI_FORMAT_NV12 };
    if from == Level::MfGpu && gpu.samples(planar) {
        match MfDecoder::open(gpu, hevc, ten_bit, p.width, p.height, true) {
            Ok(d) => return Some(Backend::Mf(d)),
            Err(e) => tracing::info!("no GPU decoder: {e:#}"),
        }
    }
    if from <= Level::MfSoftware {
        match MfDecoder::open(gpu, hevc, ten_bit, p.width, p.height, false) {
            Ok(d) => return Some(Backend::Mf(d)),
            Err(e) => tracing::info!("no Media Foundation decoder: {e:#}"),
        }
    }
    if hevc {
        return None;
    }
    match openh264::decoder::Decoder::new() {
        Ok(d) => Some(Backend::OpenH264(d, Upload::default())),
        Err(e) => {
            tracing::warn!("OpenH264: {e}");
            None
        }
    }
}

fn run(rx: Receiver<Msg>, gpu: Option<Gpu>, frames: Frames, glide: Arc<Glide>, shown: Arc<Mutex<String>>) {
    let _com = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
    let Some(gpu) = gpu else { return };
    let mut backend: Option<(Backend, Level)> = None;
    let mut stream = (u32::MAX, 0u32);
    let mut waiting = true;
    let mut from = Level::MfGpu;
    let mut errors = 0;
    let mut asked: Option<Instant> = None;
    let mut ask = |glide: &Glide| {
        if asked.is_none_or(|t| t.elapsed() > Duration::from_millis(250)) {
            asked = Some(Instant::now());
            glide.command(r#"{"keyframe":true}"#);
        }
    };
    while let Ok(Msg::Packet(p)) = rx.recv() {
        let key = p.flags & KEYFRAME != 0 || has_idr(&p.data, p.codec == HEVC);
        if (p.codec, p.flags & TEN_BIT) != stream {
            stream = (p.codec, p.flags & TEN_BIT);
            backend = None;
            waiting = true;
        }
        if waiting && !key {
            ask(&glide);
            continue;
        }
        if backend.is_none() {
            match open(&gpu, &p, from) {
                Some(b) => {
                    let name = b.name();
                    tracing::info!("decoding {} with {name}", if p.codec == HEVC { "HEVC" } else { "H.264" });
                    let level = match &b {
                        Backend::Mf(d) if d.name.ends_with("(Direct3D 11)") => Level::MfGpu,
                        Backend::Mf(_) => Level::MfSoftware,
                        Backend::OpenH264(..) => Level::OpenH264,
                    };
                    *shown.lock().unwrap() = name;
                    backend = Some((b, level));
                }
                None => {
                    ask(&glide);
                    continue;
                }
            }
        }
        let (b, level) = backend.as_mut().expect("decoder");
        match b.decode(&gpu, &p, key) {
            Ok(picture) => {
                waiting = false;
                errors = 0;
                if let Some(picture) = picture {
                    frames.submit(Frame {
                        picture,
                        full_range: p.flags & FULL_RANGE != 0,
                        arrival: p.arrival,
                        decoded: Instant::now(),
                    });
                }
            }
            Err(e) => {
                tracing::warn!("{}: {e:#}", b.name());
                errors += 1;
                // A decoder that keeps failing gives way to the next one.
                if errors >= 3 {
                    errors = 0;
                    from = match *level {
                        Level::MfGpu => Level::MfSoftware,
                        _ => Level::OpenH264,
                    };
                }
                backend = None;
                waiting = true;
                ask(&glide);
            }
        }
    }
}

fn texture(gpu: &Gpu, w: u32, h: u32, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let mut t = None;
    unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut t))? };
    t.context("texture")
}

fn view(gpu: &Gpu, texture: &ID3D11Texture2D, format: DXGI_FORMAT) -> Result<ID3D11ShaderResourceView> {
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 } },
    };
    let mut v = None;
    unsafe { gpu.device.CreateShaderResourceView(texture, Some(&desc), Some(&mut v))? };
    v.context("shader resource view")
}

/// Pictures of one size and layout, reused once the renderer lets go of
/// them: one is on screen, one waits to be, one is being written.
#[derive(Default)]
pub struct Pool {
    pictures: Vec<Arc<Picture>>,
    shape: (u32, u32, i32, bool),
}

impl Pool {
    /// A free NV12/P010 picture (`format`), copied into from the decoder.
    pub fn take(&mut self, gpu: &Gpu, w: u32, h: u32, format: DXGI_FORMAT) -> Result<Arc<Picture>> {
        self.get((w, h, format.0, false), || {
            let t = texture(gpu, w, h, format)?;
            let (lf, cf) = mf::plane_formats(format);
            Ok(Picture {
                luma: view(gpu, &t, lf)?,
                chroma: view(gpu, &t, cf)?,
                textures: vec![t],
                width: w,
                height: h,
                ten_bit: format == DXGI_FORMAT_P010,
            })
        })
    }

    /// A free picture of separate luma and chroma textures, for uploads.
    fn take_split(&mut self, gpu: &Gpu, w: u32, h: u32, ten_bit: bool) -> Result<Arc<Picture>> {
        self.get((w, h, 0, ten_bit), || {
            let (lf, cf) = if ten_bit { (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM) } else { (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM) };
            let luma = texture(gpu, w, h, lf)?;
            let chroma = texture(gpu, w / 2, h / 2, cf)?;
            Ok(Picture {
                luma: view(gpu, &luma, lf)?,
                chroma: view(gpu, &chroma, cf)?,
                textures: vec![luma, chroma],
                width: w,
                height: h,
                ten_bit,
            })
        })
    }

    fn get(&mut self, shape: (u32, u32, i32, bool), make: impl Fn() -> Result<Picture>) -> Result<Arc<Picture>> {
        if self.shape != shape {
            self.pictures.clear();
            self.shape = shape;
        }
        if let Some(p) = self.pictures.iter().find(|p| Arc::strong_count(p) == 1) {
            return Ok(p.clone());
        }
        let p = Arc::new(make()?);
        self.pictures.push(p.clone());
        Ok(p)
    }
}

/// Pictures decoded in system memory, copied to the GPU.
#[derive(Default)]
pub struct Upload(Pool);

impl Upload {
    /// `luma` and `chroma` (interleaved Cb/Cr, as in NV12) rows `pitch` bytes apart.
    #[allow(clippy::too_many_arguments)]
    pub fn upload(
        &mut self,
        gpu: &Gpu,
        w: u32,
        h: u32,
        ten_bit: bool,
        luma: &[u8],
        luma_pitch: usize,
        chroma: &[u8],
        chroma_pitch: usize,
    ) -> Result<Arc<Picture>> {
        let bytes = if ten_bit { 2 } else { 1 };
        anyhow::ensure!(
            luma.len() >= luma_pitch * (h as usize - 1) + w as usize * bytes
                && chroma.len() >= chroma_pitch * (h as usize / 2 - 1) + w as usize * bytes,
            "picture planes too small"
        );
        let pic = self.0.take_split(gpu, w, h, ten_bit)?;
        unsafe {
            gpu.context.UpdateSubresource(&pic.textures[0], 0, None, luma.as_ptr() as *const _, luma_pitch as u32, 0);
            gpu.context.UpdateSubresource(&pic.textures[1], 0, None, chroma.as_ptr() as *const _, chroma_pitch as u32, 0);
        }
        Ok(pic)
    }
}
