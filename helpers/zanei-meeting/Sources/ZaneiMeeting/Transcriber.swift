// SpeechTranscriber on device: the locale, its model, and one analyzer per side fed from
// memory, as finnvoor/yap runs two at once
// (https://github.com/finnvoor/yap/blob/1c33b04159e74d037e8349886ceaaff32e87b4c3/Sources/yap/ListenAndDictate.swift#L67-L172).
// Locale reservation follows fastrepl/anarlog
// (https://github.com/fastrepl/anarlog/blob/3594c02666ddbcc130ae5d993b65687cfb928a78/crates/transcribe-speechanalyzer/swift-lib/src/lib.swift#L175-L190).
@preconcurrency import AVFoundation
import CoreMedia
import MeetingCore
import Speech

/// `requested` when given, else the first preferred language the transcriber supports. The
/// identifier is what `status` reports; the locale is nil when the transcriber does not support it.
@available(macOS 26.0, *)
func resolveLocale(_ requested: String?) async -> (identifier: String, locale: Locale?) {
    let candidates = requested.map { [$0] } ?? Locale.preferredLanguages
    for candidate in candidates {
        if let locale = await SpeechTranscriber.supportedLocale(equivalentTo: Locale(identifier: candidate)) {
            return (locale.identifier(.bcp47), locale)
        }
    }
    return (requested ?? Locale.preferredLanguages.first ?? Locale.current.identifier(.bcp47), nil)
}

@available(macOS 26.0, *)
func makeTranscriber(_ locale: Locale) -> SpeechTranscriber {
    // Finalized results only: each is one utterance with its audio range.
    SpeechTranscriber(locale: locale, transcriptionOptions: [], reportingOptions: [], attributeOptions: [])
}

@available(macOS 26.0, *)
func localeStatus(_ locale: Locale) async -> LocaleStatus {
    switch await AssetInventory.status(forModules: [makeTranscriber(locale)]) {
    case .unsupported: .unsupported
    case .supported: .supported
    case .downloading: .downloading
    case .installed: .installed
    @unknown default: .unsupported
    }
}

/// Reserves `locale` for this app, releasing another when the OS limit is reached, and installs
/// its model; the OS downloads it from Apple the first time.
@available(macOS 26.0, *)
func installModel(_ locale: Locale) async throws {
    let reserved = await AssetInventory.reservedLocales
    if !reserved.contains(where: { $0.identifier(.bcp47) == locale.identifier(.bcp47) }) {
        if reserved.count >= AssetInventory.maximumReservedLocales, let evicted = reserved.first {
            _ = await AssetInventory.release(reservedLocale: evicted)
        }
        _ = try await AssetInventory.reserve(locale: locale)
    }
    if let request = try await AssetInventory.assetInstallationRequest(supporting: [makeTranscriber(locale)]) {
        try await request.downloadAndInstall()
    }
}

@available(macOS 26.0, *)
final class SideTranscriber: @unchecked Sendable {
    let side: Side
    private let transcriber: SpeechTranscriber
    private let analyzer: SpeechAnalyzer
    private let format: AVAudioFormat
    private let input: AsyncStream<AnalyzerInput>
    private let continuation: AsyncStream<AnalyzerInput>.Continuation
    private let anchorSeconds: Double
    private let overflowed: @Sendable () -> Void
    private var results: Task<Void, Never>?

    // Guarded by `lock`: `feed` runs on the capture queue.
    private let lock = NSLock()
    private var converter: AVAudioConverter?
    private var timeline = Timeline()
    private var loudness = LoudnessLog()

    // Design limit: at most 6,000 buffers (about 60 s of tap audio at 10 ms buffers, ~2 MB) wait
    // for the analyzer, which runs far faster than real time. A full queue means it stalled:
    // `overflowed` runs and the helper stops with transcriber_failed.
    private static let pendingBufferLimit = 6_000

    /// `anchorHostTime` is time zero of the analyzer's timeline.
    init(side: Side, locale: Locale, anchorHostTime: UInt64, overflowed: @escaping @Sendable () -> Void) async throws {
        self.side = side
        self.overflowed = overflowed
        transcriber = makeTranscriber(locale)
        guard let format = await SpeechAnalyzer.bestAvailableAudioFormat(compatibleWith: [transcriber]) else {
            throw HelperFailure.transcriberFailed
        }
        self.format = format
        analyzer = SpeechAnalyzer(modules: [transcriber])
        (input, continuation) = AsyncStream.makeStream(
            of: AnalyzerInput.self, bufferingPolicy: .bufferingOldest(Self.pendingBufferLimit))
        anchorSeconds = AVAudioTime.seconds(forHostTime: anchorHostTime)
    }

    /// Starts the analyzer. `segment` gets each finalized utterance; `failed` the error that ends
    /// the results.
    func start(segment: @escaping @Sendable (HelperMessage) -> Void, failed: @escaping @Sendable () -> Void) async throws {
        let (transcriber, side, anchor) = (transcriber, side, anchorSeconds)
        results = Task.detached(priority: .userInitiated) { [self] in
            do {
                for try await result in transcriber.results where result.isFinal {
                    let text = String(result.text.characters).trimmingCharacters(in: .whitespacesAndNewlines)
                    guard !text.isEmpty else { continue }
                    let silent = lock.withLock { loudness.isSilent(from: result.range.start.seconds, to: result.range.end.seconds) }
                    if silent {
                        note("dropped a \(side.rawValue) segment transcribed from silence")
                        continue
                    }
                    segment(.segment(
                        side: side,
                        startHostTime: AVAudioTime.hostTime(forSeconds: anchor + result.range.start.seconds),
                        endHostTime: AVAudioTime.hostTime(forSeconds: anchor + result.range.end.seconds),
                        text: text))
                }
            } catch {
                failed()
            }
        }
        try await analyzer.prepareToAnalyze(in: format)
        try await analyzer.start(inputSequence: input)
    }

    func feed(_ buffer: AVAudioPCMBuffer, hostTime: UInt64) {
        lock.lock()
        defer { lock.unlock() }
        guard let converted = convert(buffer), converted.frameLength > 0 else { return }
        let duration = Double(converted.frameLength) / format.sampleRate
        let placed = timeline.place(at: AVAudioTime.seconds(forHostTime: hostTime) - anchorSeconds, duration: duration)
        loudness.record(start: placed.start, duration: duration, peak: buffer.peak)
        let start = placed.explicit ? CMTime(seconds: placed.start, preferredTimescale: CMTimeScale(format.sampleRate)) : nil
        let input = AnalyzerInput(buffer: converted, bufferStartTime: start)
        if case .dropped = continuation.yield(input) { overflowed() }
    }

    private func convert(_ buffer: AVAudioPCMBuffer) -> AVAudioPCMBuffer? {
        if buffer.format == format { return buffer }
        if converter?.inputFormat != buffer.format {
            converter = AVAudioConverter(from: buffer.format, to: format)
            converter?.downmix = true
        }
        let frames = (Double(buffer.frameLength) * format.sampleRate / buffer.format.sampleRate).rounded(.up)
        guard let converter, let output = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(frames) + 64) else {
            return nil
        }
        nonisolated(unsafe) var consumed = false
        let status = converter.convert(to: output, error: nil) { _, inputStatus in
            inputStatus.pointee = consumed ? .noDataNow : .haveData
            defer { consumed = true }
            return consumed ? nil : buffer
        }
        return status == .error ? nil : output
    }

    /// Finalizes the pending speech and waits until its last segments are sent.
    func finish() async {
        continuation.finish()
        do { try await analyzer.finalizeAndFinishThroughEndOfInput() } catch {
            note("finalizing the \(side.rawValue) transcript failed: \(error)")
        }
        await results?.value
    }

    /// Ends the analyzer without the pending speech.
    func cancel() async {
        continuation.finish()
        results?.cancel()
        await analyzer.cancelAndFinishNow()
    }
}

private extension AVAudioPCMBuffer {
    /// The largest absolute sample of the first channel of a Float32 buffer (the tap and the
    /// microphone deliver Float32).
    var peak: Float {
        guard let samples = floatChannelData?[0] else { return 1 }
        var peak: Float = 0
        for index in 0..<Int(frameLength) { peak = max(peak, abs(samples[index])) }
        return peak
    }
}
