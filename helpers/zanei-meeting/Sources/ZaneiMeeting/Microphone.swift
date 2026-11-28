// The user's microphone through AVAudioEngine, without voice processing: Apple's echo
// cancellation ducks the call audio by about 8 dB (fastrepl/anarlog README L41-50,
// https://github.com/fastrepl/anarlog/blob/3594c02666ddbcc130ae5d993b65687cfb928a78/tools/meeting-capture/README.md).
// Buffers stay in memory.
import AVFoundation

@MainActor
final class Microphone {
    private let engine = AVAudioEngine()
    private var observer: (any NSObjectProtocol)?

    /// `failed` runs when the engine cannot follow a new default input.
    func start(deliver: @escaping Deliver, failed: @escaping @MainActor () -> Void) throws {
        try open(deliver)
        // A new default input or format stops the engine; it is reopened on the new input.
        observer = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange, object: engine, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                do { try self.open(deliver) } catch { failed() }
            }
        }
    }

    private func open(_ deliver: @escaping Deliver) throws {
        let input = engine.inputNode
        input.removeTap(onBus: 0)
        let format = input.outputFormat(forBus: 0)
        guard format.sampleRate > 0, format.channelCount > 0 else {
            throw CoreAudioError(call: "opening the microphone", status: kAudioHardwareBadDeviceError)
        }
        input.installTap(onBus: 0, bufferSize: 4096, format: format, block: Self.tap(deliver))
        engine.prepare()
        try engine.start()
    }

    /// AVAudioEngine calls the tap on its realtime thread. A closure written inside this
    /// main-actor class would be main-actor isolated, and Swift traps when it runs off the main
    /// thread, so the block is built outside the actor.
    private nonisolated static func tap(_ deliver: @escaping Deliver) -> AVAudioNodeTapBlock {
        { buffer, when in deliver(buffer, when.isHostTimeValid ? when.hostTime : mach_absolute_time()) }
    }

    func stop() {
        if let observer { NotificationCenter.default.removeObserver(observer) }
        observer = nil
        engine.inputNode.removeTap(onBus: 0)
        engine.stop()
    }
}
