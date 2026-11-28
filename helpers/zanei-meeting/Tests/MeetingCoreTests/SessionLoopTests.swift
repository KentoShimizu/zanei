import MeetingCore
import Testing

/// What a session did through its effects, with no window or capture behind them.
@MainActor
private final class Effects {
    var sent: [HelperMessage] = []
    var questionsOpen = 0
    var indicatorsShown = 0
    var recordingStopped = false
    var answer: ConsentDecision?
    /// Posted after a question is shown, as the recorder or the user would act meanwhile.
    var afterAsk: [SessionEvent] = []
    var loop: SessionLoop?

    func make(standalone: Bool) -> SessionLoop {
        let loop = SessionLoop(standalone: standalone, effects: SessionEffects(
            send: { self.sent.append($0) },
            ask: { _, answered in
                self.questionsOpen += 1
                if let answer = self.answer { answered(answer) }
                self.afterAsk.forEach { self.loop?.input.yield($0) }
                return { self.questionsOpen -= 1 }
            },
            start: { _, _ in Recording(updateTargets: { _ in }, stop: { self.recordingStopped = true }) },
            showRecording: { _, _, stop in
                self.indicatorsShown += 1
                return { self.indicatorsShown -= 1 }
            },
            note: { _ in }))
        self.loop = loop
        return loop
    }
}

private let start = #"{"type":"start","call_id":"call_01JDTZ7Q5Y8V3K2M4N6P8R0S2T","pids":[722],"locale":"ja-JP"}"#

@MainActor
@Test func stopWhileTheQuestionIsUnansweredClosesItAndStops() async {
    let effects = Effects()
    effects.afterAsk = [.line(#"{"type":"stop"}"#)]
    let loop = effects.make(standalone: true)
    loop.input.yield(.line(#"{"type":"ask","app":"Zoom"}"#))
    #expect(await loop.run() == 0)
    #expect(effects.sent == [.stopped])
    #expect(effects.questionsOpen == 0)
}

@MainActor
@Test func theRecorderGoingAwayWhileTheQuestionIsUnansweredEndsTheSession() async {
    let effects = Effects()
    effects.afterAsk = [.inputClosed]
    let loop = effects.make(standalone: true)
    loop.input.yield(.line(#"{"type":"ask","app":"Zoom"}"#))
    #expect(await loop.run() == 0)
    #expect(effects.sent.isEmpty)
    #expect(effects.questionsOpen == 0)
}

@MainActor
@Test func theAnswerGoesBackAndTheRecordingShowsUntilTheUserStops() async {
    let effects = Effects()
    effects.answer = .accepted
    effects.afterAsk = [.line(start), .userStop]
    let loop = effects.make(standalone: true)
    loop.input.yield(.line(#"{"type":"ask","app":"Zoom"}"#))
    #expect(await loop.run() == 0)
    #expect(effects.sent == [.consent(.accepted), .recording, .stopped])
    #expect(effects.recordingStopped)
    #expect(effects.indicatorsShown == 0)
}

@MainActor
@Test func aSessionWithAHostNeitherAsksNorShows() async {
    let effects = Effects()
    let loop = effects.make(standalone: false)
    for line in [#"{"type":"ask","app":"Zoom"}"#, start, #"{"type":"stop"}"#] { loop.input.yield(.line(line)) }
    #expect(await loop.run() == 0)
    #expect(effects.sent == [.consent(.declined), .recording, .stopped])
    #expect(effects.questionsOpen == 0)
}
