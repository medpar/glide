//! The source's one stream. Each request gets the newest picture from the
//! Glide agent, scaled to the size the app chose if needed, or black when
//! the Mac isn't sending. Samples come from a fixed pool.

use crate::exports::LIVE;
use crate::ring::{self, Ring};
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, E_POINTER, HANDLE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Memory::{FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows_core::{GUID, HRESULT, HSTRING, IUnknown, Interface, Ref, Result, implement};

/// Enough for Frame Server and two apps to hold a few pictures each.
const POOL: u32 = 10;

/// The agent's shared pictures, once it has created them.
struct Mapping {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    ring: Ring,
}

// The handle and view belong to this process and are used under the stream's lock.
unsafe impl Send for Mapping {}

impl Mapping {
    fn open() -> Option<Mapping> {
        unsafe {
            let handle = OpenFileMappingW((FILE_MAP_READ | FILE_MAP_WRITE).0, false, &HSTRING::from(ring::NAME)).ok()?;
            let view = MapViewOfFile(handle, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, ring::TOTAL_BYTES);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                return None;
            }
            let ring = Ring::new(view.Value as *mut u8);
            Some(Mapping { handle, view, ring })
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        self.ring.mark_stopped();
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

#[implement(IMFMediaStream2)]
pub struct Stream {
    queue: IMFMediaEventQueue,
    descriptor: IMFStreamDescriptor,
    inner: Mutex<Inner>,
}

struct Inner {
    /// Dropped at shutdown, which breaks the source ↔ stream cycle.
    source: Option<IMFMediaSource>,
    running: bool,
    provided_allocator: Option<IMFVideoSampleAllocator>,
    allocator: Option<IMFVideoSampleAllocator>,
    media_type: Option<IMFMediaType>,
    width: u32,
    height: u32,
    fps: u32,
    /// Picture duration in 100 ns units.
    duration: i64,
    next_at: Option<Instant>,
    mapping: Option<Mapping>,
    /// When opening the mapping was last tried.
    tried_at: Option<Instant>,
    picture: Vec<u8>,
}

impl Stream {
    pub fn new(source: IMFMediaSource, descriptor: IMFStreamDescriptor) -> Result<Self> {
        LIVE.fetch_add(1, Ordering::AcqRel);
        Ok(Self {
            queue: unsafe { MFCreateEventQueue()? },
            descriptor,
            inner: Mutex::new(Inner {
                source: Some(source),
                running: false,
                provided_allocator: None,
                allocator: None,
                media_type: None,
                width: 1280,
                height: 720,
                fps: 30,
                duration: 333_333,
                next_at: None,
                mapping: None,
                tried_at: None,
                picture: Vec::new(),
            }),
        })
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn is_running(&self) -> bool {
        self.inner().running
    }

    pub fn set_allocator(&self, allocator: IMFVideoSampleAllocator) -> Result<()> {
        let mut inner = self.inner();
        if inner.source.is_none() {
            return Err(MF_E_SHUTDOWN.into());
        }
        if inner.running {
            return Err(MF_E_INVALIDREQUEST.into());
        }
        inner.provided_allocator = Some(allocator);
        Ok(())
    }

    /// Start with the media type the app chose on `descriptor`.
    pub fn start(&self, descriptor: &IMFStreamDescriptor, now: &PROPVARIANT) -> Result<()> {
        self.start_with(Some(descriptor), now, true)
    }

    fn start_with(&self, descriptor: Option<&IMFStreamDescriptor>, now: &PROPVARIANT, send_event: bool) -> Result<()> {
        let mut inner = self.inner();
        if inner.source.is_none() {
            return Err(MF_E_SHUTDOWN.into());
        }
        unsafe {
            let media_type = match descriptor {
                Some(d) => d.GetMediaTypeHandler()?.GetCurrentMediaType()?,
                None => match inner.media_type.clone() {
                    Some(t) => t,
                    None => self.descriptor.GetMediaTypeHandler()?.GetCurrentMediaType()?,
                },
            };
            let size = media_type.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (w, h) = ((size >> 32) as u32, size as u32);
            if w == 0 || h == 0 || w > ring::MAX_WIDTH || h > ring::MAX_HEIGHT {
                return Err(MF_E_INVALIDMEDIATYPE.into());
            }
            let rate = media_type.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or((30 << 32) | 1);
            let (num, den) = ((rate >> 32).max(1) as i64, (rate & 0xFFFF_FFFF).max(1) as i64);
            inner.width = w;
            inner.height = h;
            inner.fps = (num / den).clamp(1, 120) as u32;
            inner.duration = 10_000_000 * den / num;
            inner.media_type = Some(media_type.clone());
            if !inner.running || inner.allocator.is_none() {
                let allocator = match inner.provided_allocator.clone() {
                    Some(a) => a,
                    None => {
                        let mut raw = std::ptr::null_mut();
                        MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
                        if raw.is_null() {
                            return Err(E_POINTER.into());
                        }
                        IMFVideoSampleAllocator::from_raw(raw)
                    }
                };
                let _ = allocator.UninitializeSampleAllocator();
                allocator.InitializeSampleAllocator(POOL, &media_type)?;
                inner.allocator = Some(allocator);
            }
        }
        inner.next_at = None;
        inner.running = true;
        // Signal camera demand immediately on stream start so the Mac wakes up
        // without waiting for the first RequestSample tick.
        if inner.mapping.is_none() {
            inner.tried_at = Some(Instant::now());
            inner.mapping = Mapping::open();
        }
        if let Some(m) = &inner.mapping {
            let now_ms = unsafe { GetTickCount64() };
            m.ring.mark_read(now_ms, inner.width, inner.height, inner.fps);
        }
        drop(inner);
        if send_event {
            unsafe { self.queue.QueueEventParamVar(MEStreamStarted.0 as u32, &GUID::zeroed(), HRESULT(0), now)? };
        }
        Ok(())
    }

    pub fn stop(&self, send_event: bool) -> Result<()> {
        let mut inner = self.inner();
        inner.running = false;
        inner.next_at = None;
        if let Some(m) = &inner.mapping {
            m.ring.mark_stopped();
        }
        if let Some(a) = inner.allocator.take() {
            unsafe {
                let _ = a.UninitializeSampleAllocator();
            }
        }
        drop(inner);
        if send_event {
            let now = PROPVARIANT::default();
            unsafe { self.queue.QueueEventParamVar(MEStreamStopped.0 as u32, &GUID::zeroed(), HRESULT(0), &now)? };
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        let mut inner = self.inner();
        inner.running = false;
        inner.source = None;
        inner.allocator = None;
        inner.provided_allocator = None;
        inner.media_type = None;
        inner.mapping = None;
        drop(inner);
        unsafe {
            let _ = self.queue.Shutdown();
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

impl IMFMediaEventGenerator_Impl for Stream_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        unsafe { self.queue.GetEvent(flags.0) }
    }
    fn BeginGetEvent(&self, callback: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        unsafe { self.queue.BeginGetEvent(callback.as_ref(), state.as_ref()) }
    }
    fn EndGetEvent(&self, result: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        unsafe { self.queue.EndGetEvent(result.as_ref()) }
    }
    fn QueueEvent(&self, kind: u32, extended: *const GUID, status: HRESULT, value: *const PROPVARIANT) -> Result<()> {
        unsafe { self.queue.QueueEventParamVar(kind, extended, status, value) }
    }
}

impl IMFMediaStream_Impl for Stream_Impl {
    fn GetMediaSource(&self) -> Result<IMFMediaSource> {
        self.inner().source.clone().ok_or_else(|| MF_E_SHUTDOWN.into())
    }

    fn GetStreamDescriptor(&self) -> Result<IMFStreamDescriptor> {
        if self.inner().source.is_none() {
            return Err(MF_E_SHUTDOWN.into());
        }
        Ok(self.descriptor.clone())
    }

    fn RequestSample(&self, token: Ref<IUnknown>) -> Result<()> {
        // Keep to the frame rate: apps ask as fast as they can.
        let wait_until = {
            let inner = self.inner();
            if inner.source.is_none() {
                return Err(MF_E_SHUTDOWN.into());
            }
            if !inner.running {
                return Err(MF_E_INVALIDREQUEST.into());
            }
            inner.next_at
        };
        if let Some(at) = wait_until {
            let now = Instant::now();
            if now < at {
                std::thread::sleep((at - now).min(Duration::from_millis(100)));
            }
        }
        let mut guard = self.inner();
        let inner = &mut *guard;
        if inner.source.is_none() {
            return Err(MF_E_SHUTDOWN.into());
        }
        let (true, Some(allocator)) = (inner.running, inner.allocator.clone()) else {
            return Err(MF_E_INVALIDREQUEST.into());
        };
        let step = Duration::from_nanos(inner.duration.max(1) as u64 * 100);
        let now = Instant::now();
        inner.next_at = Some(match inner.next_at {
            Some(prev) if prev + step > now => prev + step,
            _ => now + step,
        });
        let now_ms = unsafe { GetTickCount64() };
        if inner.mapping.is_none() && inner.tried_at.is_none_or(|t| t.elapsed() > Duration::from_millis(200)) {
            inner.tried_at = Some(Instant::now());
            inner.mapping = Mapping::open();
        }
        let (w, h) = (inner.width, inner.height);
        let mut have = None;
        if let Some(m) = &inner.mapping {
            m.ring.mark_read(now_ms, w, h, inner.fps);
            have = m.ring.read(now_ms, &mut inner.picture);
        }
        unsafe {
            let sample = allocator.AllocateSample()?;
            let buffer = sample.GetBufferByIndex(0)?;
            write_picture(&buffer, have.map(|(sw, sh, _)| (&inner.picture[..], sw, sh)), w, h)?;
            let pts = MFGetSystemTime();
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(inner.duration)?;
            sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
            if let Some(token) = token.as_ref() {
                sample.SetUnknown(&MFSampleExtension_Token, token)?;
            }
            drop(guard);
            self.queue.QueueEventParamUnk(MEMediaSample.0 as u32, &GUID::zeroed(), HRESULT(0), &sample)
        }
    }
}

/// Fill `buffer` (NV12, `w` × `h`) from a picture, or with black.
unsafe fn write_picture(buffer: &IMFMediaBuffer, picture: Option<(&[u8], u32, u32)>, w: u32, h: u32) -> Result<()> {
    let fill = |dst: &mut [u8], pitch: usize| match picture {
        Some((src, sw, sh)) if ring::scale_nv12(src, sw, sh, dst, w, h, pitch) => {}
        _ => ring::black_nv12(dst, w, h, pitch),
    };
    let rows = (h as usize) * 3 / 2;
    if let Ok(b2) = buffer.cast::<IMF2DBuffer2>() {
        let mut scan0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        let mut start = std::ptr::null_mut();
        let mut len = 0u32;
        unsafe { b2.Lock2DSize(MF2DBuffer_LockFlags_Write, &mut scan0, &mut pitch, &mut start, &mut len)? };
        // Bottom-up buffers (negative pitch) never happen for NV12; refuse them.
        if scan0.is_null() || pitch < w as i32 || (len as usize) < pitch as usize * rows {
            let _ = unsafe { b2.Unlock2D() };
            return Err(E_POINTER.into());
        }
        let dst = unsafe { std::slice::from_raw_parts_mut(scan0, pitch as usize * rows) };
        fill(dst, pitch as usize);
        unsafe { b2.Unlock2D()? };
        let _ = unsafe { buffer.SetCurrentLength(w * h * 3 / 2) };
        return Ok(());
    }
    let mut data = std::ptr::null_mut();
    let mut max = 0u32;
    unsafe { buffer.Lock(&mut data, Some(&mut max), None)? };
    let need = w as usize * rows;
    if data.is_null() || (max as usize) < need {
        let _ = unsafe { buffer.Unlock() };
        return Err(E_POINTER.into());
    }
    let dst = unsafe { std::slice::from_raw_parts_mut(data, need) };
    fill(dst, w as usize);
    unsafe {
        buffer.Unlock()?;
        buffer.SetCurrentLength(need as u32)
    }
}

impl IMFMediaStream2_Impl for Stream_Impl {
    fn SetStreamState(&self, state: MF_STREAM_STATE) -> Result<()> {
        if state == MF_STREAM_STATE_RUNNING {
            if self.is_running() {
                return Ok(());
            }
            return self.start_with(None, &PROPVARIANT::default(), false);
        }
        if state == MF_STREAM_STATE_STOPPED {
            return self.stop(false);
        }
        Err(MF_E_INVALID_STATE_TRANSITION.into())
    }

    fn GetStreamState(&self) -> Result<MF_STREAM_STATE> {
        Ok(if self.is_running() { MF_STREAM_STATE_RUNNING } else { MF_STREAM_STATE_STOPPED })
    }
}
