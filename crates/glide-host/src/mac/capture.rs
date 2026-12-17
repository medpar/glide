//! ScreenCaptureKit: one screen, scaled on the GPU to the size being sent,
//! in the pixel format the encoder takes, without the pointer (the viewer
//! draws its own). Only frames with new content are kept; a still screen
//! sends nothing until it changes. The same kind of stream carries the
//! Mac's sound (audio.rs).

use anyhow::{Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::{CGDirectDisplayID, kCGColorSpaceSRGB, kCGDisplayStreamYCbCrMatrix_ITU_R_709_2};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::CVPixelBuffer;
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::*;
use std::ffi::c_void;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::warn;

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    fn IOSurfaceIncrementUseCount(surface: *mut c_void);
    fn IOSurfaceDecrementUseCount(surface: *mut c_void);
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferGetIOSurface(buffer: &CVPixelBuffer) -> *mut c_void;
}

/// A captured frame, kept as it was for as long as it's held: the window
/// server reuses a frame's surface for a later frame unless it is marked in
/// use, which a reference alone doesn't do. Refinement encodes the same frame
/// again up to a second later, so that would mix old and new pictures.
pub struct Frame(CFRetained<CVPixelBuffer>);

impl Frame {
    pub fn buffer(&self) -> &CVPixelBuffer {
        &self.0
    }

    fn hold(buffer: CFRetained<CVPixelBuffer>) -> Frame {
        // SAFETY: the surface (if any) lives as long as the buffer.
        unsafe {
            let surface = CVPixelBufferGetIOSurface(&buffer);
            if !surface.is_null() {
                IOSurfaceIncrementUseCount(surface);
            }
        }
        Frame(buffer)
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: undoes `hold` on the same surface.
        unsafe {
            let surface = CVPixelBufferGetIOSurface(&self.0);
            if !surface.is_null() {
                IOSurfaceDecrementUseCount(surface);
            }
        }
    }
}

// SAFETY: CVPixelBuffers and IOSurfaces are thread-safe reference-counted objects.
unsafe impl Send for Frame {}

pub type OnAudio = Box<dyn Fn(&CMSampleBuffer) + Send + Sync>;

/// What the stream's callbacks share with the engine.
struct Shared {
    latest: Mutex<Option<Frame>>,
    /// Wakes the engine: a frame arrived or the stream stopped.
    wake: Box<dyn Fn() + Send + Sync>,
    on_audio: Option<OnAudio>,
    stopped: Mutex<Option<String>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop.
    #[unsafe(super(NSObject))]
    #[name = "GlideCaptureOutput"]
    #[ivars = Arc<Shared>]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            let shared = self.ivars();
            if kind == SCStreamOutputType::Audio {
                if let Some(f) = &shared.on_audio {
                    f(sample);
                }
            } else if kind == SCStreamOutputType::Screen && frame_complete(sample) {
                // SAFETY: CoreMedia getter on a valid sample buffer.
                if let Some(image) = unsafe { sample.image_buffer() } {
                    *shared.latest.lock().unwrap() = Some(Frame::hold(image));
                    (shared.wake)();
                }
            }
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            let shared = self.ivars();
            *shared.stopped.lock().unwrap() = Some(error.localizedDescription().to_string());
            (shared.wake)();
        }
    }
);

impl Output {
    fn new(shared: Arc<Shared>) -> Retained<Output> {
        let this = Output::alloc().set_ivars(shared);
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    }
}

/// Whether ScreenCaptureKit says the frame has new content (not an idle
/// repeat of the last one, a blank or a suspended screen).
fn frame_complete(sample: &CMSampleBuffer) -> bool {
    // SAFETY: CoreMedia getter; ScreenCaptureKit attaches one dictionary.
    let Some(list) = (unsafe { sample.sample_attachments_array(false) }) else { return false };
    let list: &CFArray<CFDictionary<CFString, CFType>> = unsafe { list.cast_unchecked() };
    let Some(info) = list.get(0) else { return false };
    // SAFETY: SCStreamFrameInfo keys are NSStrings, toll-free bridged to CFString.
    let key: &CFString = unsafe { &*(SCStreamFrameInfoStatus as *const NSString as *const CFString) };
    let status = info.get(key).and_then(|v| v.downcast_ref::<CFNumber>().and_then(|n| n.as_isize()));
    status == Some(SCFrameStatus::Complete.0)
}

/// A running stream; stops when dropped.
pub struct Stream {
    stream: Retained<SCStream>,
    _output: Retained<Output>,
    _queue: DispatchRetained<DispatchQueue>,
    shared: Arc<Shared>,
}

// SAFETY: SCStream may be started, updated and stopped from any thread.
unsafe impl Send for Stream {}

/// What to capture: a screen at a size and rate, or its sound.
pub struct Setup {
    pub display: CGDirectDisplayID,
    pub size: (u32, u32),
    pub fps: u32,
    /// A CoreVideo pixel format ('420v', '420f').
    pub format: u32,
}

impl Stream {
    /// Captures a screen; `wake` runs on ScreenCaptureKit's queue for every
    /// new frame and when the stream stops.
    pub fn video(setup: &Setup, wake: impl Fn() + Send + Sync + 'static) -> Result<Stream> {
        // SAFETY: a new configuration object; the CoreGraphics constants live forever.
        let config = unsafe {
            let c = SCStreamConfiguration::new();
            c.setWidth(setup.size.0 as usize);
            c.setHeight(setup.size.1 as usize);
            c.setMinimumFrameInterval(CMTime::new(1, setup.fps.max(1) as i32));
            c.setPixelFormat(setup.format);
            c.setShowsCursor(false);
            // One frame being encoded, one kept for refinement, one arriving.
            c.setQueueDepth(5);
            c.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
            c.setColorSpaceName(kCGColorSpaceSRGB);
            c
        };
        Self::start(setup.display, &config, Box::new(wake), None, SCStreamOutputType::Screen, "capture")
    }

    /// The Mac's sound, 48 kHz stereo, without this process's own.
    pub fn audio(display: CGDirectDisplayID, on_audio: OnAudio) -> Result<Stream> {
        // SAFETY: a new configuration object.
        let config = unsafe {
            let c = SCStreamConfiguration::new();
            c.setCapturesAudio(true);
            c.setSampleRate(glide_core::audio::SAMPLE_RATE as isize);
            c.setChannelCount(glide_core::audio::CHANNELS as isize);
            c.setExcludesCurrentProcessAudio(true);
            // The picture isn't used: as small and rare as it gets.
            c.setWidth(16);
            c.setHeight(16);
            c.setMinimumFrameInterval(CMTime::new(1, 1));
            c.setQueueDepth(3);
            c
        };
        Self::start(display, &config, Box::new(|| {}), Some(on_audio), SCStreamOutputType::Audio, "sound")
    }

    fn start(
        display: CGDirectDisplayID,
        config: &SCStreamConfiguration,
        wake: Box<dyn Fn() + Send + Sync>,
        on_audio: Option<OnAudio>,
        kind: SCStreamOutputType,
        label: &str,
    ) -> Result<Stream> {
        let target = shareable_display(display)?;
        let shared = Arc::new(Shared { latest: Mutex::new(None), wake, on_audio, stopped: Mutex::new(None) });
        let output = Output::new(shared.clone());
        let attr = DispatchQueueAttr::with_qos_class(DispatchQueueAttr::SERIAL, DispatchQoS::UserInteractive, 0);
        let queue = DispatchQueue::new(&format!("io.github.medpar.glide.{label}"), Some(&attr));
        // SAFETY: valid objects; the output and queue are kept alive by Stream.
        let stream = unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &target, &NSArray::new());
            let stream = SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, config, Some(ProtocolObject::from_ref(&*output)));
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(ProtocolObject::from_ref(&*output), kind, Some(&queue))
                .map_err(|e| anyhow!("{label}: {}", e.localizedDescription()))?;
            if kind == SCStreamOutputType::Audio {
                // The picture of a sound-only stream goes nowhere; giving it a
                // receiver keeps ScreenCaptureKit from complaining about it.
                let _ = stream.addStreamOutput_type_sampleHandlerQueue_error(ProtocolObject::from_ref(&*output), SCStreamOutputType::Screen, Some(&queue));
            }
            stream
        };
        let (tx, rx) = channel();
        let done = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: ScreenCaptureKit passes a valid error or null.
            let _ = tx.send(unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string()));
        });
        // SAFETY: a valid stream and block.
        unsafe { stream.startCaptureWithCompletionHandler(Some(&done)) };
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(None) => Ok(Stream { stream, _output: output, _queue: queue, shared }),
            Ok(Some(e)) => bail!("{label}: {e}"),
            Err(_) => bail!("{label}: ScreenCaptureKit didn't start"),
        }
    }

    /// The newest frame with new content since the last call.
    pub fn take(&self) -> Option<Frame> {
        self.shared.latest.lock().unwrap().take()
    }

    /// Why the stream stopped by itself, if it did.
    pub fn stopped(&self) -> Option<String> {
        self.shared.stopped.lock().unwrap().clone()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let (tx, rx) = channel();
        let done = RcBlock::new(move |_error: *mut NSError| {
            let _ = tx.send(());
        });
        // SAFETY: a valid stream and block.
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&done)) };
        if rx.recv_timeout(Duration::from_secs(2)).is_err() {
            warn!("ScreenCaptureKit took long to stop");
        }
    }
}

/// The screen as ScreenCaptureKit knows it. Fails when Screen Recording
/// isn't allowed.
fn shareable_display(id: CGDirectDisplayID) -> Result<Retained<SCDisplay>> {
    let (tx, rx) = channel();
    let done = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        // SAFETY: ScreenCaptureKit passes a valid object or null for each.
        let r = match unsafe { Retained::retain(content) } {
            Some(c) => Ok(c),
            None => Err(unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string()).unwrap_or_else(|| "no screens to capture".into())),
        };
        let _ = tx.send(r);
    });
    // SAFETY: a valid block.
    unsafe { SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(true, true, &done) };
    let content = match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => bail!("{e}"),
        Err(_) => bail!("ScreenCaptureKit didn't list the screens"),
    };
    // SAFETY: getters on a valid object.
    unsafe { content.displays() }.iter().find(|d| unsafe { d.displayID() } == id).ok_or_else(|| anyhow!("screen {id} isn't available to capture"))
}
