import AVFoundation
import GlideCore

/// Plays the PC's sound. The render callback pulls decoded 48 kHz audio
/// straight from the core's jitter buffer, which never blocks.
///
/// Starts again on its own after a call or Siri interrupts it, when the
/// output changes (AirPods connecting) and when media services restart.
final class AudioPlayer {
    /// Silences output (test runs).
    static var muted = false

    private let engine = AVAudioEngine()
    private let handle: OpaquePointer
    private let format = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2)!
    private var node: AVAudioSourceNode?
    private var observers: [NSObjectProtocol] = []
    private var restartWork: DispatchWorkItem?
    private var wanted = false

    init(handle: OpaquePointer) {
        self.handle = handle
    }

    deinit {
        stop()
    }

    /// Main thread.
    func start() {
        guard !wanted else { return }
        wanted = true
        let session = AVAudioSession.sharedInstance()
        do {
            // Sound from the PC plays like a video's, alongside the phone's own music.
            try session.setCategory(.playback, mode: .default, options: [.mixWithOthers])
            try session.setPreferredSampleRate(48_000)
            // A short buffer keeps the sound in step with the picture.
            try session.setPreferredIOBufferDuration(0.005)
            try session.setActive(true)
        } catch {
            NSLog("Glide: audio session: \(error.localizedDescription)")
        }
        let center = NotificationCenter.default
        observers = [
            center.addObserver(forName: .AVAudioEngineConfigurationChange, object: engine, queue: .main) { [weak self] _ in
                self?.scheduleRestart(after: 0.1)
            },
            center.addObserver(forName: AVAudioSession.interruptionNotification, object: nil, queue: .main) { [weak self] n in
                let type = (n.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt).flatMap(AVAudioSession.InterruptionType.init)
                if type == .ended { self?.scheduleRestart(after: 0.1) }
            },
            center.addObserver(forName: AVAudioSession.mediaServicesWereResetNotification, object: nil, queue: .main) { [weak self] _ in
                self?.scheduleRestart(after: 0.3)
            },
        ]
        rebuildAndStart()
    }

    private func scheduleRestart(after delay: TimeInterval) {
        guard wanted else { return }
        restartWork?.cancel()
        let work = DispatchWorkItem { [weak self] in
            guard let self, self.wanted else { return }
            self.restartWork = nil
            try? AVAudioSession.sharedInstance().setActive(true)
            self.rebuildAndStart()
        }
        restartWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: work)
    }

    private func rebuildAndStart() {
        guard wanted else { return }
        engine.stop()
        if let existing = node {
            engine.detach(existing)
            node = nil
        }
        engine.reset()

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
        // The mixer converts 48 kHz to whatever the output runs at.
        engine.connect(source, to: engine.mainMixerNode, format: format)
        engine.mainMixerNode.outputVolume = Self.muted ? 0 : 1
        node = source

        engine.prepare()
        do {
            try engine.start()
        } catch {
            NSLog("Glide: audio output failed (retrying): \(error.localizedDescription)")
            scheduleRestart(after: 1)
        }
    }

    /// Stops output; no render callback runs after this returns. Main thread.
    func stop() {
        guard wanted else { return }
        wanted = false
        restartWork?.cancel()
        restartWork = nil
        observers.forEach(NotificationCenter.default.removeObserver)
        observers = []
        engine.stop()
        if let node { engine.detach(node) }
        node = nil
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }
}
