import AVFoundation

/// Sends this Mac's microphone (or AirPods', whichever is the input in
/// Sound settings) to the PC while an app there records from it. Runs its
/// own engine, so the PC's sound keeps playing undisturbed.
final class MicCapture {
    /// Called with 48 kHz mono samples, on an audio thread.
    private let push: (UnsafePointer<Float>, Int) -> Void
    /// Called on the main thread when macOS refuses the microphone.
    var onDenied: (() -> Void)?

    private let engine = AVAudioEngine()
    private let format = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 48_000, channels: 1, interleaved: true)!
    private var converter: AVAudioConverter?
    private var observer: NSObjectProtocol?
    private var wanted = false
    private var tapped = false

    init(push: @escaping (UnsafePointer<Float>, Int) -> Void) {
        self.push = push
    }

    deinit {
        stop()
    }

    /// Main thread.
    func start() {
        guard !wanted else { return }
        wanted = true
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .authorized:
            run()
        case .notDetermined:
            AVCaptureDevice.requestAccess(for: .audio) { [weak self] granted in
                DispatchQueue.main.async {
                    guard let self, self.wanted else { return }
                    if granted { self.run() } else { self.onDenied?() }
                }
            }
        default:
            onDenied?()
        }
    }

    /// Main thread. The microphone is off (and its privacy light) once this returns.
    func stop() {
        wanted = false
        if let observer { NotificationCenter.default.removeObserver(observer) }
        observer = nil
        removeTap()
        engine.stop()
    }

    private func run() {
        guard wanted else { return }
        if observer == nil {
            // Input device switched (AirPods connected): the engine stops itself.
            observer = NotificationCenter.default.addObserver(
                forName: .AVAudioEngineConfigurationChange, object: engine, queue: .main
            ) { [weak self] _ in
                guard let self, self.wanted else { return }
                self.removeTap()
                self.run()
            }
        }
        let input = engine.inputNode
        let inFormat = input.outputFormat(forBus: 0)
        guard inFormat.sampleRate > 0, inFormat.channelCount > 0 else {
            NSLog("Glide: no microphone input")
            return
        }
        converter = AVAudioConverter(from: inFormat, to: format)
        removeTap()
        input.installTap(onBus: 0, bufferSize: 1024, format: inFormat) { [weak self] buffer, _ in
            self?.convert(buffer)
        }
        tapped = true
        engine.prepare()
        do {
            try engine.start()
        } catch {
            NSLog("Glide: microphone failed: \(error.localizedDescription)")
        }
    }

    private func removeTap() {
        if tapped {
            engine.inputNode.removeTap(onBus: 0)
            tapped = false
        }
    }

    private func convert(_ buffer: AVAudioPCMBuffer) {
        guard let converter, buffer.frameLength > 0 else { return }
        let ratio = format.sampleRate / buffer.format.sampleRate
        let capacity = AVAudioFrameCount(Double(buffer.frameLength) * ratio + 64)
        guard let out = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: capacity) else { return }
        var fed = false
        var error: NSError?
        converter.convert(to: out, error: &error) { _, status in
            if fed {
                status.pointee = .noDataNow
                return nil
            }
            fed = true
            status.pointee = .haveData
            return buffer
        }
        guard error == nil, out.frameLength > 0, let samples = out.floatChannelData?[0] else { return }
        push(samples, Int(out.frameLength))
    }
}
