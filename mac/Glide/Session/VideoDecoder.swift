import CoreMedia
import QuartzCore
import Foundation
import GlideCore
import VideoToolbox

/// A decoded frame handed to the renderer.
struct DecodedFrame {
    let pixelBuffer: CVPixelBuffer
    let frameID: UInt32
    /// Host capture → arrival on this Mac, in ms (nil while unknown).
    let networkLatencyMs: Double?
    /// Arrival time (CACurrentMediaTime).
    let arrival: CFTimeInterval
    /// When the decoder produced it (CACurrentMediaTime).
    var decoded: CFTimeInterval = 0
}

/// Annex-B H.264 / HEVC access units → hardware-decoded NV12 pixel buffers.
final class VideoDecoder {
    var onFrame: ((DecodedFrame) -> Void)?
    /// Called when the decoder needs a keyframe to continue.
    var onNeedKeyframe: (() -> Void)?

    private let queue = DispatchQueue(label: "glide.decode", qos: .userInteractive)
    private var session: VTDecompressionSession?
    private var format: CMVideoFormatDescription?
    private var paramSets: [Data] = []
    private var codec: UInt32 = UInt32(GLIDE_CODEC_H264)
    private var waitingForKeyframe = true
    private var lastKeyframeRequest: CFTimeInterval = 0

    static var hevcSupported: Bool { VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) }

    /// Called on a network thread; copies what it needs and decodes on the decode queue.
    func submit(_ info: GlideVideoInfo, _ data: UnsafeBufferPointer<UInt8>) {
        let arrival = CACurrentMediaTime()
        let isH264 = info.codec == UInt32(GLIDE_CODEC_H264)
        var params: [Data] = []
        var avcc = Data(capacity: data.count + 16)
        var isKey = info.flags & UInt32(GLIDE_FRAME_KEYFRAME) != 0
        for nal in VideoDecoder.nalUnits(data) {
            guard let first = nal.first else { continue }
            if isH264 {
                let t = first & 0x1F
                switch t {
                case 7, 8: params.append(Data(nal))
                case 9, 6, 12: continue // AUD, SEI, filler
                default:
                    if t == 5 { isKey = true }
                    VideoDecoder.appendLengthPrefixed(&avcc, nal)
                }
            } else {
                let t = (first >> 1) & 0x3F
                switch t {
                case 32, 33, 34: params.append(Data(nal))
                case 35, 39, 40, 38: continue // AUD, SEI, filler
                default:
                    if (16...21).contains(t) { isKey = true }
                    VideoDecoder.appendLengthPrefixed(&avcc, nal)
                }
            }
        }
        let latency: Double? = info.latency_us >= 0 ? Double(info.latency_us) / 1000 : nil
        let frameID = info.frame_id
        let codec = info.codec
        queue.async { [weak self] in
            self?.decode(avcc: avcc, params: params, isKey: isKey, codec: codec, frameID: frameID, latency: latency, arrival: arrival)
        }
    }

    /// Drop decoder state (e.g. after wake from sleep); the next keyframe rebuilds it.
    func reset() {
        queue.async { [weak self] in
            self?.invalidate()
            self?.waitingForKeyframe = true
        }
    }

    func shutdown() {
        queue.sync { invalidate() }
        onFrame = nil
        onNeedKeyframe = nil
    }

    private func invalidate() {
        if let s = session {
            VTDecompressionSessionInvalidate(s)
        }
        session = nil
        format = nil
        paramSets = []
    }

    private func requestKeyframe() {
        let now = CACurrentMediaTime()
        guard now - lastKeyframeRequest > 0.25 else { return }
        lastKeyframeRequest = now
        onNeedKeyframe?()
    }

    private func decode(avcc: Data, params: [Data], isKey: Bool, codec: UInt32, frameID: UInt32, latency: Double?, arrival: CFTimeInterval) {
        if codec != self.codec {
            invalidate()
            self.codec = codec
        }
        if !params.isEmpty && params != paramSets {
            guard let fmt = makeFormat(params, codec: codec) else {
                requestKeyframe()
                return
            }
            paramSets = params
            if let s = session, VTDecompressionSessionCanAcceptFormatDescription(s, formatDescription: fmt) {
                format = fmt
            } else {
                invalidate()
                paramSets = params
                format = fmt
            }
        }
        if waitingForKeyframe && !isKey {
            requestKeyframe()
            return
        }
        guard let format, !avcc.isEmpty else {
            requestKeyframe()
            return
        }
        if session == nil && !createSession(format) {
            requestKeyframe()
            return
        }
        guard let sample = makeSample(avcc, format: format) else { return }
        waitingForKeyframe = false
        let status = VTDecompressionSessionDecodeFrame(session!, sampleBuffer: sample, flags: [], infoFlagsOut: nil) { [weak self] status, _, image, _, _ in
            guard let self else { return }
            if status == noErr, let image {
                self.onFrame?(DecodedFrame(pixelBuffer: image, frameID: frameID, networkLatencyMs: latency, arrival: arrival, decoded: CACurrentMediaTime()))
            } else if status != noErr {
                self.waitingForKeyframe = true
                self.requestKeyframe()
            }
        }
        if status != noErr {
            // Invalid session after sleep or a GPU change: rebuild on the next keyframe.
            invalidate()
            paramSets = []
            waitingForKeyframe = true
            requestKeyframe()
        }
    }

    private func createSession(_ format: CMVideoFormatDescription) -> Bool {
        let spec: [CFString: Any] = [kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: true]
        let attrs: [CFString: Any] = [
            kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            kCVPixelBufferMetalCompatibilityKey: true,
            kCVPixelBufferIOSurfacePropertiesKey: [CFString: Any](),
        ]
        var s: VTDecompressionSession?
        let st = VTDecompressionSessionCreate(
            allocator: nil, formatDescription: format, decoderSpecification: spec as CFDictionary,
            imageBufferAttributes: attrs as CFDictionary, outputCallback: nil, decompressionSessionOut: &s)
        guard st == noErr, let s else { return false }
        VTSessionSetProperty(s, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        session = s
        return true
    }

    private func makeFormat(_ params: [Data], codec: UInt32) -> CMVideoFormatDescription? {
        var fmt: CMVideoFormatDescription?
        let ptrs = params.map { d -> UnsafeMutablePointer<UInt8> in
            let p = UnsafeMutablePointer<UInt8>.allocate(capacity: d.count)
            d.copyBytes(to: p, count: d.count)
            return p
        }
        defer { ptrs.forEach { $0.deallocate() } }
        let sizes = params.map(\.count)
        let constPtrs = ptrs.map { UnsafePointer($0) }
        let status: OSStatus
        if codec == UInt32(GLIDE_CODEC_H264) {
            // SPS first, then PPS.
            let order = params.indices.sorted { (params[$0].first! & 0x1F) < (params[$1].first! & 0x1F) }
            status = CMVideoFormatDescriptionCreateFromH264ParameterSets(
                allocator: nil, parameterSetCount: params.count, parameterSetPointers: order.map { constPtrs[$0] },
                parameterSetSizes: order.map { sizes[$0] }, nalUnitHeaderLength: 4, formatDescriptionOut: &fmt)
        } else {
            let order = params.indices.sorted { ((params[$0].first! >> 1) & 0x3F) < ((params[$1].first! >> 1) & 0x3F) }
            status = CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                allocator: nil, parameterSetCount: params.count, parameterSetPointers: order.map { constPtrs[$0] },
                parameterSetSizes: order.map { sizes[$0] }, nalUnitHeaderLength: 4, extensions: nil, formatDescriptionOut: &fmt)
        }
        return status == noErr ? fmt : nil
    }

    private func makeSample(_ data: Data, format: CMVideoFormatDescription) -> CMSampleBuffer? {
        var block: CMBlockBuffer?
        let len = data.count
        guard CMBlockBufferCreateWithMemoryBlock(
            allocator: nil, memoryBlock: nil, blockLength: len, blockAllocator: nil, customBlockSource: nil,
            offsetToData: 0, dataLength: len, flags: kCMBlockBufferAssureMemoryNowFlag, blockBufferOut: &block) == noErr,
            let block else { return nil }
        let ok = data.withUnsafeBytes { raw in
            CMBlockBufferReplaceDataBytes(with: raw.baseAddress!, blockBuffer: block, offsetIntoDestination: 0, dataLength: len) == noErr
        }
        guard ok else { return nil }
        var sample: CMSampleBuffer?
        var size = len
        guard CMSampleBufferCreateReady(
            allocator: nil, dataBuffer: block, formatDescription: format, sampleCount: 1, sampleTimingEntryCount: 0,
            sampleTimingArray: nil, sampleSizeEntryCount: 1, sampleSizeArray: &size, sampleBufferOut: &sample) == noErr
        else { return nil }
        return sample
    }

    // MARK: Annex-B parsing

    static func nalUnits(_ buf: UnsafeBufferPointer<UInt8>) -> [UnsafeBufferPointer<UInt8>] {
        var out: [UnsafeBufferPointer<UInt8>] = []
        let n = buf.count
        guard n > 3, let base = buf.baseAddress else { return out }
        var i = 0
        var start = -1
        while i + 2 < n {
            if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
                if start >= 0 {
                    var end = i
                    if end > start && buf[end - 1] == 0 { end -= 1 }
                    if end > start { out.append(UnsafeBufferPointer(start: base + start, count: end - start)) }
                }
                i += 3
                start = i
            } else {
                i += 1
            }
        }
        if start >= 0 && start < n {
            out.append(UnsafeBufferPointer(start: base + start, count: n - start))
        }
        return out
    }

    static func appendLengthPrefixed(_ out: inout Data, _ nal: UnsafeBufferPointer<UInt8>) {
        var len = UInt32(nal.count).bigEndian
        withUnsafeBytes(of: &len) { out.append(contentsOf: $0) }
        out.append(nal)
    }
}
