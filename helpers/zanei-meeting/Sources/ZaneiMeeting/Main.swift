// zanei-meeting: transcribes a call on device for the Zanei recorder, which runs it from the
// directory of its own executable.
//
//   status [--locale <LOCALE>]   prints one HelperStatus line
//   prepare [--locale <LOCALE>]  asks for the permissions, installs the speech model, exits
//   session [--standalone]       the line protocol on stdin and stdout, for one call;
//                                standalone (no host) asks and shows the recording itself
//
// stderr carries diagnostics for the recorder's log; it never carries transcript text.
import AppKit
import MeetingCore
import Speech

func note(_ message: String) {
    FileHandle.standardError.write(Data("zanei-meeting: \(message)\n".utf8))
}

@main
struct ZaneiMeeting {
    static func main() {
        let mode: Mode
        do { mode = try Mode(arguments: Array(CommandLine.arguments.dropFirst())) } catch {
            note("\(error)")
            exit(64)
        }
        // The one OS branch: transcription needs macOS 26 (SpeechTranscriber).
        guard #available(macOS 26.0, *) else {
            guard case .status(let locale) = mode else {
                note("transcription requires macOS 26 or later")
                exit(2)
            }
            print(HelperStatus(
                locale: locale ?? Locale.preferredLanguages.first ?? Locale.current.identifier,
                osSupported: false, transcriberAvailable: false, localeStatus: .unsupported,
                microphone: Permissions.microphone(), audioCapture: Permissions.audioCapture()
            ).line)
            exit(0)
        }
        Task { @MainActor in
            switch mode {
            case .status(let locale): print(await status(locale).line)
            case .prepare(let locale): exit(await prepare(locale))
            case .session(let standalone):
                // The menu's Stop reaches the controller weakly: it lives as long as the session.
                let controller = SessionController(standalone: standalone)
                let code = await controller.run()
                withExtendedLifetime(controller) {}
                exit(code)
            }
            exit(0)
        }
        guard case .session(standalone: true) = mode else { dispatchMain() }
        // The consent window and the menu bar item need the app's event loop, which also runs
        // the main actor. No Dock icon.
        NSApplication.shared.setActivationPolicy(.accessory)
        NSApplication.shared.run()
    }
}

@available(macOS 26.0, *)
func status(_ requested: String?) async -> HelperStatus {
    let (identifier, locale) = await resolveLocale(requested)
    var localeState = LocaleStatus.unsupported
    if let locale { localeState = await localeStatus(locale) }
    return HelperStatus(
        locale: identifier, osSupported: true, transcriberAvailable: SpeechTranscriber.isAvailable,
        localeStatus: localeState, microphone: Permissions.microphone(), audioCapture: Permissions.audioCapture())
}

/// Shows each permission dialog the user has not answered, then installs the model. A denied
/// permission or an unsupported locale is not a failure here: `status` reports it.
@available(macOS 26.0, *)
func prepare(_ requested: String?) async -> Int32 {
    if Permissions.microphone() == .notDetermined { await Permissions.requestMicrophone() }
    if Permissions.audioCapture() == .notDetermined, !(await Permissions.requestAudioCapture()) {
        note("System Audio Recording cannot be requested on this macOS")
    }
    guard SpeechTranscriber.isAvailable, let locale = await resolveLocale(requested).locale else { return 0 }
    do {
        try await installModel(locale)
        return 0
    } catch {
        note("installing the speech model failed: \(error)")
        return 1
    }
}
