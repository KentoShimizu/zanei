// The line protocol with the recorder: one JSON object per line on stdin and stdout. The
// canonical definition is `crates/zanei-core/src/meeting/helper.rs`; these shapes mirror it.
import Foundation

/// Recorder to helper.
public enum HelperCommand: Equatable, Sendable {
    /// Standalone only: ask the user about a call in `app` (its display name).
    case ask(app: String)
    /// `pids` are the call app's own processes; the helper adds the ones they are responsible for.
    case start(callID: String, pids: [Int32], locale: String)
    /// Replaces the app processes of `start`.
    case updateTargets(pids: [Int32])
    /// Finish the pending text, send it, then `stopped`, and exit.
    case stop

    public init(line: String) throws {
        self = try JSONDecoder().decode(HelperCommand.self, from: Data(line.utf8))
    }
}

extension HelperCommand: Decodable {
    private enum Keys: String, CodingKey {
        case type, app, pids, locale
        case callID = "call_id"
    }

    public init(from decoder: any Decoder) throws {
        let line = try decoder.container(keyedBy: Keys.self)
        switch try line.decode(String.self, forKey: .type) {
        case "ask": self = .ask(app: try line.decode(String.self, forKey: .app))
        case "start":
            self = .start(
                callID: try line.decode(String.self, forKey: .callID),
                pids: try line.decode([Int32].self, forKey: .pids),
                locale: try line.decode(String.self, forKey: .locale))
        case "update_targets": self = .updateTargets(pids: try line.decode([Int32].self, forKey: .pids))
        case "stop": self = .stop
        case let other:
            throw DecodingError.dataCorruptedError(forKey: .type, in: line, debugDescription: "unknown command \(other)")
        }
    }
}

/// Whose speech a segment is: the user's microphone, or the audio the call app played.
public enum Side: String, Encodable, Sendable {
    case myself = "self"
    case others
}

public enum ConsentDecision: String, Encodable, Sendable {
    case accepted, declined
}

public enum HelperFailure: String, Encodable, Error, Sendable {
    case captureFailed = "capture_failed"
    case transcriberFailed = "transcriber_failed"
}

/// Helper to recorder.
public enum HelperMessage: Equatable, Sendable {
    case consent(ConsentDecision)
    case recording
    /// One finalized utterance; host times are `mach_absolute_time` ticks of the speech span.
    case segment(side: Side, startHostTime: UInt64, endHostTime: UInt64, text: String)
    case failed(HelperFailure)
    case stopped

    public var line: String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        // Encoding these shapes cannot fail.
        return String(decoding: try! encoder.encode(self), as: UTF8.self)
    }
}

extension HelperMessage: Encodable {
    private enum Keys: String, CodingKey {
        case type, decision, side, text, reason
        case startHostTime = "start_host_time"
        case endHostTime = "end_host_time"
    }

    public func encode(to encoder: any Encoder) throws {
        var line = encoder.container(keyedBy: Keys.self)
        switch self {
        case .consent(let decision):
            try line.encode("consent", forKey: .type)
            try line.encode(decision, forKey: .decision)
        case .recording:
            try line.encode("recording", forKey: .type)
        case .segment(let side, let start, let end, let text):
            try line.encode("segment", forKey: .type)
            try line.encode(side, forKey: .side)
            try line.encode(start, forKey: .startHostTime)
            try line.encode(end, forKey: .endHostTime)
            try line.encode(text, forKey: .text)
        case .failed(let reason):
            try line.encode("failed", forKey: .type)
            try line.encode(reason, forKey: .reason)
        case .stopped:
            try line.encode("stopped", forKey: .type)
        }
    }
}

public enum PermissionState: String, Encodable, Sendable {
    case granted, denied
    case notDetermined = "not_determined"
    /// The helper could not check; the recorder treats it as not granted.
    case unknown
}

public enum LocaleStatus: String, Encodable, Sendable {
    case unsupported, supported, downloading, installed
}

/// The single line `zanei-meeting status [--locale <LOCALE>]` prints.
public struct HelperStatus: Encodable, Equatable, Sendable {
    public let locale: String
    public let osSupported: Bool
    public let transcriberAvailable: Bool
    public let localeStatus: LocaleStatus
    public let microphone: PermissionState
    public let audioCapture: PermissionState

    public init(
        locale: String, osSupported: Bool, transcriberAvailable: Bool, localeStatus: LocaleStatus,
        microphone: PermissionState, audioCapture: PermissionState
    ) {
        self.locale = locale
        self.osSupported = osSupported
        self.transcriberAvailable = transcriberAvailable
        self.localeStatus = localeStatus
        self.microphone = microphone
        self.audioCapture = audioCapture
    }

    private enum CodingKeys: String, CodingKey {
        case locale, microphone
        case osSupported = "os_supported"
        case transcriberAvailable = "transcriber_available"
        case localeStatus = "locale_status"
        case audioCapture = "audio_capture"
    }

    public var line: String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        return String(decoding: try! encoder.encode(self), as: UTF8.self)
    }
}
