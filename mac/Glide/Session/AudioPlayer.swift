import AVFoundation
import GlideCore

/// Plays the PC's sound. The render callback pulls decoded 48 kHz audio
/// straight from the core's jitter buffer, which never blocks.
final class AudioPlayer {
    /// Silences output (UI tests).
    static var muted = false

    private let engine = AVAudioEngine()
    private let handle: OpaquePointer
    private var node: AVAudioSourceNode?
    private var observer: NSObjectProtocol?

    init(handle: OpaquePointer) {
        self.handle = handle
    }

    func start() {
        guard node == nil, let format = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2) else { return }
        let h = handle
        let source = AVAudioSourceNode(format: format) { silence, _, frames, list in
            let buffers = UnsafeMutableAudioBufferListPointer(list)
            guard buffers.count >= 2,
                  let left = buffers[0].mData?.assumingMemoryBound(to: Float.self),
                  let right = buffers[1].mData?.assumingMemoryBound(to: Float.self)
            else { return noErr }
            if glide_audio_pull(h, left, right, frames) == 0 { silence.pointee = true }
            return noErr
        }
        engine.attach(source)
        engine.connect(source, to: engine.mainMixerNode, format: format)
        engine.mainMixerNode.outputVolume = Self.muted ? 0 : 1
        node = source
        // Output device switched (headphones, AirPlay): the engine stops itself.
        observer = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange, object: engine, queue: .main
        ) { [weak self] _ in
            self?.run()
        }
        run()
    }

    private func run() {
        guard node != nil, !engine.isRunning else { return }
        engine.prepare()
        do {
            try engine.start()
        } catch {
            NSLog("Glide: audio output failed: \(error.localizedDescription)")
        }
    }

    /// Stops output; no render callback runs after this returns.
    func stop() {
        if let observer { NotificationCenter.default.removeObserver(observer) }
        observer = nil
        engine.stop()
        if let node { engine.detach(node) }
        node = nil
    }
}
