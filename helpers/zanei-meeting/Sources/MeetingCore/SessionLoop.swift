// One session's decisions: the recorder's lines, the user's consent answer, and the user's own
// stop arrive as events in one queue, so no wait (an unanswered question, say) keeps the
// session from hearing that the recorder stopped it or went away. Showing a question, capturing,
// and writing lines are the effects the executable supplies.

public enum SessionEvent: Sendable {
    case line(String)
    /// The recorder closed stdin: it is gone.
    case inputClosed
    case consent(ConsentDecision)
    /// The user stopped the transcription from the menu bar.
    case userStop
}

/// A transcription in progress.
public struct Recording {
    public let updateTargets: @MainActor ([Int32]) -> Void
    /// Sends the pending segments and ends the capture.
    public let stop: @MainActor () async -> Void

    public init(updateTargets: @escaping @MainActor ([Int32]) -> Void, stop: @escaping @MainActor () async -> Void) {
        self.updateTargets = updateTargets
        self.stop = stop
    }
}

public struct SessionEffects {
    public let send: @MainActor (HelperMessage) -> Void
    /// Shows the consent question about `app`; `answered` gets the user's decision. Returns the
    /// call that closes the question unanswered.
    public let ask: @MainActor (_ app: String, _ answered: @escaping @MainActor (ConsentDecision) -> Void) -> @MainActor () -> Void
    /// Starts transcribing, or throws the `HelperFailure` to report.
    public let start: @MainActor (_ pids: [Int32], _ locale: String) async throws -> Recording
    /// Shows that the call is transcribed (`asked` is the app the user agreed to); `stop` is the
    /// user's stop. Returns the call that removes it.
    public let showRecording: @MainActor (_ pids: [Int32], _ asked: String?, _ stop: @escaping @MainActor () -> Void) -> @MainActor () -> Void
    public let note: @MainActor (String) -> Void

    public init(
        send: @escaping @MainActor (HelperMessage) -> Void,
        ask: @escaping @MainActor (String, @escaping @MainActor (ConsentDecision) -> Void) -> @MainActor () -> Void,
        start: @escaping @MainActor ([Int32], String) async throws -> Recording,
        showRecording: @escaping @MainActor ([Int32], String?, @escaping @MainActor () -> Void) -> @MainActor () -> Void,
        note: @escaping @MainActor (String) -> Void
    ) {
        self.send = send
        self.ask = ask
        self.start = start
        self.showRecording = showRecording
        self.note = note
    }
}

@MainActor
public final class SessionLoop {
    /// Without a host this session asks and shows the recording; with one, the host does.
    private let standalone: Bool
    private let effects: SessionEffects
    private let events: AsyncStream<SessionEvent>
    /// Where the stdin reader posts the recorder's lines and the end of its input.
    public nonisolated let input: AsyncStream<SessionEvent>.Continuation
    private var closeQuestion: (@MainActor () -> Void)?
    private var askedApp: String?
    private var recording: Recording?
    private var removeIndicator: (@MainActor () -> Void)?

    public init(standalone: Bool, effects: SessionEffects) {
        self.standalone = standalone
        self.effects = effects
        (events, input) = AsyncStream.makeStream(of: SessionEvent.self)
    }

    /// Handles events until the session is over; returns the exit code.
    public func run() async -> Int32 {
        for await event in events {
            if let code = await handle(event) { return code }
        }
        return 0
    }

    private func handle(_ event: SessionEvent) async -> Int32? {
        switch event {
        case .inputClosed:
            // The audio and any open question end with the process.
            closeQuestion?()
            return 0
        case .userStop:
            return await stop()
        case .consent(let decision):
            // An answer that crossed a stop is dropped with the session.
            guard closeQuestion != nil else { return nil }
            closeQuestion = nil
            effects.send(.consent(decision))
        case .line(let line):
            return await handle(line)
        }
        return nil
    }

    private func handle(_ line: String) async -> Int32? {
        let command: HelperCommand
        do { command = try HelperCommand(line: line) } catch {
            effects.note("ignored an invalid command line: \(error)")
            return nil
        }
        switch command {
        case .ask(let app) where standalone && closeQuestion == nil:
            askedApp = app
            let input = input
            closeQuestion = effects.ask(app) { input.yield(.consent($0)) }
        case .ask:
            // With a host, the host asks: this session has no window to ask in.
            effects.note("declined an ask that this session cannot show")
            effects.send(.consent(.declined))
        case .start(_, let pids, let locale) where recording == nil:
            do {
                recording = try await effects.start(pids, locale)
            } catch {
                effects.send(.failed(error as? HelperFailure ?? .captureFailed))
                return 1
            }
            if standalone {
                // No recording happens without the user seeing it.
                let input = input
                removeIndicator = effects.showRecording(pids, askedApp) { input.yield(.userStop) }
            }
            effects.send(.recording)
        case .start:
            effects.note("ignored a second start")
        case .updateTargets(let pids):
            recording?.updateTargets(pids)
        case .stop:
            return await stop()
        }
        return nil
    }

    /// The recorder's stop or the user's: the last segments, then `stopped`.
    private func stop() async -> Int32 {
        closeQuestion?()
        closeQuestion = nil
        removeIndicator?()
        removeIndicator = nil
        await recording?.stop()
        effects.send(.stopped)
        return 0
    }
}
