// Pure rules of the capture: which audio processes belong to the call, where each buffer
// lands on the transcriber's timeline, and the command line.

/// A CoreAudio process object and its pid.
public struct AudioProcessRef: Equatable, Sendable {
    public let object: UInt32
    public let pid: Int32

    public init(object: UInt32, pid: Int32) {
        self.object = object
        self.pid = pid
    }
}

/// The process objects whose sound is the call's: the app's own processes and every process
/// macOS holds one of them responsible for (a browser's audio helper, for example).
public func tapTargets(
    appPIDs: Set<Int32>, processes: [AudioProcessRef], responsible: (Int32) -> Int32?
) -> [UInt32] {
    processes.filter { appPIDs.contains($0.pid) || responsible($0.pid).map(appPIDs.contains) == true }
        .map(\.object)
}

/// What the running tap does when its targets are computed again.
public enum TapChange: Equatable, Sendable {
    case keep
    case retarget([UInt32])
    /// Nothing of the call is left to tap: the tap closes and the session fails.
    case lost
}

/// `appPIDsReplaced` is true when the recorder named new app processes (`update_targets`),
/// false when only the system's process list changed. New app pids with no audio process leave
/// nothing of the call, while the old tap would keep recording processes that are no longer
/// the call's. An app whose processes all ended has ended its call, which the recorder closes,
/// so the tap is kept until then.
public func tapChange(current: [UInt32], next: [UInt32], appPIDsReplaced: Bool) -> TapChange {
    if next.isEmpty { return appPIDsReplaced ? .lost : .keep }
    return Set(next) == Set(current) ? .keep : .retarget(next)
}

/// Places captured buffers on the analyzer's timeline. A process tap delivers nothing while
/// the call is silent, so a buffer after a pause gets an explicit start time; buffers that
/// follow on directly (within host-clock jitter) get none and stay contiguous.
public struct Timeline: Sendable {
    public static let jitterSeconds = 0.05
    private var expectedStart: Double?

    public init() {}

    /// Where a buffer captured at `seconds` (since the session began) and lasting `duration`
    /// lands, and whether the analyzer must be told so (it is not contiguous).
    public mutating func place(at seconds: Double, duration: Double) -> (start: Double, explicit: Bool) {
        let at = max(0, seconds)
        if let expected = expectedStart, at <= expected + Self.jitterSeconds {
            expectedStart = expected + duration
            return (expected, false)
        }
        expectedStart = at + duration
        return (at, true)
    }
}

/// The peak level of recent audio on the analyzer's timeline. On a real call the transcriber produced a
/// short utterance from a call side that was digital silence the whole time (peak 0), so text
/// whose audio never rises above `silencePeak` cannot be speech and is dropped.
public struct LoudnessLog: Sendable {
    /// About -60 dBFS: a quiet room on a microphone stays above it, digital silence below.
    public static let silencePeak: Float = 0.001
    /// Covers the transcriber's latency (a median of 8 s on real calls) with room to spare.
    public static let windowSeconds = 120.0
    private var entries: [(start: Double, end: Double, peak: Float)] = []

    public init() {}

    public mutating func record(start: Double, duration: Double, peak: Float) {
        entries.append((start, start + duration, peak))
        if let first = entries.first, first.end < start - Self.windowSeconds {
            entries.removeAll { $0.end < start - Self.windowSeconds }
        }
    }

    /// Whether the audio from `start` to `end` is known and silent throughout.
    public func isSilent(from start: Double, to end: Double) -> Bool {
        let overlapping = entries.filter { $0.end > start && $0.start < end }
        return !overlapping.isEmpty && overlapping.allSatisfy { $0.peak < Self.silencePeak }
    }
}

public enum Mode: Equatable, Sendable {
    case status(locale: String?)
    case prepare(locale: String?)
    /// `standalone`: the recorder runs without a host, so this helper asks for consent and
    /// shows the recording in the menu bar; with a host, the host shows both.
    case session(standalone: Bool)

    public struct UsageError: Error, CustomStringConvertible {
        public let description = "usage: zanei-meeting status [--locale <LOCALE>] | prepare [--locale <LOCALE>] | session [--standalone]"
    }

    /// Parses the arguments after the executable name.
    public init(arguments: [String]) throws {
        switch arguments.first {
        case "session" where arguments.count == 1:
            self = .session(standalone: false)
        case "session" where arguments == ["session", "--standalone"]:
            self = .session(standalone: true)
        case let command? where command == "status" || command == "prepare":
            let rest = Array(arguments.dropFirst())
            let locale: String?
            switch rest.count {
            case 0: locale = nil
            case 2 where rest[0] == "--locale" && !rest[1].isEmpty: locale = rest[1]
            default: throw UsageError()
            }
            self = command == "status" ? .status(locale: locale) : .prepare(locale: locale)
        default:
            throw UsageError()
        }
    }
}
