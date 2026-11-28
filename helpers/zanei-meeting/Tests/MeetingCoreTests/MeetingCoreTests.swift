import Foundation
import MeetingCore
import Testing

@Test func decodesTheRecorderCommands() throws {
    let callID = "call_01JDTZ7Q5Y8V3K2M4N6P8R0S2T"
    #expect(
        try HelperCommand(line: #"{"type":"start","call_id":"\#(callID)","pids":[501],"locale":"ja-JP"}"#)
            == .start(callID: callID, pids: [501], locale: "ja-JP"))
    #expect(try HelperCommand(line: #"{"type":"update_targets","pids":[501,502]}"#) == .updateTargets(pids: [501, 502]))
    #expect(try HelperCommand(line: #"{"type":"ask","app":"Zoom"}"#) == .ask(app: "Zoom"))
    #expect(try HelperCommand(line: #"{"type":"stop"}"#) == .stop)
    #expect(throws: (any Error).self) { try HelperCommand(line: #"{"type":"record"}"#) }
    #expect(throws: (any Error).self) { try HelperCommand(line: #"{"type":"start","pids":[1],"locale":"ja-JP"}"#) }
}

/// The recorder rejects unknown fields and values, so these lines must match it exactly.
@Test func encodesTheRecorderMessages() {
    #expect(HelperMessage.consent(.declined).line == #"{"decision":"declined","type":"consent"}"#)
    #expect(HelperMessage.recording.line == #"{"type":"recording"}"#)
    #expect(
        HelperMessage.segment(side: .myself, startHostTime: 10, endHostTime: 20, text: "はい/了解").line
            == #"{"end_host_time":20,"side":"self","start_host_time":10,"text":"はい/了解","type":"segment"}"#)
    #expect(HelperMessage.failed(.transcriberFailed).line == #"{"reason":"transcriber_failed","type":"failed"}"#)
    #expect(HelperMessage.stopped.line == #"{"type":"stopped"}"#)
    let status = HelperStatus(
        locale: "ja-JP", osSupported: true, transcriberAvailable: true, localeStatus: .installed,
        microphone: .notDetermined, audioCapture: .unknown)
    #expect(
        status.line
            == #"{"audio_capture":"unknown","locale":"ja-JP","locale_status":"installed","microphone":"not_determined","os_supported":true,"transcriber_available":true}"#)
}

@Test func tapsTheAppAndTheProcessesItIsResponsibleFor() {
    let processes = [
        AudioProcessRef(object: 1, pid: 722),  // the browser
        AudioProcessRef(object: 2, pid: 5124),  // its audio helper
        AudioProcessRef(object: 3, pid: 900),  // another app
        AudioProcessRef(object: 4, pid: 950),  // a process whose responsibility is unknown
    ]
    let responsible: [Int32: Int32] = [722: 722, 5124: 722, 900: 900]
    #expect(tapTargets(appPIDs: [722], processes: processes, responsible: { responsible[$0] }) == [1, 2])
}

@Test func placesBuffersAfterSilenceAtTheirRealTime() {
    var timeline = Timeline()
    #expect(timeline.place(at: 1.0, duration: 0.5) == (1.0, true))
    // Host-clock jitter on a contiguous stream does not move the buffer.
    #expect(timeline.place(at: 1.52, duration: 0.5) == (1.5, false))
    // The tap went quiet for two seconds.
    #expect(timeline.place(at: 4.0, duration: 0.5) == (4.0, true))
}

@Test func recognizesTextOverSilentAudio() {
    var log = LoudnessLog()
    log.record(start: 0, duration: 5, peak: 0)
    log.record(start: 5, duration: 5, peak: 0.2)
    #expect(log.isSilent(from: 1, to: 4))
    #expect(!log.isSilent(from: 4, to: 6))
    // Audio the log does not hold is not known to be silent.
    #expect(!log.isSilent(from: 300, to: 301))
    log.record(start: 200, duration: 1, peak: 0)
    #expect(!log.isSilent(from: 1, to: 4))
}

@Test func parsesTheCommandLine() throws {
    #expect(try Mode(arguments: ["status"]) == .status(locale: nil))
    #expect(try Mode(arguments: ["prepare", "--locale", "en-US"]) == .prepare(locale: "en-US"))
    #expect(try Mode(arguments: ["session"]) == .session)
    #expect(throws: Mode.UsageError.self) { try Mode(arguments: ["status", "--locale"]) }
    #expect(throws: Mode.UsageError.self) { try Mode(arguments: ["record"]) }
}
