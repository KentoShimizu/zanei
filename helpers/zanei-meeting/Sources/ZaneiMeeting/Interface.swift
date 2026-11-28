// What a standalone recorder shows, in plain system controls only: the consent window for a
// detected call, and a menu bar item for as long as a call is transcribed. Nothing here runs
// when a host (Pantaray) shows its own.
import AppKit
import MeetingCore

/// A small floating window at the top right that does not take focus from the call. There is
/// no default button, so Return never starts a transcription.
@MainActor
final class ConsentWindow: NSObject {
    private let panel = NSPanel(
        contentRect: .zero, styleMask: [.titled, .nonactivatingPanel, .utilityWindow], backing: .buffered, defer: true)
    private var answer: CheckedContinuation<ConsentDecision, Never>?

    /// Shows the window and waits for the user's answer. Unanswered, it stays until the recorder
    /// gives up on the call and closes the session, which ends this process.
    static func ask(_ text: UIText) async -> ConsentDecision {
        let window = ConsentWindow(text)
        let decision = await withCheckedContinuation { continuation in
            window.answer = continuation
            window.show(text)
        }
        // The buttons hold their target weakly: the window lives until it is answered.
        withExtendedLifetime(window) {}
        return decision
    }

    private init(_ text: UIText) {
        super.init()
        let question = NSTextField(labelWithString: text.question)
        question.font = .boldSystemFont(ofSize: NSFont.systemFontSize)
        let note = NSTextField(labelWithString: text.consentNote)
        note.textColor = .secondaryLabelColor
        let buttons = NSStackView(views: [
            NSButton(title: text.decline, target: self, action: #selector(decline)),
            NSButton(title: text.accept, target: self, action: #selector(accept)),
        ])
        let content = NSStackView(views: [question, note, buttons])
        content.orientation = .vertical
        content.alignment = .leading
        content.edgeInsets = NSEdgeInsets(top: 16, left: 20, bottom: 16, right: 20)
        content.setCustomSpacing(16, after: note)
        panel.contentView = content
        panel.title = "Zanei"
        panel.level = .floating
        panel.hidesOnDeactivate = false
        panel.becomesKeyOnlyIfNeeded = true
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
    }

    private func show(_ text: UIText) {
        panel.setContentSize(panel.contentView?.fittingSize ?? .zero)
        if let screen = NSScreen.main?.visibleFrame {
            let size = panel.frame.size
            panel.setFrameOrigin(NSPoint(x: screen.maxX - size.width - 16, y: screen.maxY - size.height - 16))
        }
        panel.orderFrontRegardless()
        // The window appears without focus; VoiceOver users hear the question.
        NSAccessibility.post(
            element: panel, notification: .announcementRequested,
            userInfo: [.announcement: "\(text.question) \(text.consentNote)", .priority: NSAccessibilityPriorityLevel.high.rawValue])
    }

    @objc private func decline() { finish(.declined) }
    @objc private func accept() { finish(.accepted) }

    private func finish(_ decision: ConsentDecision) {
        panel.orderOut(nil)
        answer?.resume(returning: decision)
        answer = nil
    }
}

/// The menu bar item of a transcribed call: what is transcribed, and Stop.
@MainActor
final class RecordingMenu: NSObject {
    private let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
    private let stopped: @MainActor () -> Void

    init(_ text: UIText, stopped: @escaping @MainActor () -> Void) {
        self.stopped = stopped
        super.init()
        item.button?.image = NSImage(systemSymbolName: "waveform", accessibilityDescription: text.recording)
        let menu = NSMenu()
        menu.autoenablesItems = false
        let title = NSMenuItem(title: text.recording, action: nil, keyEquivalent: "")
        title.isEnabled = false
        menu.addItem(title)
        menu.addItem(.separator())
        let stop = NSMenuItem(title: text.stop, action: #selector(stop), keyEquivalent: "")
        stop.target = self
        menu.addItem(stop)
        item.menu = menu
    }

    @objc private func stop() {
        remove()
        stopped()
    }

    func remove() {
        NSStatusBar.system.removeStatusItem(item)
    }
}
