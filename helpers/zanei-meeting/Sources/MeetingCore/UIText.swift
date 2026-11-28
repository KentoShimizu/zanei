/// The words of the standalone consent window and recording menu, in Japanese or English.
public struct UIText: Equatable, Sendable {
    public let question: String
    public let consentNote: String
    public let decline: String
    public let accept: String
    public let recording: String
    public let stop: String

    /// `app` is the call app's name; the first of `preferredLanguages` that is Japanese or
    /// English decides the language, English otherwise.
    public init(app: String, preferredLanguages: [String]) {
        let japanese = preferredLanguages.lazy.compactMap { language -> Bool? in
            language.hasPrefix("ja") ? true : language.hasPrefix("en") ? false : nil
        }.first ?? false
        if japanese {
            question = "\(app) の通話を文字起こししますか"
            consentNote = "相手の同意が必要です"
            decline = "今回はしない"
            accept = "文字起こしする"
            recording = "\(app) の通話を文字起こし中"
            stop = "止める"
        } else {
            question = "Transcribe the \(app) call?"
            consentNote = "The other side must agree."
            decline = "Not Now"
            accept = "Transcribe"
            recording = "Transcribing the \(app) call"
            stop = "Stop"
        }
    }
}
