import AVFoundation
import VideoToolbox

/// Sends this Mac's camera to the PC as H.264 while an app there uses
/// Glide Camera, at the size the app asked for. Uses the camera chosen in
/// macOS (Continuity Camera included).
final class CameraCapture: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate {
    /// Called with one Annex B frame, whether it is a keyframe, and its size; on the camera queue.
    private let send: (Data, Bool, Int, Int) -> Void
    /// Called on the main thread when macOS refuses the camera.
    var onDenied: (() -> Void)?

    private let queue = DispatchQueue(label: "glide.camera")
    private let session = AVCaptureSession()
    private let output = AVCaptureVideoDataOutput()
    private var input: AVCaptureDeviceInput?
    private var encoder: VTCompressionSession?
    private var size = (width: 0, height: 0)
    private var forceKey = true
    private var wanted = false

    init(send: @escaping (Data, Bool, Int, Int) -> Void) {
        self.send = send
        super.init()
        output.alwaysDiscardsLateVideoFrames = true
        output.setSampleBufferDelegate(self, queue: queue)
    }

    deinit {
        if let encoder { VTCompressionSessionInvalidate(encoder) }
    }

    /// Main thread. Starts the camera, or changes the size it is sent at.
    func start(width: Int, height: Int) {
        let w = max(160, min(1920, width)) & ~1
        let h = max(120, min(1080, height)) & ~1
        wanted = true
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .authorized:
            queue.async { self.configure(width: w, height: h) }
        case .notDetermined:
            AVCaptureDevice.requestAccess(for: .video) { [weak self] granted in
                DispatchQueue.main.async {
                    guard let self, self.wanted else { return }
                    if granted { self.queue.async { self.configure(width: w, height: h) } } else { self.onDenied?() }
                }
            }
        default:
            onDenied?()
        }
    }

    /// Main thread. The camera (and its light) is off once this returns.
    func stop() {
        wanted = false
        queue.sync {
            if session.isRunning { session.stopRunning() }
            if let encoder {
                VTCompressionSessionCompleteFrames(encoder, untilPresentationTimeStamp: .invalid)
                VTCompressionSessionInvalidate(encoder)
            }
            encoder = nil
            size = (0, 0)
        }
    }

    func requestKeyframe() {
        queue.async { self.forceKey = true }
    }

    // MARK: Camera queue

    private func configure(width: Int, height: Int) {
        if session.isRunning, size == (width, height) { return }
        guard let device = AVCaptureDevice.systemPreferredCamera ?? AVCaptureDevice.default(for: .video) else {
            NSLog("Glide: no camera")
            return
        }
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
        // 4:3 straight from the sensor; 16:9 from the HD presets.
        let fourThree = abs(Double(width) / Double(height) - 4.0 / 3.0) < 0.05
        let presets: [AVCaptureSession.Preset] = fourThree ? [.vga640x480, .high]
            : width > 1280 ? [.hd1920x1080, .hd1280x720, .high] : [.hd1280x720, .high]
        if let p = presets.first(where: { session.canSetSessionPreset($0) }) {
            session.sessionPreset = p
        }
        output.videoSettings = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            kCVPixelBufferWidthKey as String: width,
            kCVPixelBufferHeightKey as String: height,
        ]
        session.commitConfiguration()
        makeEncoder(width: width, height: height)
        size = (width, height)
        forceKey = true
        if !session.isRunning, wanted { session.startRunning() }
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
        // Constrained Baseline: what the PC's decoder takes, with no reordering delay.
        let pixels = width * height
        let bitrate = pixels >= 1920 * 1080 ? 4_000_000 : pixels >= 1280 * 720 ? 2_500_000 : 1_000_000
        let props: [CFString: Any] = [
            kVTCompressionPropertyKey_RealTime: true,
            kVTCompressionPropertyKey_ProfileLevel: kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel,
            kVTCompressionPropertyKey_AllowFrameReordering: false,
            kVTCompressionPropertyKey_AverageBitRate: bitrate,
            kVTCompressionPropertyKey_ExpectedFrameRate: 30,
            kVTCompressionPropertyKey_MaxKeyFrameInterval: 60,
            kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: 2,
        ]
        for (k, v) in props {
            VTSessionSetProperty(made, key: k, value: v as CFTypeRef)
        }
        VTCompressionSessionPrepareToEncodeFrames(made)
        encoder = made
    }

    func captureOutput(_ output: AVCaptureOutput, didOutput sampleBuffer: CMSampleBuffer, from connection: AVCaptureConnection) {
        guard let encoder, let pixels = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        let (w, h) = (CVPixelBufferGetWidth(pixels), CVPixelBufferGetHeight(pixels))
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
    /// with the parameter sets before every keyframe.
    static func annexB(_ frame: CMSampleBuffer) -> (Data, Bool)? {
        let attachments = CMSampleBufferGetSampleAttachmentsArray(frame, createIfNecessary: false) as? [[CFString: Any]]
        let key = !((attachments?.first?[kCMSampleAttachmentKey_NotSync] as? Bool) ?? false)
        let start: [UInt8] = [0, 0, 0, 1]
        var out = Data()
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
        guard let block = CMSampleBufferGetDataBuffer(frame) else { return nil }
        let length = CMBlockBufferGetDataLength(block)
        var bytes = [UInt8](repeating: 0, count: length)
        guard CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: length, destination: &bytes) == noErr else { return nil }
        var i = 0
        while i + 4 <= length {
            let n = Int(bytes[i]) << 24 | Int(bytes[i + 1]) << 16 | Int(bytes[i + 2]) << 8 | Int(bytes[i + 3])
            i += 4
            guard n > 0, i + n <= length else { break }
            out.append(contentsOf: start)
            out.append(contentsOf: bytes[i..<i + n])
            i += n
        }
        return out.isEmpty ? nil : (out, key)
    }
}
