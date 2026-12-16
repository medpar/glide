//! Draws decoded pictures into the session window's SwapChainPanel: a
//! composition swap chain (flip model, waitable, one frame of latency) on
//! its own thread, which always shows the newest picture and drops those
//! the screen had no time for, as the Mac's renderer does.

use super::Sink;
use super::gpu::Gpu;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D::Fxc::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::WaitForSingleObjectEx;
use windows::core::{IUnknown, Interface, PCSTR, s};

#[allow(non_snake_case)]
mod native {
    use std::ffi::c_void;
    use windows::core::{IUnknown, IUnknown_Vtbl};

    /// WinUI 3's ISwapChainPanelNative (microsoft.ui.xaml.media.dxinterop.h).
    #[windows::core::interface("63aad0b8-7c24-40ff-85a8-640d944cc325")]
    pub unsafe trait ISwapChainPanelNative: IUnknown {
        pub fn SetSwapChain(&self, swapchain: *mut c_void) -> windows::core::HRESULT;
    }
}
use native::ISwapChainPanelNative;

const SHADER: &str = include_str!("shader.hlsl");
const CHAIN_FLAGS: DXGI_SWAP_CHAIN_FLAG = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;

/// One decoded picture on the GPU, in a decoder's pool: shown while a
/// `Frame` holds it, reused once nothing does.
pub struct Picture {
    /// NV12 or P010 (one texture), or separate luma and chroma (two).
    pub textures: Vec<ID3D11Texture2D>,
    pub luma: ID3D11ShaderResourceView,
    pub chroma: ID3D11ShaderResourceView,
    pub width: u32,
    pub height: u32,
    pub ten_bit: bool,
}

#[derive(Clone)]
pub struct Frame {
    pub picture: Arc<Picture>,
    /// Full-range BT.709 (0…255) rather than studio range (16…235).
    pub full_range: bool,
    pub arrival: Instant,
    pub decoded: Instant,
}

/// Where the picture goes in the window, in pixels: the Mac's `PictureFit`.
/// Shared by drawing and pointer mapping, so clicks land where it is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fit {
    pub scale: f64,
    pub x: f64,
    pub top: f64,
}

impl Fit {
    pub fn new(video: (u32, u32), drawable: (u32, u32)) -> Fit {
        let (vw, vh) = (video.0 as f64, video.1 as f64);
        let (dw, dh) = (drawable.0 as f64, drawable.1 as f64);
        let fit = (dw / vw).min(dh / vh);
        // The PC fitted to the window: the picture is the window's size,
        // give or take the pixels an even size costs. Draw it at a whole
        // scale on whole pixels; a fraction of a pixel off would blur text.
        let k = fit.round().max(1.0);
        if (vw * k - dw).abs() <= 2.0 * k && (vh * k - dh).abs() <= 2.0 * k {
            Fit { scale: k, x: ((dw - vw * k) / 2.0).trunc(), top: ((dh - vh * k) / 2.0).trunc() }
        } else {
            Fit { scale: fit, x: (dw - vw * fit) / 2.0, top: (dh - vh * fit) / 2.0 }
        }
    }
}

#[derive(Default)]
struct Stats {
    frames: u64,
    skipped: u64,
    decode_ms: f64,
    present_ms: f64,
}

struct State {
    running: bool,
    visible: bool,
    pending: Option<Frame>,
    last: Option<Frame>,
    redraw: bool,
    new_chain: Option<IDXGISwapChain1>,
    size: (u32, u32),
    scale: (f32, f32),
    /// The picture's and the window's size at the last draw.
    video: (u32, u32),
    drawn: (u32, u32),
}

struct Shared {
    m: Mutex<State>,
    cv: Condvar,
    presented: AtomicU64,
    last_present: Mutex<Instant>,
    stats: Mutex<Stats>,
    sink: Sink,
}

/// The decoder's side: hands over decoded frames.
#[derive(Clone)]
pub struct Frames(Arc<Shared>);

impl Frames {
    pub fn submit(&self, frame: Frame) {
        let mut st = self.0.m.lock().unwrap();
        if st.pending.replace(frame).is_some() {
            self.0.stats.lock().unwrap().skipped += 1;
        }
        drop(st);
        self.0.cv.notify_one();
    }

    /// Window pixels per picture pixel, as last drawn.
    pub fn scale(&self) -> f64 {
        let st = self.0.m.lock().unwrap();
        if st.video.0 == 0 || st.drawn.0 == 0 { 1.0 } else { Fit::new(st.video, st.drawn).scale }
    }
}

pub struct Renderer {
    shared: Arc<Shared>,
    gpu: Option<Gpu>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Renderer {
    pub fn new(gpu: Option<Gpu>, sink: Sink) -> Renderer {
        let shared = Arc::new(Shared {
            m: Mutex::new(State {
                running: true,
                visible: true,
                pending: None,
                last: None,
                redraw: false,
                new_chain: None,
                size: (0, 0),
                scale: (1.0, 1.0),
                video: (0, 0),
                drawn: (0, 0),
            }),
            cv: Condvar::new(),
            presented: AtomicU64::new(0),
            last_present: Mutex::new(Instant::now()),
            stats: Mutex::new(Stats::default()),
            sink,
        });
        let thread = gpu.clone().map(|gpu| {
            let sh = shared.clone();
            std::thread::Builder::new().name("glide-render".into()).spawn(move || run(sh, gpu)).expect("render thread")
        });
        Renderer { shared, gpu, thread }
    }

    pub fn frames(&self) -> Frames {
        Frames(self.shared.clone())
    }

    /// UI thread: a new swap chain for the panel, at the size known so far.
    pub fn attach(&self, panel: *mut c_void) -> windows::core::Result<()> {
        let gpu = self.gpu.as_ref().ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        let panel = unsafe { IUnknown::from_raw_borrowed(&panel) }
            .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))?;
        let native: ISwapChainPanelNative = panel.cast()?;
        let (w, h) = self.shared.m.lock().unwrap().size;
        let factory: IDXGIFactory2 = unsafe { gpu.device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()? };
        let mut desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w.max(8),
            Height: h.max(8),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: CHAIN_FLAGS.0 as u32,
            ..Default::default()
        };
        let chain = unsafe { factory.CreateSwapChainForComposition(&gpu.device, &desc, None) }.or_else(|_| {
            desc.AlphaMode = DXGI_ALPHA_MODE_PREMULTIPLIED;
            unsafe { factory.CreateSwapChainForComposition(&gpu.device, &desc, None) }
        })?;
        unsafe { native.SetSwapChain(chain.as_raw()).ok()? };
        let mut st = self.shared.m.lock().unwrap();
        st.new_chain = Some(chain);
        st.redraw = true;
        drop(st);
        self.shared.cv.notify_one();
        Ok(())
    }

    pub fn resize(&self, width: u32, height: u32, scale_x: f32, scale_y: f32) {
        let mut st = self.shared.m.lock().unwrap();
        let size = (width.max(1), height.max(1));
        let scale = (scale_x.max(0.1), scale_y.max(0.1));
        if st.size != size || st.scale != scale {
            st.size = size;
            st.scale = scale;
            st.redraw = true;
            drop(st);
            self.shared.cv.notify_one();
        }
    }

    pub fn set_visible(&self, visible: bool) {
        let mut st = self.shared.m.lock().unwrap();
        if st.visible != visible {
            st.visible = visible;
            st.redraw |= visible;
            drop(st);
            self.shared.cv.notify_one();
        }
    }

    /// A point in the panel (pixels) as the PC's 0…65535 coordinates, or
    /// None before the first picture.
    pub fn to_remote(&self, x: f32, y: f32) -> Option<(u16, u16)> {
        let st = self.shared.m.lock().unwrap();
        if st.video.0 == 0 || st.drawn.0 == 0 {
            return None;
        }
        let fit = Fit::new(st.video, st.drawn);
        let nx = (x as f64 - fit.x) / (st.video.0 as f64 * fit.scale);
        let ny = (y as f64 - fit.top) / (st.video.1 as f64 * fit.scale);
        let n = |v: f64| (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
        Some((n(nx), n(ny)))
    }

    pub fn presented(&self) -> u64 {
        self.shared.presented.load(Ordering::Acquire)
    }

    /// Waits until no picture has been presented for `quiet`; false after `timeout`.
    pub fn wait_still(&self, quiet: Duration, timeout: Duration) -> bool {
        let t = Instant::now();
        loop {
            if self.shared.last_present.lock().unwrap().elapsed() >= quiet {
                return true;
            }
            if t.elapsed() > timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn stats(&self) -> serde_json::Value {
        let s = self.shared.stats.lock().unwrap();
        let n = s.frames.max(1) as f64;
        serde_json::json!({
            "frames": s.frames,
            "skipped": s.skipped,
            "decode_ms": s.decode_ms / n,
            "present_ms": s.present_ms / n,
        })
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.shared.m.lock().unwrap().running = false;
        self.shared.cv.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The swap chain as the render thread holds it.
struct Chain {
    chain: IDXGISwapChain2,
    waitable: HANDLE,
    size: (u32, u32),
    scale: (f32, f32),
    target: Option<ID3D11RenderTargetView>,
}

impl Chain {
    fn new(chain: IDXGISwapChain1) -> windows::core::Result<Chain> {
        let chain: IDXGISwapChain2 = chain.cast()?;
        unsafe { chain.SetMaximumFrameLatency(1)? };
        let waitable = unsafe { chain.GetFrameLatencyWaitableObject() };
        let desc = unsafe { chain.GetDesc1()? };
        Ok(Chain { chain, waitable, size: (desc.Width, desc.Height), scale: (0.0, 0.0), target: None })
    }

    fn resize(&mut self, size: (u32, u32), scale: (f32, f32)) -> windows::core::Result<()> {
        if self.size != size {
            self.target = None;
            unsafe { self.chain.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, CHAIN_FLAGS)? };
            self.size = size;
        }
        // The buffers are in pixels; the panel lays them out in DIPs.
        let m = DXGI_MATRIX_3X2_F { _11: 1.0 / scale.0, _22: 1.0 / scale.1, ..Default::default() };
        unsafe { self.chain.SetMatrixTransform(&m)? };
        self.scale = scale;
        Ok(())
    }

    fn target(&mut self, device: &ID3D11Device) -> windows::core::Result<ID3D11RenderTargetView> {
        if let Some(t) = &self.target {
            return Ok(t.clone());
        }
        let buffer: ID3D11Texture2D = unsafe { self.chain.GetBuffer(0)? };
        let mut target = None;
        unsafe { device.CreateRenderTargetView(&buffer, None, Some(&mut target))? };
        let target = target.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        self.target = Some(target.clone());
        Ok(target)
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.waitable);
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Params {
    rect: [f32; 4],
    texel: [f32; 2],
    scale: f32,
    y_min: f32,
    y_scale: f32,
    c_mid: f32,
    c_scale: f32,
    pad: f32,
}

impl Params {
    /// Exact BT.709 range scalars, as on the Mac. P010 keeps its 10 bits
    /// in the top of 16 (v << 6).
    fn range(&mut self, ten_bit: bool, full_range: bool) {
        let (y_min, y_scale, c_mid, c_scale) = match (ten_bit, full_range) {
            (true, true) => (0.0, 65535.0 / 65472.0, 512.0 * 64.0 / 65535.0, 65535.0 / 65472.0),
            (true, false) => (64.0 * 64.0 / 65535.0, 65535.0 / (876.0 * 64.0), 512.0 * 64.0 / 65535.0, 65535.0 / (896.0 * 64.0)),
            (false, true) => (0.0, 1.0, 128.0 / 255.0, 1.0),
            (false, false) => (16.0 / 255.0, 255.0 / 219.0, 128.0 / 255.0, 255.0 / 224.0),
        };
        self.y_min = y_min;
        self.y_scale = y_scale;
        self.c_mid = c_mid;
        self.c_scale = c_scale;
    }
}

struct Pipeline {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    params: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
}

fn compile(entry: PCSTR, target: PCSTR) -> anyhow::Result<Vec<u8>> {
    let mut code = None;
    let mut errors = None;
    let r = unsafe {
        D3DCompile(
            SHADER.as_ptr() as *const c_void,
            SHADER.len(),
            s!("shader.hlsl"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = r {
        let msg = errors
            .map(|b| unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())).into_owned() })
            .unwrap_or_default();
        anyhow::bail!("shader: {e} {msg}");
    }
    let code = code.ok_or_else(|| anyhow::anyhow!("shader: no code"))?;
    Ok(unsafe { std::slice::from_raw_parts(code.GetBufferPointer() as *const u8, code.GetBufferSize()) }.to_vec())
}

impl Pipeline {
    fn new(gpu: &Gpu) -> anyhow::Result<Pipeline> {
        let vs_code = compile(s!("vs_main"), s!("vs_4_0"))?;
        let ps_code = compile(s!("ps_main"), s!("ps_4_0"))?;
        let d = &gpu.device;
        let (mut vs, mut ps, mut params, mut sampler, mut raster) = (None, None, None, None, None);
        unsafe {
            d.CreateVertexShader(&vs_code, None, Some(&mut vs))?;
            d.CreatePixelShader(&ps_code, None, Some(&mut ps))?;
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Params>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            d.CreateBuffer(&desc, None, Some(&mut params))?;
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            d.CreateSamplerState(&desc, Some(&mut sampler))?;
            let desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            d.CreateRasterizerState(&desc, Some(&mut raster))?;
        }
        let none = || anyhow::anyhow!("pipeline object missing");
        Ok(Pipeline {
            vs: vs.ok_or_else(none)?,
            ps: ps.ok_or_else(none)?,
            params: params.ok_or_else(none)?,
            sampler: sampler.ok_or_else(none)?,
            raster: raster.ok_or_else(none)?,
        })
    }

    fn draw(&self, gpu: &Gpu, target: &ID3D11RenderTargetView, frame: &Frame, size: (u32, u32)) -> windows::core::Result<()> {
        let pic = &frame.picture;
        let fit = Fit::new((pic.width, pic.height), size);
        let (dw, dh) = (size.0 as f64, size.1 as f64);
        let (fw, fh) = (pic.width as f64 * fit.scale, pic.height as f64 * fit.scale);
        let mut p = Params {
            rect: [
                (fit.x / dw * 2.0 - 1.0) as f32,
                (1.0 - fit.top / dh * 2.0) as f32,
                ((fit.x + fw) / dw * 2.0 - 1.0) as f32,
                (1.0 - (fit.top + fh) / dh * 2.0) as f32,
            ],
            texel: [1.0 / pic.width as f32, 1.0 / pic.height as f32],
            scale: fit.scale as f32,
            ..Default::default()
        };
        p.range(pic.ten_bit, frame.full_range);
        let ctx = &gpu.context;
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&self.params, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            std::ptr::write(mapped.pData as *mut Params, p);
            ctx.Unmap(&self.params, 0);

            let covers = fit.x <= 0.0 && fit.top <= 0.0 && fit.x + fw >= dw && fit.top + fh >= dh;
            if !covers {
                ctx.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0]);
            }
            ctx.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            let viewport = D3D11_VIEWPORT { Width: size.0 as f32, Height: size.1 as f32, MaxDepth: 1.0, ..Default::default() };
            ctx.RSSetViewports(Some(&[viewport]));
            ctx.RSSetState(&self.raster);
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(pic.luma.clone()), Some(pic.chroma.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.Draw(4, 0);
            // Let go of the picture so the decoder can reuse its textures.
            ctx.PSSetShaderResources(0, Some(&[None, None]));
        }
        Ok(())
    }
}

fn run(sh: Arc<Shared>, gpu: Gpu) {
    let pipeline = match Pipeline::new(&gpu) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("renderer: {e:#}");
            return;
        }
    };
    let mut chain: Option<Chain> = None;
    let mut shown = (0, 0);
    loop {
        let (new_chain, size, scale) = {
            let mut st = sh.m.lock().unwrap();
            loop {
                if !st.running {
                    return;
                }
                let ready = (chain.is_some() || st.new_chain.is_some())
                    && st.visible
                    && st.size.0 > 0
                    && (st.pending.is_some() || st.redraw);
                if ready {
                    break;
                }
                st = sh.cv.wait(st).unwrap();
            }
            (st.new_chain.take(), st.size, st.scale)
        };
        if let Some(c) = new_chain {
            match Chain::new(c) {
                Ok(c) => chain = Some(c),
                Err(e) => tracing::warn!("swap chain: {e}"),
            }
        }
        let Some(ch) = chain.as_mut() else { continue };
        if (ch.size != size || ch.scale != scale)
            && let Err(e) = ch.resize(size, scale)
        {
            tracing::warn!("resizing the swap chain: {e}");
        }
        // Wait until the screen can take a frame, then take the newest
        // picture: one that arrived meanwhile is not shown late.
        unsafe { WaitForSingleObjectEx(ch.waitable, 100, true) };
        let frame = {
            let mut st = sh.m.lock().unwrap();
            st.redraw = false;
            if let Some(f) = st.pending.take() {
                st.last = Some(f);
            }
            match &st.last {
                Some(f) => f.clone(),
                None => continue,
            }
        };
        let target = match ch.target(&gpu.device) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("render target: {e}");
                continue;
            }
        };
        if let Err(e) = pipeline.draw(&gpu, &target, &frame, ch.size) {
            tracing::warn!("drawing: {e}");
            continue;
        }
        let r = unsafe { ch.chain.Present(0, DXGI_PRESENT(0)) };
        if r.is_err() {
            tracing::warn!("present: {}", windows::core::Error::from(r));
            continue;
        }
        let now = Instant::now();
        {
            let mut st = sh.m.lock().unwrap();
            st.video = (frame.picture.width, frame.picture.height);
            st.drawn = ch.size;
        }
        {
            let mut s = sh.stats.lock().unwrap();
            s.frames += 1;
            s.decode_ms += frame.decoded.duration_since(frame.arrival).as_secs_f64() * 1000.0;
            s.present_ms += now.duration_since(frame.decoded).as_secs_f64() * 1000.0;
        }
        *sh.last_present.lock().unwrap() = now;
        sh.presented.fetch_add(1, Ordering::Release);
        let video = (frame.picture.width, frame.picture.height);
        if video != shown {
            shown = video;
            sh.sink.emit(super::EV_PICTURE, &format!("{{\"width\":{},\"height\":{}}}", video.0, video.1));
        }
    }
}
