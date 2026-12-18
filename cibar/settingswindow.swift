import AppKit

/// A window for editing the configuration file, and for starting and
/// stopping automatic sessions. Saving checks the settings, writes the file,
/// and tells `onSave`, keeping the settings it does not show as the file has
/// them; settings that are wrong, or a file that cannot be read, are not
/// written over, and the window says why.
final class SettingsWindow: NSObject, NSWindowDelegate {
    var onSave: () -> Void = {}
    private let url: URL
    private let startsSessions: () -> Bool
    private let setStartsSessions: (Bool) -> Void
    private var window: NSWindow?
    private let address = NSTextField()
    private let owners = NSTextField()
    private let sessions = NSButton(checkboxWithTitle: "Automatically send main failures to",
                                    target: nil, action: nil)
    let harnessPopup = NSPopUpButton(frame: .zero, pullsDown: false)
    /// Part of the title of the Claude session that starts each Claude
    /// session, shown only while Claude is chosen.
    let via = NSTextField()
    private let viaLabel = NSTextField(labelWithString: "via")
    private let folder = NSTextField()
    let prompt = NSTextView()
    /// Where the settings and their labels are laid out.
    private(set) var grid: NSGridView?
    private let problem = NSTextField(wrappingLabelWithString: "")
    /// Why the file could not be read when the window was filled in, if it
    /// could not be.
    private var unread: Problem?

    var selectedHarness: Harness {
        get {
            let index = harnessPopup.indexOfSelectedItem
            return index >= 0 && index < Harness.allCases.count ? Harness.allCases[index] : .gemini
        }
        set {
            if let index = Harness.allCases.firstIndex(of: newValue) {
                harnessPopup.selectItem(at: index)
            }
            harnessChanged()
        }
    }

    init(url: URL, startsSessions: @escaping () -> Bool, setStartsSessions: @escaping (Bool) -> Void) {
        self.url = url
        self.startsSessions = startsSessions
        self.setStartsSessions = setStartsSessions
        super.init()
        harnessPopup.addItems(withTitles: Harness.allCases.map(\.displayName))
        harnessPopup.controlSize = .small
        harnessPopup.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        harnessPopup.target = self
        harnessPopup.action = #selector(harnessChanged)
        via.placeholderString = defaultClaudeHub
        via.toolTip = "Part of the title of the running Claude session that starts each Claude session"
        via.widthAnchor.constraint(equalToConstant: 110).isActive = true
        for control in [via, viaLabel] {
            control.controlSize = .small
            control.font = harnessPopup.font
        }
    }

    /// Shows where Claude sessions come from only while Claude is chosen.
    @objc private func harnessChanged() {
        via.isHidden = selectedHarness != .claude
        viaLabel.isHidden = via.isHidden
    }

    var isVisible: Bool {
        window?.isVisible ?? false
    }

    /// The settings in the file as it is now, or new ones if there is none.
    private func saved() throws -> Settings {
        guard FileManager.default.fileExists(atPath: url.path) else { return Settings() }
        return try Settings(text: String(contentsOf: url, encoding: .utf8), name: url.lastPathComponent)
    }

    /// Shows the window, filled in from the file as it is now, unless it is
    /// showing already, with what has been typed into it.
    func show() {
        if let window, window.isVisible {
            NSApp.activate()
            window.makeKeyAndOrderFront(nil)
            return
        }
        let window = self.window ?? makeWindow()
        self.window = window
        fillIn()
        NSApp.activate()
        window.makeKeyAndOrderFront(nil)
    }

    /// Fills in the window from the file as it is now, or says why it cannot.
    func fillIn() {
        var settings = Settings()
        unread = nil
        do {
            settings = try saved()
        } catch {
            unread = Problem(description: "\(error). Once the file is mended, open this window again.")
        }
        address.stringValue = settings.address
        owners.stringValue = settings.owners
        let sessionsConfig = settings.sessions ?? Settings.Sessions()
        selectedHarness = sessionsConfig.harness
        folder.stringValue = sessionsConfig.folder
        via.stringValue = sessionsConfig.via
        prompt.string = sessionsConfig.prompt
        sessions.state = startsSessions() ? .on : .off
        problem.stringValue = unread?.description ?? ""
    }

    /// Builds the window, without showing it.
    func makeWindow() -> NSWindow {
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 640, height: 560),
                              styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
        window.title = "cibar Settings"
        window.isReleasedWhenClosed = false
        window.delegate = self
        func label(_ text: String) -> NSTextField {
            let label = NSTextField(labelWithString: text)
            label.alignment = .right
            return label
        }
        func scrolling(_ textView: NSTextView, height: CGFloat) -> NSScrollView {
            textView.isRichText = false
            textView.font = .monospacedSystemFont(ofSize: NSFont.smallSystemFontSize, weight: .regular)
            textView.isAutomaticQuoteSubstitutionEnabled = false
            textView.isAutomaticDashSubstitutionEnabled = false
            textView.isAutomaticTextReplacementEnabled = false
            textView.autoresizingMask = [.width]
            let scroll = TextScrollView(showing: textView)
            scroll.hasVerticalScroller = true
            scroll.borderType = .bezelBorder
            scroll.heightAnchor.constraint(equalToConstant: height).isActive = true
            return scroll
        }
        address.placeholderString = "host:port"
        owners.placeholderString = "owners, separated by commas; empty follows every owner"
        folder.placeholderString = "~"
        let placeholders = NSTextField(wrappingLabelWithString:
            "In the request, {repository}, {branch}, {workflow}, {job}, {job_url}, {event}, {sha}, "
            + "{run_url}, {checks_url} and {report} are filled in. An empty request starts no session.")
        placeholders.textColor = .secondaryLabelColor
        problem.textColor = .systemRed
        let sessionsRow = NSStackView(views: [sessions, harnessPopup, viaLabel, via])
        // The row keeps room for where Claude sessions come from while it is
        // hidden, so that nothing moves as it shows.
        sessionsRow.detachesHiddenViews = false
        sessionsRow.orientation = .horizontal
        sessionsRow.alignment = .firstBaseline
        sessionsRow.spacing = 6
        let grid = NSGridView(views: [
            [label("Relay:"), address],
            [label("Owners:"), owners],
            [NSGridCell.emptyContentView, sessionsRow],
            [label("Session folder:"), folder],
            [label("Request:"), scrolling(prompt, height: 260)],
            [NSGridCell.emptyContentView, placeholders],
            [NSGridCell.emptyContentView, problem],
        ])
        self.grid = grid
        grid.column(at: 0).xPlacement = .trailing
        grid.rowAlignment = .firstBaseline
        grid.columnSpacing = 8
        grid.rowSpacing = 10
        let save = NSButton(title: "Save", target: self, action: #selector(save))
        save.keyEquivalent = "\r"
        let cancel = NSButton(title: "Cancel", target: self, action: #selector(cancel))
        cancel.keyEquivalent = "\u{1b}"
        let buttons = NSStackView(views: [cancel, save])
        let content = NSView()
        for view in [grid, buttons] {
            view.translatesAutoresizingMaskIntoConstraints = false
            content.addSubview(view)
        }
        NSLayoutConstraint.activate([
            grid.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: 20),
            grid.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -20),
            grid.topAnchor.constraint(equalTo: content.topAnchor, constant: 20),
            buttons.topAnchor.constraint(equalTo: grid.bottomAnchor, constant: 16),
            buttons.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -20),
            buttons.bottomAnchor.constraint(equalTo: content.bottomAnchor, constant: -20),
        ])
        window.contentView = content
        window.center()
        return window
    }

    @objc func save() {
        do {
            if let unread { throw unread }
            var settings = try saved()
            settings.address = address.stringValue.trimmingCharacters(in: .whitespaces)
            settings.owners = owners.stringValue.trimmingCharacters(in: .whitespaces)
            settings.sessions = Settings.Sessions(
                harness: selectedHarness,
                folder: folder.stringValue.trimmingCharacters(in: .whitespaces),
                prompt: prompt.string,
                via: via.stringValue.trimmingCharacters(in: .whitespaces))
            _ = try Configuration(settings, name: "the settings")
            try FileManager.default.createDirectory(at: url.deletingLastPathComponent(),
                                                    withIntermediateDirectories: true)
            try settings.text.write(to: url, atomically: true, encoding: .utf8)
        } catch {
            problem.stringValue = "\(error)"
            return
        }
        setStartsSessions(sessions.state == .on)
        window?.orderOut(nil)
        onSave()
    }

    @objc private func cancel() {
        window?.orderOut(nil)
    }
}

/// A scroll view around a text view, whose first baseline is that of the
/// text's first line, so that a label beside it lines up with that line.
private final class TextScrollView: NSScrollView {
    private let text: NSTextView

    init(showing text: NSTextView) {
        self.text = text
        super.init(frame: .zero)
        documentView = text
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("TextScrollView is not archived")
    }

    /// Measured as the text would be with nothing scrolled, so that the
    /// label stays put as the text scrolls.
    override var firstBaselineOffsetFromTop: CGFloat {
        guard let layout = text.layoutManager, let font = text.font else { return super.firstBaselineOffsetFromTop }
        let border = isFlipped ? contentView.frame.minY : bounds.height - contentView.frame.maxY
        return border + text.textContainerOrigin.y + layout.defaultBaselineOffset(for: font)
    }
}
