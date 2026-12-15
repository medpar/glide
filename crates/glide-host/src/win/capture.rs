//! Desktop Duplication capture plus GPU colour conversion (BGRA -> NV12).

use anyhow::{Context, Result, bail};
use glide_core::{CursorShape, DisplayInfo};
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

pub struct Output {
    pub adapter: IDXGIAdapter1,
    pub output: IDXGIOutput1,
    pub desc: DXGI_OUTPUT_DESC,
}

/// Attached outputs in a stable order (adapter, then output index).
pub fn outputs() -> Result<Vec<Output>> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut list = Vec::new();
    let mut a = 0;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(a) } {
        a += 1;
        let mut o = 0;
        while let Ok(output) = unsafe { adapter.EnumOutputs(o) } {
            o += 1;
            let desc = unsafe { output.GetDesc()? };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            list.push(Output { adapter: adapter.clone(), output: output.cast()?, desc });
        }
    }
    // Primary (origin at 0,0) first, then left-to-right.
    list.sort_by_key(|o| {
        let r = o.desc.DesktopCoordinates;
        (!(r.left == 0 && r.top == 0), r.left, r.top)
    });
    Ok(list)
}

pub fn display_infos() -> Vec<DisplayInfo> {
    let Ok(list) = outputs() else { return Vec::new() };
    let virtual_name = super::vdisplay::active_name();
    list.iter()
        .enumerate()
        .map(|(i, o)| {
            let r = o.desc.DesktopCoordinates;
            let device = String::from_utf16_lossy(&o.desc.DeviceName).trim_end_matches('\0').to_string();
            let (refresh, modes) = super::display::modes(&device);
            DisplayInfo {
                id: i as u32,
                name: if virtual_name.as_deref() == Some(device.as_str()) {
                    "Virtual display".into()
                } else {
                    format!("Display {}", i + 1)
                },
                x: r.left,
                y: r.top,
                width: (r.right - r.left) as u32,
                height: (r.bottom - r.top) as u32,
                refresh_hz: refresh,
                scale_percent: super::display::scale_percent(o.desc.Monitor),
                primary: r.left == 0 && r.top == 0,
                modes,
            }
        })
        .collect()
}

pub enum Grab {
    /// New desktop image copied into `Capturer::frame`.
    Frame,
    /// Only the pointer changed (or nothing within the timeout).
    Idle,
    /// The duplication must be recreated (desktop switch, mode change, ...).
    Lost,
}

pub struct Pointer {
    pub visible: bool,
    pub shape: Option<CursorShape>,
    pub shape_changed: bool,
}

pub struct Capturer {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    pub width: u32,
    pub height: u32,
    pub rect: RECT,
    pub device_name: String,
    /// Our copy of the last desktop image (BGRA).
    pub frame: ID3D11Texture2D,
    pub pointer: Pointer,
    shape_buf: Vec<u8>,
    holding: bool,
}

pub fn create_device(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0];
    let mut last = None;
    for flags in [
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    ] {
        let mut device = None;
        let mut context = None;
        let r = unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        match r {
            Ok(()) => {
                let device: ID3D11Device = device.context("no device")?;
                if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                    unsafe {
                        let _ = mt.SetMultithreadProtected(true);
                    }
                }
                return Ok((device, context.context("no context")?));
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap().into())
}

impl Capturer {
    pub fn new(display: u32) -> Result<Capturer> {
        let list = outputs()?;
        let o = list.get(display as usize).or(list.first()).context("no display attached")?;
        let (device, context) = create_device(&o.adapter)?;
        let dup = duplicate(&o.output, &device)?;
        let dd = unsafe { dup.GetDesc() };
        let (width, height) = (dd.ModeDesc.Width, dd.ModeDesc.Height);
        let frame = texture(&device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_SHADER_RESOURCE.0 as u32 | D3D11_BIND_RENDER_TARGET.0 as u32)?;
        let device_name = String::from_utf16_lossy(&o.desc.DeviceName).trim_end_matches('\0').to_string();
        Ok(Capturer {
            device,
            context,
            dup,
            width,
            height,
            rect: o.desc.DesktopCoordinates,
            device_name,
            frame,
            pointer: Pointer { visible: true, shape: None, shape_changed: false },
            shape_buf: Vec::new(),
            holding: false,
        })
    }

    pub fn grab(&mut self, timeout_ms: u32) -> Result<Grab> {
        if self.holding {
            unsafe {
                let _ = self.dup.ReleaseFrame();
            }
            self.holding = false;
        }
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        if let Err(e) = unsafe { self.dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) } {
            if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(Grab::Idle);
            }
            if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == DXGI_ERROR_INVALID_CALL || e.code() == DXGI_ERROR_ACCESS_DENIED {
                return Ok(Grab::Lost);
            }
            return Err(e.into());
        }
        self.holding = true;
        if info.LastMouseUpdateTime != 0 {
            self.pointer.visible = info.PointerPosition.Visible.as_bool();
        }
        if info.PointerShapeBufferSize > 0 {
            self.read_pointer_shape(info.PointerShapeBufferSize);
        }
        let mut grabbed = Grab::Idle;
        if info.LastPresentTime != 0 || info.AccumulatedFrames > 0 {
            if let Some(res) = res {
                let tex: ID3D11Texture2D = res.cast()?;
                unsafe { self.context.CopyResource(&self.frame, &tex) };
                grabbed = Grab::Frame;
            }
        }
        // Release right away so DWM never waits on us.
        unsafe {
            let _ = self.dup.ReleaseFrame();
        }
        self.holding = false;
        Ok(grabbed)
    }

    fn read_pointer_shape(&mut self, size: u32) {
        self.shape_buf.resize(size as usize, 0);
        let mut required = 0u32;
        let mut si = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let ok = unsafe {
            self.dup.GetFramePointerShape(size, self.shape_buf.as_mut_ptr() as *mut _, &mut required, &mut si)
        };
        if ok.is_err() {
            return;
        }
        if let Some(shape) = super::cursor::convert(&self.shape_buf, &si) {
            self.pointer.shape = Some(shape);
            self.pointer.shape_changed = true;
        }
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        if self.holding {
            unsafe {
                let _ = self.dup.ReleaseFrame();
            }
        }
    }
}

fn duplicate(output: &IDXGIOutput1, device: &ID3D11Device) -> Result<IDXGIOutputDuplication> {
    // DuplicateOutput1 lets us ask for BGRA even when the desktop runs in HDR/FP16.
    if let Ok(o5) = output.cast::<IDXGIOutput5>() {
        let formats = [DXGI_FORMAT_B8G8R8A8_UNORM];
        if let Ok(d) = unsafe { o5.DuplicateOutput1(device, 0, &formats) } {
            return Ok(d);
        }
    }
    let mut last = None;
    for _ in 0..10 {
        match unsafe { output.DuplicateOutput(device) } {
            Ok(d) => return Ok(d),
            Err(e) => {
                // Busy right after a mode switch or desktop change.
                last = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
    Err(last.unwrap()).context("DuplicateOutput")
}

pub fn texture(device: &ID3D11Device, w: u32, h: u32, format: DXGI_FORMAT, bind: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut t = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut t))? };
    t.context("CreateTexture2D")
}

/// BGRA -> NV12 (8-bit) or P010 (10-bit) on the GPU with the fixed-function
/// video processor, with optional scaling. Output is BT.709 (full or studio).
pub struct Converter {
    context: ID3D11DeviceContext,
    vdevice: ID3D11VideoDevice,
    vcontext: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input_view: ID3D11VideoProcessorInputView,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
}

impl Converter {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        in_w: u32,
        in_h: u32,
        out_w: u32,
        out_h: u32,
        fps: u32,
        full_range: bool,
        ten_bit: bool,
    ) -> Result<Converter> {
        let vdevice: ID3D11VideoDevice = device.cast().context("no video device")?;
        let vcontext: ID3D11VideoContext = context.cast()?;
        let rate = fps.clamp(30, 240);
        let out_fmt = if ten_bit { DXGI_FORMAT_P010 } else { DXGI_FORMAT_NV12 };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: rate, Denominator: 1 },
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: DXGI_RATIONAL { Numerator: rate, Denominator: 1 },
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = unsafe { vdevice.CreateVideoProcessorEnumerator(&content)? };
        let support = unsafe { enumerator.CheckVideoProcessorFormat(out_fmt)? };
        if support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0 {
            bail!("video processor cannot output {}", if ten_bit { "P010" } else { "NV12" });
        }
        let processor = unsafe { vdevice.CreateVideoProcessor(&enumerator, 0)? };
        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
        };
        let mut input_view = None;
        unsafe { vdevice.CreateVideoProcessorInputView(src, &enumerator, &in_desc, Some(&mut input_view))? };
        let mut outputs = Vec::new();
        for _ in 0..4 {
            let bind = D3D11_BIND_RENDER_TARGET.0 as u32;
            let tex = texture(device, out_w, out_h, out_fmt, bind | 0x400 /* VIDEO_ENCODER */)
                .or_else(|_| texture(device, out_w, out_h, out_fmt, bind))?;
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut view = None;
            unsafe { vdevice.CreateVideoProcessorOutputView(&tex, &enumerator, &out_desc, Some(&mut view))? };
            outputs.push((tex, view.context("output view")?));
        }
        unsafe {
            if let Ok(vc1) = vcontext.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(&processor, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                let out_cs = if full_range {
                    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709
                } else {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                };
                vc1.VideoProcessorSetOutputColorSpace1(&processor, out_cs);
            } else {
                let mut in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
                in_cs._bitfield = 0; // RGB full range
                vcontext.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
                let mut out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
                // YCbCr_Matrix = BT.709 (1 << 2); Nominal_Range: 2 = 0..255, 1 = 16..235.
                out_cs._bitfield = (1 << 2) | if full_range { 2 << 4 } else { 1 << 4 };
                vcontext.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            }
            vcontext.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let full = RECT { left: 0, top: 0, right: out_w as i32, bottom: out_h as i32 };
            vcontext.VideoProcessorSetOutputTargetRect(&processor, true, Some(&full));
            vcontext.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&full));
            let src_rect = RECT { left: 0, top: 0, right: in_w as i32, bottom: in_h as i32 };
            vcontext.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
        }
        Ok(Converter {
            context: context.clone(),
            vdevice,
            vcontext,
            enumerator,
            processor,
            input_view: input_view.context("input view")?,
            outputs,
            next: 0,
        })
    }

    pub fn convert(&mut self) -> Result<ID3D11Texture2D> {
        let (tex, view) = &self.outputs[self.next];
        self.next = (self.next + 1) % self.outputs.len();
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(self.input_view.clone())),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };
        let streams = [stream];
        let r = unsafe { self.vcontext.VideoProcessorBlt(&self.processor, view, 0, &streams) };
        let [mut s] = streams;
        unsafe { std::mem::ManuallyDrop::drop(&mut s.pInputSurface) };
        r?;
        // Kick off GPU conversion immediately before handing the surface to MFT.
        unsafe { self.context.Flush() };
        let _ = (&self.vdevice, &self.enumerator);
        Ok(tex.clone())
    }
}

/// CPU path for the software encoder: copy the BGRA frame to a staging
/// texture and read it back.
pub struct Readback {
    staging: ID3D11Texture2D,
    pub w: u32,
    pub h: u32,
}

impl Readback {
    pub fn new(device: &ID3D11Device, w: u32, h: u32) -> Result<Readback> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut t = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut t))? };
        Ok(Readback { staging: t.context("staging")?, w, h })
    }

    /// Calls `f(bgra, row_pitch)` with the mapped pixels.
    pub fn read<R>(&self, context: &ID3D11DeviceContext, src: &ID3D11Texture2D, f: impl FnOnce(&[u8], usize) -> R) -> Result<R> {
        unsafe {
            context.CopyResource(&self.staging, src);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let data = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * self.h as usize);
            let r = f(data, pitch);
            context.Unmap(&self.staging, 0);
            Ok(r)
        }
    }
}
