import AVFoundation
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
    #expect(try Mode(arguments: ["session"]) == .session(standalone: false))
    #expect(try Mode(arguments: ["session", "--standalone"]) == .session(standalone: true))
    #expect(throws: Mode.UsageError.self) { try Mode(arguments: ["session", "--host"]) }
    #expect(throws: Mode.UsageError.self) { try Mode(arguments: ["status", "--locale"]) }
    #expect(throws: Mode.UsageError.self) { try Mode(arguments: ["record"]) }
}

@Test func failsWhenNewAppPIDsLeaveNothingToTap() {
    let processes = [AudioProcessRef(object: 1, pid: 722), AudioProcessRef(object: 2, pid: 5124)]
    let responsible: [Int32: Int32] = [722: 722, 5124: 722]
    let running = tapTargets(appPIDs: [722], processes: processes, responsible: { responsible[$0] })
    // The old processes keep running, but the recorder names no app process, or one that has no audio yet.
    for pids: Set<Int32> in [[], [4242]] {
        let next = tapTargets(appPIDs: pids, processes: processes, responsible: { responsible[$0] })
        #expect(tapChange(current: running, next: next, appPIDsReplaced: true) == .lost)
    }
    // The app quitting empties the list too; the recorder ends that call.
    #expect(tapChange(current: running, next: [], appPIDsReplaced: false) == .keep)
    #expect(tapChange(current: running, next: [2, 1], appPIDsReplaced: false) == .keep)
    #expect(tapChange(current: running, next: [1, 2, 3], appPIDsReplaced: false) == .retarget([1, 2, 3]))
}

/// A voice on the second channel only must not read as silence after the downmix.
@Test func measuresSpeechOnAnyChannelOfTheConvertedAudio() throws {
    let input = try #require(AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2))
    let buffer = try #require(AVAudioPCMBuffer(pcmFormat: input, frameCapacity: 4_800))
    buffer.frameLength = 4_800
    let channels = try #require(buffer.floatChannelData)
    for index in 0..<4_800 {
        channels[0][index] = 0
        channels[1][index] = 0.5 * sin(Float(index) * 2 * .pi * 440 / 48_000)
    }
    let analyzer = try #require(AVAudioFormat(commonFormat: .pcmFormatInt16, sampleRate: 16_000, channels: 1, interleaved: false))
    let converted = try #require(AnalyzerConverter(format: analyzer).convert(buffer))
    #expect(converted.frameLength > 0)
    #expect(converted.peak > LoudnessLog.silencePeak)
}

@Test func speaksTheUsersLanguage() {
    let japanese = UIText(app: "Zoom", preferredLanguages: ["ja-JP", "en-US"])
    #expect(japanese.question == "Zoom の通話を文字起こししますか")
    #expect(japanese.recording == "Zoom の通話を文字起こし中")
    // The first preferred language the helper speaks wins.
    #expect(UIText(app: "Zoom", preferredLanguages: ["fr-FR", "ja"]) == japanese)
    #expect(UIText(app: "Zoom", preferredLanguages: ["en-GB", "ja-JP"]).question == "Transcribe the Zoom call?")
    #expect(UIText(app: "Zoom", preferredLanguages: ["fr-FR"]).stop == "Stop")
}
