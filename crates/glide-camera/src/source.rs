//! The media source: one live colour stream of NV12 pictures at 30 frames a
//! second, in the sizes video-call apps ask for, shared between apps by
//! Frame Server.

use crate::exports::LIVE;
use crate::stream::Stream;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, E_POINTER, ERROR_SET_NOT_FOUND};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, IKsControl_Impl, KSCAMERAPROFILE_Legacy, KSIDENTIFIER, PINNAME_VIDEO_CAPTURE,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Variant::VT_I8;
use windows_core::{ComObject, GUID, HRESULT, IUnknown, Interface, PCWSTR, Ref, Result, implement, s, w};

pub const FPS: u32 = 30;

/// Sizes offered, the default first. 16:9 sizes come straight from the
/// Mac's camera; 640×480 is cropped by the Mac.
pub const SIZES: [(u32, u32); 4] = [(1280, 720), (1920, 1080), (640, 360), (640, 480)];

pub fn prop_i64(value: i64) -> PROPVARIANT {
    PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_I8,
                Anonymous: PROPVARIANT_0_0_0 { hVal: value },
                ..Default::default()
            }),
        },
    }
}

fn media_type(width: u32, height: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, ((FPS as u64) << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        t.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        t.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
        t.SetUINT32(&MF_MT_SAMPLE_SIZE, width * height * 3 / 2)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        Ok(t)
    }
}

/// A sensor profile collection for Frame Server, when this Windows has the
/// functions (loaded at run time so the DLL loads everywhere).
fn sensor_profiles() -> Option<IMFSensorProfileCollection> {
    type CreateCollection = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
    type CreateProfile = unsafe extern "system" fn(*const GUID, u32, PCWSTR, *mut *mut c_void) -> HRESULT;
    unsafe {
        let dll = LoadLibraryExW(w!("mfsensorgroup.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let create_collection: CreateCollection = std::mem::transmute(GetProcAddress(dll, s!("MFCreateSensorProfileCollection"))?);
        let create_profile: CreateProfile = std::mem::transmute(GetProcAddress(dll, s!("MFCreateSensorProfile"))?);
        let mut raw = std::ptr::null_mut();
        create_collection(&mut raw).ok().ok()?;
        if raw.is_null() {
            return None;
        }
        let collection = IMFSensorProfileCollection::from_raw(raw);
        let mut raw = std::ptr::null_mut();
        create_profile(&KSCAMERAPROFILE_Legacy, 0, PCWSTR::null(), &mut raw).ok().ok()?;
        if raw.is_null() {
            return None;
        }
        let legacy = IMFSensorProfile::from_raw(raw);
        legacy.AddProfileFilter(0, w!("((RES==;FRT<=30,1;SUT==))")).ok()?;
        collection.AddProfile(&legacy).ok()?;
        // The DLL stays loaded: the collection's code lives in it.
        Some(collection)
    }
}

pub fn create(activate_attrs: Option<&IMFAttributes>) -> Result<IMFMediaSourceEx> {
    unsafe {
        let mut types = Vec::new();
        for (w, h) in SIZES {
            types.push(Some(media_type(w, h)?));
        }
        let descriptor = MFCreateStreamDescriptor(0, &types)?;
        descriptor.GetMediaTypeHandler()?.SetCurrentMediaType(types[0].as_ref())?;
        let mut stream_attributes = None;
        MFCreateAttributes(&mut stream_attributes, 4)?;
        let stream_attributes = stream_attributes.ok_or(windows_core::Error::from(E_POINTER))?;
        stream_attributes.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
        stream_attributes.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
        stream_attributes.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
        stream_attributes.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MFFrameSourceTypes_Color.0 as u32)?;
        stream_attributes.CopyAllItems(&descriptor)?;
        let presentation = MFCreatePresentationDescriptor(Some(&[Some(descriptor.clone())]))?;
        presentation.SelectStream(0)?;
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 2)?;
        let attributes = attributes.ok_or(windows_core::Error::from(E_POINTER))?;
        if let Some(a) = activate_attrs {
            let _ = a.CopyAllItems(&attributes);
        }
        if let Some(profiles) = sensor_profiles() {
            let _ = attributes.SetUnknown(&MF_DEVICEMFT_SENSORPROFILE_COLLECTION, &profiles);
        }
        let source = ComObject::new(Source {
            queue: MFCreateEventQueue()?,
            attributes,
            presentation,
            stream_attributes,
            stream: Mutex::new(None),
        });
        let stream = ComObject::new(Stream::new(source.cast()?, descriptor)?);
        *source.stream.lock().unwrap_or_else(|p| p.into_inner()) = Some(stream);
        LIVE.fetch_add(1, Ordering::AcqRel);
        Ok(source.into_interface())
    }
}

#[implement(IMFMediaSourceEx, IMFGetService, IKsControl, IMFSampleAllocatorControl)]
struct Source {
    queue: IMFMediaEventQueue,
    attributes: IMFAttributes,
    presentation: IMFPresentationDescriptor,
    stream_attributes: IMFAttributes,
    /// None after Shutdown.
    stream: Mutex<Option<ComObject<Stream>>>,
}

impl Drop for Source {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Source {
    fn stream(&self) -> Result<ComObject<Stream>> {
        self.stream.lock().unwrap_or_else(|p| p.into_inner()).clone().ok_or_else(|| MF_E_SHUTDOWN.into())
    }
}

impl IMFMediaEventGenerator_Impl for Source_Impl {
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

impl IMFMediaSource_Impl for Source_Impl {
    fn GetCharacteristics(&self) -> Result<u32> {
        self.stream()?;
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }

    fn CreatePresentationDescriptor(&self) -> Result<IMFPresentationDescriptor> {
        self.stream()?;
        unsafe { self.presentation.Clone() }
    }

    fn Start(&self, presentation: Ref<IMFPresentationDescriptor>, time_format: *const GUID, _start: *const PROPVARIANT) -> Result<()> {
        let stream = self.stream()?;
        let presentation = presentation.ok()?;
        if !time_format.is_null() && unsafe { *time_format } != GUID::zeroed() {
            return Err(MF_E_UNSUPPORTED_TIME_FORMAT.into());
        }
        let start_pos = prop_i64(unsafe { MFGetSystemTime() });
        unsafe {
            for i in 0..presentation.GetStreamDescriptorCount()? {
                let mut selected = Default::default();
                let mut descriptor = None;
                presentation.GetStreamDescriptorByIndex(i, &mut selected, &mut descriptor)?;
                let descriptor = descriptor.ok_or(windows_core::Error::from(E_POINTER))?;
                if descriptor.GetStreamIdentifier()? != 0 {
                    return Err(E_INVALIDARG.into());
                }
                if selected.as_bool() {
                    let event = if stream.is_running() { MEUpdatedStream } else { MENewStream };
                    self.queue.QueueEventParamUnk(event.0 as u32, &GUID::zeroed(), HRESULT(0), &stream.to_interface::<IUnknown>())?;
                    stream.start(&descriptor, &start_pos)?;
                } else if stream.is_running() {
                    stream.stop(true)?;
                }
            }
            self.queue.QueueEventParamVar(MESourceStarted.0 as u32, &GUID::zeroed(), HRESULT(0), &start_pos)
        }
    }

    fn Stop(&self) -> Result<()> {
        let stream = self.stream()?;
        if stream.is_running() {
            stream.stop(true)?;
        }
        let stop_pos = prop_i64(unsafe { MFGetSystemTime() });
        unsafe { self.queue.QueueEventParamVar(MESourceStopped.0 as u32, &GUID::zeroed(), HRESULT(0), &stop_pos) }
    }

    fn Pause(&self) -> Result<()> {
        Err(MF_E_INVALID_STATE_TRANSITION.into())
    }

    fn Shutdown(&self) -> Result<()> {
        if let Some(stream) = self.stream.lock().unwrap_or_else(|p| p.into_inner()).take() {
            stream.shutdown();
        }
        unsafe { self.queue.Shutdown() }
    }
}

impl IMFMediaSourceEx_Impl for Source_Impl {
    fn GetSourceAttributes(&self) -> Result<IMFAttributes> {
        Ok(self.attributes.clone())
    }

    fn GetStreamAttributes(&self, id: u32) -> Result<IMFAttributes> {
        if id != 0 {
            return Err(E_INVALIDARG.into());
        }
        Ok(self.stream_attributes.clone())
    }

    fn SetD3DManager(&self, _manager: Ref<IUnknown>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IMFSampleAllocatorControl_Impl for Source_Impl {
    fn SetDefaultAllocator(&self, id: u32, allocator: Ref<IUnknown>) -> Result<()> {
        if id != 0 {
            return Err(E_INVALIDARG.into());
        }
        let stream = self.stream()?;
        let allocator: IMFVideoSampleAllocator = allocator.ok()?.cast()?;
        stream.set_allocator(allocator)
    }

    fn GetAllocatorUsage(&self, id: u32, input_id: *mut u32, usage: *mut MFSampleAllocatorUsage) -> Result<()> {
        if id != 0 {
            return Err(E_INVALIDARG.into());
        }
        if input_id.is_null() || usage.is_null() {
            return Err(E_POINTER.into());
        }
        self.stream()?;
        unsafe {
            *input_id = 0;
            *usage = MFSampleAllocatorUsage_UsesProvidedAllocator;
        }
        Ok(())
    }
}

impl IMFGetService_Impl for Source_Impl {
    fn GetService(&self, _service: *const GUID, _iid: *const GUID, _out: *mut *mut c_void) -> Result<()> {
        Err(MF_E_UNSUPPORTED_SERVICE.into())
    }
}

/// No camera controls: focus, exposure and the like stay on the Mac.
impl IKsControl_Impl for Source_Impl {
    fn KsProperty(&self, _: *const KSIDENTIFIER, _: u32, _: *mut c_void, _: u32, _: *mut u32) -> Result<()> {
        Err(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0).into())
    }
    fn KsMethod(&self, _: *const KSIDENTIFIER, _: u32, _: *mut c_void, _: u32, _: *mut u32) -> Result<()> {
        Err(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0).into())
    }
    fn KsEvent(&self, _: *const KSIDENTIFIER, _: u32, _: *mut c_void, _: u32, _: *mut u32) -> Result<()> {
        Err(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0).into())
    }
}
