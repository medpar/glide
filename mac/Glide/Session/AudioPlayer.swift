import AppKit
import AVFoundation
import CoreAudio
import GlideCore

/// Plays the PC's sound. The render callback pulls decoded 48 kHz audio
/// straight from the core's jitter buffer, which never blocks.
///
/// Recovers automatically across AirPods Pro A2DP ↔ HFP profile switches
/// (when joining or leaving a Teams call), output device switches and sleep.
final class AudioPlayer {
    /// Silences output (UI tests).
    static var muted = false

    private let engine = AVAudioEngine()
    private let handle: OpaquePointer
    private let format = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2)!
    private var node: AVAudioSourceNode?
    private var configObserver: NSObjectProtocol?
    private var wakeObserver: NSObjectProtocol?
    private var defaultDeviceBlock: AudioObjectPropertyListenerBlock?
    private var restartWork: DispatchWorkItem?
    private var retryDelay: TimeInterval = 0.15
    private var wanted = false

    init(handle: OpaquePointer) {
        self.handle = handle
    }

    deinit {
        stop()
    }

    func start() {
        guard !wanted else { return }
        wanted = true
        retryDelay = 0.15
        installObservers()
        rebuildAndStart()
    }

    private func installObservers() {
        if configObserver == nil {
            // Output device switched or AirPods moved A2DP ↔ HFP: engine stops itself.
            // Dispatch asynchronously so we never touch the engine inside its own callback.
            configObserver = NotificationCenter.default.addObserver(
                forName: .AVAudioEngineConfigurationChange, object: engine, queue: nil
            ) { [weak self] _ in
                DispatchQueue.main.async { self?.scheduleRestart(after: 0.12) }
            }
        }
        if wakeObserver == nil {
            wakeObserver = NSWorkspace.shared.notificationCenter.addObserver(
                forName: NSWorkspace.didWakeNotification, object: nil, queue: .main
            ) { [weak self] _ in
                self?.scheduleRestart(after: 0.30)
            }
        }
        if defaultDeviceBlock == nil {
            var addr = AudioObjectPropertyAddress(
                mSelector: kAudioHardwarePropertyDefaultOutputDevice,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain
            )
            let block: AudioObjectPropertyListenerBlock = { [weak self] _, _ in
                DispatchQueue.main.async { self?.scheduleRestart(after: 0.15) }
            }
            if AudioObjectAddPropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &addr, DispatchQueue.main, block) == noErr {
                defaultDeviceBlock = block
            }
        }
    }

    private func removeObservers() {
        if let configObserver { NotificationCenter.default.removeObserver(configObserver) }
        configObserver = nil
        if let wakeObserver { NSWorkspace.shared.notificationCenter.removeObserver(wakeObserver) }
        wakeObserver = nil
        if let block = defaultDeviceBlock {
            var addr = AudioObjectPropertyAddress(
                mSelector: kAudioHardwarePropertyDefaultOutputDevice,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain
            )
            AudioObjectRemovePropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &addr, DispatchQueue.main, block)
            defaultDeviceBlock = nil
        }
    }

    private func scheduleRestart(after delay: TimeInterval) {
        guard wanted else { return }
        restartWork?.cancel()
        let work = DispatchWorkItem { [weak self] in
            guard let self, self.wanted else { return }
            self.restartWork = nil
            self.rebuildAndStart()
        }
        restartWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: work)
    }

    private func scheduleRetry() {
        guard wanted else { return }
        let d = retryDelay
        retryDelay = min(retryDelay * 2, 2.0)
        scheduleRestart(after: d)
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
        // Connecting source → mainMixerNode lets CoreAudio cleanly resample 48 kHz
        // stereo to whatever the current output device runs (including 16/24 kHz AirPods HFP).
        engine.connect(source, to: engine.mainMixerNode, format: format)
        engine.mainMixerNode.outputVolume = Self.muted ? 0 : 1
        node = source

        engine.prepare()
        do {
            try engine.start()
            retryDelay = 0.15
        } catch {
            NSLog("Glide: audio output failed (retrying): \(error.localizedDescription)")
            scheduleRetry()
        }
    }

    /// Stops output; no render callback runs after this returns.
    func stop() {
        wanted = false
        restartWork?.cancel()
        restartWork = nil
        removeObservers()
        engine.stop()
        if let node { engine.detach(node) }
        node = nil
    }
}
