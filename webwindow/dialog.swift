import AppKit

/// A dialog panel for typing a URL to open in a new browser window.
///
/// The panel joins the active Space, including full-screen Spaces. Pressing
/// Command-O while viewing a full-screen window presents the dialog over that
/// Space.
final class OpenURLDialog: NSObject, NSTextFieldDelegate {
    var onOpen: (URL) -> Void = { _ in }
    var onCancel: () -> Void = {}
    var homeDirectory: String = NSHomeDirectory()
    var currentDirectory: String = FileManager.default.currentDirectoryPath

    private let presentWindow: (NSWindow) -> Void
    private(set) var panel: NSPanel?
    let urlField = NSTextField()
    let problemLabel = NSTextField(wrappingLabelWithString: "")

    init(presentWindow: @escaping (NSWindow) -> Void) {
        self.presentWindow = presentWindow
        super.init()
    }

    var isVisible: Bool {
        panel?.isVisible ?? false
    }

    /// Shows the dialog, focuses the URL text field, and selects any draft text
    /// currently in the field.
    func show() {
        let panel = self.panel ?? makePanel()
        if !panel.isVisible {
            panel.center()
        }
        problemLabel.stringValue = ""
        presentWindow(panel)
        panel.makeFirstResponder(urlField)
        urlField.selectText(nil)
    }

    private func makePanel() -> NSPanel {
        let contentRect = NSRect(x: 0, y: 0, width: 460, height: 112)
        let panel = NSPanel(
            contentRect: contentRect,
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        panel.title = "Open URL"
        panel.isFloatingPanel = false
        panel.hidesOnDeactivate = false
        panel.isReleasedWhenClosed = false
        panel.collectionBehavior = [.moveToActiveSpace, .fullScreenAuxiliary]

        let prompt = NSTextField(labelWithString: "URL:")
        prompt.frame = NSRect(x: 20, y: 70, width: 34, height: 20)

        urlField.placeholderString = "https://example.com"
        urlField.lineBreakMode = .byTruncatingTail
        urlField.usesSingleLineMode = true
        urlField.delegate = self
        urlField.frame = NSRect(x: 60, y: 68, width: 380, height: 24)

        problemLabel.textColor = .systemRed
        problemLabel.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        problemLabel.frame = NSRect(x: 20, y: 14, width: 252, height: 36)

        let cancel = NSButton(title: "Cancel", target: self, action: #selector(cancel))
        cancel.keyEquivalent = "\u{1b}"
        cancel.frame = NSRect(x: 280, y: 16, width: 76, height: 28)

        let open = NSButton(title: "Open", target: self, action: #selector(submit))
        open.keyEquivalent = "\r"
        open.frame = NSRect(x: 364, y: 16, width: 76, height: 28)

        let content = NSView(frame: contentRect)
        content.subviews = [prompt, urlField, problemLabel, cancel, open]

        panel.contentView = content
        panel.initialFirstResponder = urlField
        self.panel = panel
        return panel
    }

    @objc func submit() {
        switch parseUserURL(urlField.stringValue, homeDirectory: homeDirectory, currentDirectory: currentDirectory) {
        case .success(let url):
            urlField.stringValue = ""
            panel?.orderOut(nil)
            onOpen(url)
        case .failure(let problem):
            problemLabel.stringValue = problem.description
        }
    }

    @objc func cancel() {
        panel?.orderOut(nil)
        onCancel()
    }

    func control(_ control: NSControl, textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
        if commandSelector == #selector(NSResponder.insertNewline(_:)) {
            submit()
            return true
        }
        if commandSelector == #selector(NSResponder.cancelOperation(_:)) {
            cancel()
            return true
        }
        return false
    }
}
