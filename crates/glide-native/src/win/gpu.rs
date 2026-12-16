//! The Direct3D 11 device a session decodes and draws with. One device for
//! both, so a decoded picture goes to the screen without leaving the GPU.

use anyhow::{Context, Result};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::core::Interface;

#[derive(Clone)]
pub struct Gpu {
    pub device: ID3D11Device,
    /// The immediate context. The decoder copies pictures and the renderer
    /// draws on it from their own threads: the device is multithread-protected.
    pub context: ID3D11DeviceContext,
}

impl Gpu {
    pub fn new() -> Result<Gpu> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0];
        let mut last = None;
        // Video support lets Media Foundation decode on this device; a
        // device without it still draws software-decoded pictures, and WARP
        // draws them where there is no GPU at all.
        let video = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        for (driver, flags) in [
            (D3D_DRIVER_TYPE_HARDWARE, video),
            (D3D_DRIVER_TYPE_HARDWARE, D3D11_CREATE_DEVICE_BGRA_SUPPORT),
            (D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT),
        ] {
            let mut device = None;
            let mut context = None;
            let r = unsafe {
                D3D11CreateDevice(
                    None,
                    driver,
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
                    let mt: ID3D11Multithread = device.cast()?;
                    unsafe {
                        let _ = mt.SetMultithreadProtected(true);
                    }
                    return Ok(Gpu { device, context: context.context("no context")? });
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.map(anyhow::Error::from).unwrap_or_else(|| anyhow::anyhow!("D3D11CreateDevice failed")))
    }

    /// Whether `format` (NV12, P010) can be sampled by a shader, plane by plane.
    pub fn samples(&self, format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT) -> bool {
        let need = (D3D11_FORMAT_SUPPORT_TEXTURE2D.0 | D3D11_FORMAT_SUPPORT_SHADER_SAMPLE.0) as u32;
        unsafe { self.device.CheckFormatSupport(format) }.is_ok_and(|s| s & need == need)
    }
}
