import AVFoundation
import QuartzCore
import VideoToolbox

/// Sends this Mac's camera to the PC as H.264 while an app there uses
/// Glide Camera, at the size and rate the app asked for. Follows macOS's
/// preferred camera (including Continuity Camera / Studio Display) and
/// recovers automatically across camera hotplug or system interruptions.
final class CameraCapture: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate {
    /// Called with one Annex B frame, whether it is a keyframe, and its size; on the camera queue.
    private let send: (Data, Bool, Int, Int) -> Void
    /// Called on the main thread when macOS refuses the camera.
    var onDenied: (() -> Void)?

    private let queue = DispatchQueue(label: "glide.camera", qos: .userInteractive)
    private let session = AVCaptureSession()
    private let output = AVCaptureVideoDataOutput()
    private var input: AVCaptureDeviceInput?
    private var encoder: VTCompressionSession?
    private var requestedSize = (width: 0, height: 0)
    private var encodedSize = (width: 0, height: 0)
    private var targetFps = 30
    private var directPath = false
    private var forceKey = true
    private var wanted = false
    private var lastFrameTime: CFTimeInterval = 0
    private var observers: [NSObjectProtocol] = []
    private var observingPreferred = false

    init(send: @escaping (Data, Bool, Int, Int) -> Void) {
        self.send = send
        super.init()
        output.alwaysDiscardsLateVideoFrames = true
        output.setSampleBufferDelegate(self, queue: queue)
    }

    deinit {
        removeObservers()
        if let encoder { VTCompressionSessionInvalidate(encoder) }
    }

    /// Main thread. Starts the camera, or updates the size/rate it is sent at.
    func start(width: Int, height: Int, fps: Int = 30) {
        let w = max(160, min(1920, width)) & ~1
        let h = max(120, min(1080, height)) & ~1
        let clampedFps = max(10, min(60, fps))
        wanted = true
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .authorized:
            installObservers()
            queue.async { self.configure(width: w, height: h, fps: clampedFps, forceRebind: false) }
        case .notDetermined:
            AVCaptureDevice.requestAccess(for: .video) { [weak self] granted in
                DispatchQueue.main.async {
                    guard let self, self.wanted else { return }
                    if granted {
                        self.installObservers()
                        self.queue.async { self.configure(width: w, height: h, fps: clampedFps, forceRebind: false) }
                    } else {
                        self.onDenied?()
                    }
                }
            }
        default:
            onDenied?()
        }
    }

    /// Main thread. Adapts camera bitrate between direct (LAN/P2P) and relayed paths.
    func setDirectPath(_ direct: Bool) {
        queue.async {
            guard self.directPath != direct else { return }
            self.directPath = direct
            self.applyBitrate()
        }
    }

    /// Main thread. The camera (and its light) is off once this returns.
    func stop() {
        wanted = false
        removeObservers()
        queue.sync {
            if session.isRunning { session.stopRunning() }
            if let encoder {
                VTCompressionSessionCompleteFrames(encoder, untilPresentationTimeStamp: .invalid)
                VTCompressionSessionInvalidate(encoder)
            }
            encoder = nil
            requestedSize = (0, 0)
            encodedSize = (0, 0)
            lastFrameTime = 0
        }
    }

    func requestKeyframe() {
        queue.async { self.forceKey = true }
    }

    // MARK: Observers (Main thread)

    private func installObservers() {
        guard observers.isEmpty else { return }
        let nc = NotificationCenter.default
        let rebind: (Notification) -> Void = { [weak self] _ in
            guard let self, self.wanted else { return }
            self.queue.async {
                guard self.wanted, self.requestedSize.width > 0 else { return }
                self.configure(width: self.requestedSize.width, height: self.requestedSize.height, fps: self.targetFps, forceRebind: true)
            }
        }
        observers.append(nc.addObserver(forName: AVCaptureDevice.wasConnectedNotification, object: nil, queue: .main, using: rebind))
        observers.append(nc.addObserver(forName: AVCaptureDevice.wasDisconnectedNotification, object: nil, queue: .main, using: rebind))
        observers.append(nc.addObserver(forName: AVCaptureSession.runtimeErrorNotification, object: session, queue: .main, using: rebind))
        observers.append(nc.addObserver(forName: AVCaptureSession.interruptionEndedNotification, object: session, queue: .main) { [weak self] _ in
            guard let self, self.wanted else { return }
            self.queue.async {
                guard self.wanted else { return }
                self.forceKey = true
                if !self.session.isRunning { self.session.startRunning() }
            }
        })
        if !observingPreferred {
            AVCaptureDevice.addObserver(self, forKeyPath: "systemPreferredCamera", options: [.new], context: nil)
            observingPreferred = true
        }
    }

    private func removeObservers() {
        for o in observers { NotificationCenter.default.removeObserver(o) }
        observers.removeAll()
        if observingPreferred {
            AVCaptureDevice.removeObserver(self, forKeyPath: "systemPreferredCamera")
            observingPreferred = false
        }
    }

    override func observeValue(forKeyPath keyPath: String?, of object: Any?, change: [NSKeyValueChangeKey: Any]?, context: UnsafeMutableRawPointer?) {
        guard keyPath == "systemPreferredCamera" else {
            super.observeValue(forKeyPath: keyPath, of: object, change: change, context: context)
            return
        }
        DispatchQueue.main.async { [weak self] in
            guard let self, self.wanted else { return }
            self.queue.async {
                guard self.wanted, self.requestedSize.width > 0 else { return }
                self.configure(width: self.requestedSize.width, height: self.requestedSize.height, fps: self.targetFps, forceRebind: true)
            }
        }
    }

    // MARK: Camera queue

    private func configure(width: Int, height: Int, fps: Int, forceRebind: Bool) {
        let device = AVCaptureDevice.systemPreferredCamera ?? AVCaptureDevice.default(for: .video)
        guard let device else {
            NSLog("Glide: no camera available")
            return
        }
        if !forceRebind, session.isRunning, requestedSize == (width, height), targetFps == fps, input?.device == device {
            return
        }
        targetFps = fps
        requestedSize = (width, height)

        session.beginConfiguration()
        if input?.device != device {
            if let input { session.removeInput(input) }
            input = nil
            if let i = try? AVCaptureDeviceInput(device: device), session.canAddInput(i) {
                session.addInput(i)
                input = i
            }
        }
        if !session.outputs.contains(output), session.canAddOutput(output) {
            session.addOutput(output)
        }

        // Choose a preset matching the requested aspect ratio without forcing
        // CoreVideo to stretch a 16:9 sensor into 4:3 (Windows' camera source
        // center-crops cleanly with bilinear scaling whenever aspect ratios differ).
        let fourThree = abs(Double(width) / Double(height) - 4.0 / 3.0) < 0.05
        let presets: [AVCaptureSession.Preset] = fourThree
            ? [.vga640x480, .hd1280x720, .high]
            : width > 1280 ? [.hd1920x1080, .hd1280x720, .high] : [.hd1280x720, .high]
        var chosen: AVCaptureSession.Preset = .high
        if let p = presets.first(where: { session.canSetSessionPreset($0) }) {
            session.sessionPreset = p
            chosen = p
        }

        var settings: [String: Any] = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        ]
        // Only ask CoreVideo to scale when preset & target share the same aspect
        // ratio; otherwise keep native aspect so faces are never squished.
        let presetIs43 = (chosen == .vga640x480)
        if presetIs43 == fourThree {
            settings[kCVPixelBufferWidthKey as String] = width
            settings[kCVPixelBufferHeightKey as String] = height
        }
        output.videoSettings = settings
        session.commitConfiguration()

        // Encoder is built (or rebuilt) lazily to match the exact pixel buffer
        // dimensions delivered by the camera sensor, preventing any mismatch.
        forceKey = true
        lastFrameTime = 0
        if !session.isRunning, wanted {
            session.startRunning()
        }
    }

    private func targetBitrate(width: Int, height: Int) -> Int {
        let pixels = width * height
        if directPath {
            if pixels >= 1920 * 1080 { return 5_000_000 }
            if pixels >= 1280 * 720 { return 3_000_000 }
            return 1_200_000
        } else {
            if pixels >= 1920 * 1080 { return 3_000_000 }
            if pixels >= 1280 * 720 { return 1_800_000 }
            return 900_000
        }
    }

    private func applyBitrate() {
        guard let encoder, encodedSize.width > 0 else { return }
        let bitrate = targetBitrate(width: encodedSize.width, height: encodedSize.height)
        VTSessionSetProperty(encoder, key: kVTCompressionPropertyKey_AverageBitRate, value: bitrate as CFNumber)
        let peakBytesPerSec = Double(bitrate) * 1.5 / 8.0
        let limits: [CFNumber] = [peakBytesPerSec as CFNumber, 1.0 as CFNumber]
        VTSessionSetProperty(encoder, key: kVTCompressionPropertyKey_DataRateLimits, value: limits as CFArray)
    }

    private func makeEncoder(width: Int, height: Int) {
        if let encoder {
            VTCompressionSessionInvalidate(encoder)
            self.encoder = nil
        }
        let spec: [CFString: Any] = [kVTVideoEncoderSpecification_EnableLowLatencyRateControl: true]
        var made: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: nil, width: Int32(width), height: Int32(height), codecType: kCMVideoCodecType_H264,
            encoderSpecification: spec as CFDictionary, imageBufferAttributes: nil, compressedDataAllocator: nil,
            outputCallback: nil, refcon: nil, compressionSessionOut: &made)
        guard status == noErr, let made else {
            NSLog("Glide: camera encoder failed (\(status))")
            return
        }
        // Constrained Baseline: zero B-frame reordering delay, universal decoder support.
        let bitrate = targetBitrate(width: width, height: height)
        let peakBytesPerSec = Double(bitrate) * 1.5 / 8.0
        let limits: [CFNumber] = [peakBytesPerSec as CFNumber, 1.0 as CFNumber]
        let props: [CFString: Any] = [
            kVTCompressionPropertyKey_RealTime: true,
            kVTCompressionPropertyKey_ProfileLevel: kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel,
            kVTCompressionPropertyKey_AllowFrameReordering: false,
            kVTCompressionPropertyKey_AverageBitRate: bitrate,
            kVTCompressionPropertyKey_DataRateLimits: limits,
            kVTCompressionPropertyKey_ExpectedFrameRate: targetFps,
            kVTCompressionPropertyKey_MaxKeyFrameInterval: targetFps * 2,
            kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: 2.0,
            kVTCompressionPropertyKey_ColorPrimaries: kCVImageBufferColorPrimaries_ITU_R_709_2,
            kVTCompressionPropertyKey_TransferFunction: kCVImageBufferTransferFunction_ITU_R_709_2,
            kVTCompressionPropertyKey_YCbCrMatrix: kCVImageBufferYCbCrMatrix_ITU_R_709_2,
        ]
        for (k, v) in props {
            VTSessionSetProperty(made, key: k, value: v as CFTypeRef)
        }
        VTCompressionSessionPrepareToEncodeFrames(made)
        encoder = made
        encodedSize = (width, height)
    }

    func captureOutput(_ output: AVCaptureOutput, didOutput sampleBuffer: CMSampleBuffer, from connection: AVCaptureConnection) {
        guard wanted, let pixels = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        // Respect requested fps (e.g. cap a 60 fps Continuity Camera to 30 fps).
        let now = CACurrentMediaTime()
        let minInterval = (1.0 / Double(max(10, targetFps))) - 0.002
        if lastFrameTime > 0, (now - lastFrameTime) < minInterval {
            return
        }
        lastFrameTime = now

        let w = CVPixelBufferGetWidth(pixels) & ~1
        let h = CVPixelBufferGetHeight(pixels) & ~1
        guard w >= 160, h >= 120 else { return }
        if encoder == nil || encodedSize != (w, h) {
            makeEncoder(width: w, height: h)
            forceKey = true
        }
        guard let encoder else { return }

        let options: CFDictionary? = forceKey ? [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary : nil
        forceKey = false
        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        VTCompressionSessionEncodeFrame(encoder, imageBuffer: pixels, presentationTimeStamp: pts, duration: .invalid,
                                        frameProperties: options, infoFlagsOut: nil) { [weak self] status, _, frame in
            guard let self, status == noErr, let frame, let (data, key) = Self.annexB(frame) else { return }
            self.send(data, key, w, h)
        }
    }

    /// VideoToolbox gives length-prefixed NAL units; the PC wants start codes,
    /// with the parameter sets before every keyframe. Uses single-copy direct
    /// pointer access when the block buffer is contiguous.
    static func annexB(_ frame: CMSampleBuffer) -> (Data, Bool)? {
        let attachments = CMSampleBufferGetSampleAttachmentsArray(frame, createIfNecessary: false) as? [[CFString: Any]]
        let key = !((attachments?.first?[kCMSampleAttachmentKey_NotSync] as? Bool) ?? false)
        guard let block = CMSampleBufferGetDataBuffer(frame) else { return nil }
        let length = CMBlockBufferGetDataLength(block)
        guard length > 0 else { return nil }

        let start: [UInt8] = [0, 0, 0, 1]
        var out = Data()
        out.reserveCapacity(length + (key ? 96 : 16))
        if key, let desc = CMSampleBufferGetFormatDescription(frame) {
            var count = 0
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(desc, parameterSetIndex: 0, parameterSetPointerOut: nil,
                                                               parameterSetSizeOut: nil, parameterSetCountOut: &count, nalUnitHeaderLengthOut: nil)
            for i in 0..<count {
                var ptr: UnsafePointer<UInt8>?
                var len = 0
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(desc, parameterSetIndex: i, parameterSetPointerOut: &ptr,
                                                                      parameterSetSizeOut: &len, parameterSetCountOut: nil,
                                                                      nalUnitHeaderLengthOut: nil) == noErr, let ptr {
                    out.append(contentsOf: start)
                    out.append(ptr, count: len)
                }
            }
        }

        func appendNALs(_ ptr: UnsafePointer<UInt8>, _ total: Int) {
            var i = 0
            while i + 4 <= total {
                let n = Int(ptr[i]) << 24 | Int(ptr[i + 1]) << 16 | Int(ptr[i + 2]) << 8 | Int(ptr[i + 3])
                i += 4
                guard n > 0, i + n <= total else { break }
                out.append(contentsOf: start)
                out.append(ptr.advanced(by: i), count: n)
                i += n
            }
        }

        var dataPtr: UnsafeMutablePointer<Int8>?
        var lenAtOffset = 0
        var totalLen = 0
        if CMBlockBufferGetDataPointer(block, atOffset: 0, lengthAtOffsetOut: &lenAtOffset,
                                       totalLengthOut: &totalLen, dataPointerOut: &dataPtr) == noErr,
           let dataPtr, lenAtOffset >= totalLen {
            dataPtr.withMemoryRebound(to: UInt8.self, capacity: totalLen) { u8 in
                appendNALs(u8, totalLen)
            }
        } else {
            var bytes = [UInt8](repeating: 0, count: length)
            guard CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: length, destination: &bytes) == noErr else { return nil }
            bytes.withUnsafeBufferPointer { buf in
                if let base = buf.baseAddress { appendNALs(base, length) }
            }
        }
        return out.isEmpty ? nil : (out, key)
    }
}
