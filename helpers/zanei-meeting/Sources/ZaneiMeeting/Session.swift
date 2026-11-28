// `zanei-meeting session`: one call's transcription, driven by the recorder over stdin and
// stdout. Audio exists only in memory between the capture callbacks and the analyzers; nothing
// is written to disk, so a crash or kill leaves no audio behind.
import AppKit
import AVFoundation
import CoreAudio
import MeetingCore

/// Writes protocol lines to stdout, one at a time from any thread.
final class Output: Sendable {
    private let lock = NSLock()

    func send(_ message: HelperMessage) {
        lock.withLock {
            // The recorder closed the pipe: it is gone, and so is the session.
            do { try FileHandle.standardOutput.write(contentsOf: Data((message.line + "\n").utf8)) } catch { exit(0) }
        }
    }
}

@available(macOS 26.0, *)
@MainActor
final class SessionController {
    private let output = Output()
    private let standalone: Bool
    private var recorder: Recorder?
    private var menu: RecordingMenu?
    private var stopping: Task<Void, Never>?
    /// The app the user was asked about, by the name the recorder gave.
    private var askedApp: String?

    init(standalone: Bool) {
        self.standalone = standalone
    }

    func run() async -> Int32 {
        do {
            for try await line in FileHandle.standardInput.bytes.lines {
                if let code = await handle(line) { return code }
            }
        } catch {
            note("reading stdin failed: \(error)")
        }
        // stdin closed: the recorder is gone. The audio dies with this process.
        return 0
    }

    /// The exit code once the session is over.
    private func handle(_ line: String) async -> Int32? {
        let command: HelperCommand
        do { command = try HelperCommand(line: line) } catch {
            note("ignored an invalid command line: \(error)")
            return nil
        }
        switch command {
        case .ask(let app) where standalone:
            askedApp = app
            output.send(.consent(await ConsentWindow.ask(text(app))))
        case .ask:
            // With a host, the host asks; this session has no window to ask in.
            note("declined an ask in a session with a host")
            output.send(.consent(.declined))
        case .start(_, let pids, let locale) where recorder == nil:
            do {
                recorder = try await Recorder(pids: pids, locale: locale, output: output)
            } catch {
                output.send(.failed(error as? HelperFailure ?? .captureFailed))
                return 1
            }
            if standalone {
                // A recording without the user knowing does not happen: the menu shows it, and
                // stopping there is the user's stop.
                let app = askedApp ?? pids.lazy.compactMap { NSRunningApplication(processIdentifier: $0)?.localizedName }.first ?? "?"
                menu = RecordingMenu(text(app)) { [weak self] in
                    Task { await self?.stop() }
                }
            }
            output.send(.recording)
        case .start:
            note("ignored a second start")
        case .updateTargets(let pids):
            recorder?.updateTargets(pids)
        case .stop:
            await stop()
        }
        return nil
    }

    /// Sends the last segments and `stopped`, then exits: asked by the recorder, or the user's
    /// own stop in the menu. Whichever comes second waits for the first.
    private func stop() async -> Never {
        if stopping == nil {
            stopping = Task {
                menu?.remove()
                await recorder?.stop()
                output.send(.stopped)
                exit(0)
            }
        }
        await stopping?.value
        exit(0)
    }

    private func text(_ app: String) -> UIText {
        UIText(app: app, preferredLanguages: Locale.preferredLanguages)
    }
}

@available(macOS 26.0, *)
@MainActor
final class Recorder {
    private let output: Output
    private var appPIDs: Set<Int32>
    private let mine: SideTranscriber
    private let theirs: SideTranscriber
    private let microphone = Microphone()
    private var tap: ProcessTap?
    private var tapped: [AudioObjectID] = []
    private var listeners: [(AudioObjectPropertySelector, AudioObjectPropertyListenerBlock)] = []
    private var over = false

    /// Starts both sides or throws the failure to report. Permissions and the model were
    /// prepared beforehand; without them nothing is recorded.
    init(pids: [Int32], locale identifier: String, output: Output) async throws {
        self.output = output
        appPIDs = Set(pids)
        guard Permissions.microphone() == .granted, Permissions.audioCapture() == .granted else {
            note("microphone or system audio recording is not granted")
            throw HelperFailure.captureFailed
        }
        guard let locale = await resolveLocale(identifier).locale, await localeStatus(locale) == .installed else {
            note("the speech model for \(identifier) is not installed")
            throw HelperFailure.transcriberFailed
        }
        let anchor = mach_absolute_time()
        let route = FailureRoute()
        do {
            mine = try await SideTranscriber(side: .myself, locale: locale, anchorHostTime: anchor) { route.report(.transcriberFailed) }
            theirs = try await SideTranscriber(side: .others, locale: locale, anchorHostTime: anchor) { route.report(.transcriberFailed) }
            for side in [mine, theirs] {
                try await side.start(segment: output.send) { route.report(.transcriberFailed) }
            }
        } catch {
            // Two analyzers at once can exceed the OS limit (insufficientResources).
            note("the transcriber did not start: \(error)")
            throw HelperFailure.transcriberFailed
        }
        do {
            let mine = mine
            try microphone.start(deliver: { buffer, time in mine.feed(buffer, hostTime: time) }) { route.report(.captureFailed) }
            try listen(kAudioHardwarePropertyProcessObjectList) { [weak self] in self?.retarget(appPIDsReplaced: false) }
            // A restart destroys every tap and device the helper holds.
            try listen(kAudioHardwarePropertyServiceRestarted) { route.report(.captureFailed) }
            try openTap(targets())
        } catch {
            note("capture did not start: \(error)")
            await teardown()
            throw HelperFailure.captureFailed
        }
        route.attach(self)
    }

    func updateTargets(_ pids: [Int32]) {
        appPIDs = Set(pids)
        retarget(appPIDsReplaced: true)
    }

    func stop() async {
        guard !over else { return }
        over = true
        stopCapture()
        async let first: Void = mine.finish()
        async let second: Void = theirs.finish()
        _ = await (first, second)
    }

    private func targets() -> [AudioObjectID] {
        tapTargets(appPIDs: appPIDs, processes: audioProcesses(), responsible: responsiblePID)
    }

    private func openTap(_ objects: [AudioObjectID]) throws {
        guard !objects.isEmpty else { throw CoreAudioError(call: "finding the call app's audio", status: kAudioHardwareBadObjectError) }
        let theirs = theirs
        tap = try ProcessTap(
            processes: objects, deliver: { buffer, time in theirs.feed(buffer, hostTime: time) },
            formatChanged: { [weak self] in MainActor.assumeIsolated { self?.rebuildTap() } })
        tapped = objects
    }

    /// Follows the call app's processes as they come and go.
    private func retarget(appPIDsReplaced: Bool) {
        guard !over, let tap else { return }
        switch tapChange(current: tapped, next: targets(), appPIDsReplaced: appPIDsReplaced) {
        case .keep:
            break
        case .retarget(let objects):
            if tap.update(processes: objects) { tapped = objects } else { rebuildTap() }
        case .lost:
            note("the call app has no audio process left to tap")
            fail(.captureFailed)
        }
    }

    private func rebuildTap() {
        guard !over else { return }
        tap?.close()
        tap = nil
        do { try openTap(targets()) } catch {
            note("the call audio could not be reopened: \(error)")
            fail(.captureFailed)
        }
    }

    private func teardown() async {
        stopCapture()
        await mine.cancel()
        await theirs.cancel()
    }

    private func stopCapture() {
        microphone.stop()
        tap?.close()
        tap = nil
        for (selector, listener) in listeners {
            var address = propertyAddress(selector)
            AudioObjectRemovePropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &address, .main, listener)
        }
        listeners = []
    }

    private func listen(_ selector: AudioObjectPropertySelector, _ handler: @escaping @MainActor () -> Void) throws {
        var address = propertyAddress(selector)
        let listener: AudioObjectPropertyListenerBlock = { _, _ in MainActor.assumeIsolated { handler() } }
        let status = AudioObjectAddPropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &address, .main, listener)
        guard status == noErr else { throw CoreAudioError(call: "listening to the audio system", status: status) }
        listeners.append((selector, listener))
    }

    /// Ends the session on a failure it cannot recover from: there is no fallback path.
    fileprivate func fail(_ reason: HelperFailure) {
        guard !over else { return }
        over = true
        // No more audio reaches the analyzers from here on.
        stopCapture()
        Task {
            await teardown()
            output.send(.failed(reason))
            exit(1)
        }
    }
}

/// Carries failures from capture and analyzer callbacks to the recorder, holding one that
/// arrives while the recorder is still starting.
@available(macOS 26.0, *)
@MainActor
private final class FailureRoute {
    private weak var recorder: Recorder?
    private var pending: HelperFailure?

    nonisolated func report(_ reason: HelperFailure) {
        Task { @MainActor in
            if let recorder { recorder.fail(reason) } else if pending == nil { pending = reason }
        }
    }

    func attach(_ recorder: Recorder) {
        self.recorder = recorder
        if let pending { recorder.fail(pending) }
    }
}
