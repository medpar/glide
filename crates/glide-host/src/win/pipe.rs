//! Named pipes. Overlapped I/O so one thread can read while another writes.

use anyhow::{Context, Result, bail};
use std::sync::Mutex;
use std::time::Duration;
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{HSTRING, PCWSTR};

/// Only SYSTEM.
pub const SDDL_SYSTEM: &str = "D:P(A;;GA;;;SY)";
/// SYSTEM and administrators full, interactive users read/write.
pub const SDDL_CONTROL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";

pub struct Pipe {
    h: HANDLE,
    read_ev: HANDLE,
    write_ev: HANDLE,
    write_lock: Mutex<()>,
    read_lock: Mutex<()>,
}

unsafe impl Send for Pipe {}
unsafe impl Sync for Pipe {}

impl Drop for Pipe {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.h);
            let _ = CloseHandle(self.read_ev);
            let _ = CloseHandle(self.write_ev);
        }
    }
}

fn event() -> Result<HANDLE> {
    Ok(unsafe { CreateEventW(None, true, false, PCWSTR::null())? })
}

pub struct SecurityAttrs {
    sd: PSECURITY_DESCRIPTOR,
    pub sa: SECURITY_ATTRIBUTES,
}

impl SecurityAttrs {
    pub fn new(sddl: &str) -> Result<SecurityAttrs> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from(sddl), SDDL_REVISION_1, &mut sd, None)?;
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        Ok(SecurityAttrs { sd, sa })
    }
}

impl Drop for SecurityAttrs {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.sd.0)));
        }
    }
}

impl Pipe {
    pub fn server(name: &str, sddl: &str, first: bool) -> Result<Pipe> {
        let sa = SecurityAttrs::new(sddl)?;
        let mut open = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let h = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(name),
                open,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                1 << 20,
                1 << 20,
                0,
                Some(&sa.sa),
            )
        };
        if h.is_invalid() {
            bail!("CreateNamedPipe {name}: {}", windows::core::Error::from_win32());
        }
        Ok(Pipe { h, read_ev: event()?, write_ev: event()?, write_lock: Mutex::new(()), read_lock: Mutex::new(()) })
    }

    /// Wait for a client; `None` waits forever.
    pub fn accept(&self, timeout: Option<Duration>) -> Result<()> {
        let mut ov = OVERLAPPED { hEvent: self.read_ev, ..Default::default() };
        unsafe {
            match ConnectNamedPipe(self.h, Some(&mut ov)) {
                Ok(()) => return Ok(()),
                Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => return Ok(()),
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {}
                Err(e) => return Err(e.into()),
            }
            let ms = timeout.map(|d| d.as_millis() as u32).unwrap_or(u32::MAX);
            if WaitForSingleObject(self.read_ev, ms) != WAIT_OBJECT_0 {
                let _ = windows::Win32::System::IO::CancelIoEx(self.h, Some(&ov));
                bail!("no client connected");
            }
            let mut n = 0u32;
            GetOverlappedResult(self.h, &ov, &mut n, false)?;
        }
        Ok(())
    }

    pub fn connect(name: &str) -> Result<Pipe> {
        let wide = HSTRING::from(name);
        for _ in 0..50 {
            let r = unsafe {
                CreateFileW(
                    &wide,
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_MODE(0),
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            };
            match r {
                Ok(h) => {
                    return Ok(Pipe { h, read_ev: event()?, write_ev: event()?, write_lock: Mutex::new(()), read_lock: Mutex::new(()) });
                }
                Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => unsafe {
                    let _ = WaitNamedPipeW(&wide, 200);
                },
                Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => return Err(e).context("opening pipe"),
            }
        }
        bail!("pipe {name} not available")
    }

    fn io_read(&self, buf: &mut [u8]) -> Result<usize> {
        let mut ov = OVERLAPPED { hEvent: self.read_ev, ..Default::default() };
        unsafe {
            match ReadFile(self.h, Some(buf), None, Some(&mut ov)) {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {}
                Err(e) => return Err(e.into()),
            }
            let mut n = 0u32;
            GetOverlappedResult(self.h, &ov, &mut n, true)?;
            Ok(n as usize)
        }
    }

    fn io_write(&self, buf: &[u8]) -> Result<usize> {
        let mut ov = OVERLAPPED { hEvent: self.write_ev, ..Default::default() };
        unsafe {
            match WriteFile(self.h, Some(buf), None, Some(&mut ov)) {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {}
                Err(e) => return Err(e.into()),
            }
            let mut n = 0u32;
            GetOverlappedResult(self.h, &ov, &mut n, true)?;
            Ok(n as usize)
        }
    }

    pub fn read_exact(&self, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            let n = self.io_read(buf)?;
            if n == 0 {
                bail!("pipe closed");
            }
            buf = &mut buf[n..];
        }
        Ok(())
    }

    pub fn write_all(&self, mut buf: &[u8]) -> Result<()> {
        while !buf.is_empty() {
            let n = self.io_write(buf)?;
            if n == 0 {
                bail!("pipe closed");
            }
            buf = &buf[n..];
        }
        Ok(())
    }

    pub fn read_frame(&self) -> Result<Vec<u8>> {
        let _g = self.read_lock.lock().unwrap();
        let mut len = [0u8; 4];
        self.read_exact(&mut len)?;
        let len = u32::from_le_bytes(len) as usize;
        if len > 64 << 20 {
            bail!("frame too large");
        }
        let mut v = vec![0u8; len];
        self.read_exact(&mut v)?;
        Ok(v)
    }

    pub fn write_frame(&self, data: &[u8]) -> Result<()> {
        self.write_frame_parts(&[data])
    }

    /// Writes a length-prefixed frame from multiple slices. Small frames are
    /// coalesced into a single WriteFile; large payloads (video frames, big
    /// clipboards) are written straight from the caller's slices without copying.
    pub fn write_frame_parts(&self, parts: &[&[u8]]) -> Result<()> {
        let _g = self.write_lock.lock().unwrap();
        let total: usize = parts.iter().map(|p| p.len()).sum();
        let len_bytes = (total as u32).to_le_bytes();
        if total <= 4096 {
            let mut buf = Vec::with_capacity(4 + total);
            buf.extend_from_slice(&len_bytes);
            for p in parts {
                buf.extend_from_slice(p);
            }
            return self.write_all(&buf);
        }
        self.write_all(&len_bytes)?;
        for p in parts {
            if !p.is_empty() {
                self.write_all(p)?;
            }
        }
        Ok(())
    }

    pub fn disconnect(&self) {
        unsafe {
            let _ = FlushFileBuffers(self.h);
            let _ = DisconnectNamedPipe(self.h);
        }
    }
}

/// One-shot JSON request to the service's control pipe.
pub fn request(req: &serde_json::Value) -> Result<serde_json::Value> {
    let p = Pipe::connect(super::CONTROL_PIPE)?;
    p.write_frame(req.to_string().as_bytes())?;
    let resp = p.read_frame()?;
    Ok(serde_json::from_slice(&resp)?)
}
