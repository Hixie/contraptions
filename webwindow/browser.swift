import AppKit
import WebKit

/// Functions that show windows, toggle full screen, and open external URLs.
struct WindowDriver {
    var presentWindow: (NSWindow) -> Void
    var toggleFullScreen: (NSWindow) -> Void
    var openExternalURL: (URL) -> Void

    static let live = WindowDriver(
        presentWindow: { window in
            NSApp.activate()
            window.makeKeyAndOrderFront(nil)
        },
        toggleFullScreen: { window in
            window.toggleFullScreen(nil)
        },
        openExternalURL: { url in
            NSWorkspace.shared.open(url)
        }
    )
}

/// One window whose sole content view is a `WKWebView`.
///
/// Activating a link or requesting a new window asks `BrowserController` for a
/// new `BrowserWindow`. That new window enters full screen when the window
/// containing the link is in full screen or entering full screen.
final class BrowserWindow: NSObject, NSWindowDelegate, WKNavigationDelegate, WKUIDelegate, NSMenuItemValidation {
    enum FullScreenState {
        case windowed
        case entering
        case active
        case exiting
    }

    private enum DisplayedDocument {
        case uncommitted(initialURL: URL?)
        case rendered(committedURL: URL)
        case errorPage(failedURL: URL?)

        var url: URL? {
            switch self {
            case .uncommitted(let initialURL):
                return initialURL
            case .rendered(let committedURL):
                return committedURL
            case .errorPage(let failedURL):
                return failedURL
            }
        }
    }

    private static let zoomLevels: [CGFloat] = [
        0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9,
        1.0,
        1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
    ]

    let window: NSWindow
    let webView: WKWebView
    private let createdAsPopup: Bool
    private weak var controller: BrowserController?

    fileprivate private(set) var fullScreenState: FullScreenState
    private(set) var windowedFrame: NSRect
    private(set) var completedLoads = 0
    private var displayed: DisplayedDocument
    private var pendingActionURL: URL?
    private var provisionalURL: URL?
    private var provisionalNavigation: WKNavigation?
    private var committedNavigation: WKNavigation?
    private var suppressedFailureNavigation: WKNavigation?
    private var awaitingErrorPagePolicy = false
    private var errorNavigations = Set<ObjectIdentifier>()
    private var observations: [NSKeyValueObservation] = []

    init(
        configuration: WKWebViewConfiguration,
        contentRect: NSRect,
        fullScreen: Bool,
        pageZoom: CGFloat = 1.0,
        initialURL: URL? = nil,
        createdAsPopup: Bool = false,
        controller: BrowserController,
        configureWindow: (NSWindow) -> Void = { _ in }
    ) {
        self.fullScreenState = fullScreen ? .entering : .windowed
        self.displayed = .uncommitted(initialURL: initialURL)
        self.createdAsPopup = createdAsPopup
        self.controller = controller

        configuration.preferences.isElementFullscreenEnabled = true
        let webView = WKWebView(frame: NSRect(origin: .zero, size: contentRect.size), configuration: configuration)
        webView.autoresizingMask = [.width, .height]
        webView.pageZoom = pageZoom

        let window = NSWindow(
            contentRect: contentRect,
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.collectionBehavior = [.fullScreenPrimary]
        window.tabbingMode = .disallowed
        window.isRestorable = false
        window.isReleasedWhenClosed = false
        window.title = applicationName
        window.contentView = webView
        window.initialFirstResponder = webView
        configureWindow(window)

        self.window = window
        self.webView = webView
        self.windowedFrame = window.frame
        super.init()

        window.delegate = self
        webView.navigationDelegate = self
        webView.uiDelegate = self

        observations = [
            webView.observe(\.title, options: [.new]) { [weak self] _, _ in
                self?.updateWindowTitle()
            },
            webView.observe(\.url, options: [.new]) { [weak self] webView, _ in
                guard let self else { return }
                if self.provisionalNavigation == nil,
                   case .rendered(let previous) = self.displayed,
                   let url = webView.url,
                   webView.backForwardList.currentItem?.url == url {
                    self.pendingActionURL = nil
                    if previous != url {
                        self.displayed = .rendered(committedURL: url)
                        self.controller?.windowStateDidChange()
                    }
                }
                self.updateWindowTitle()
            },
        ]
    }

    /// Whether this window is currently in full screen or entering full screen.
    var isFullScreen: Bool {
        fullScreenState == .entering || fullScreenState == .active
    }

    /// Whether this window is currently settled in full screen.
    var hasEnteredFullScreen: Bool {
        fullScreenState == .active
    }

    /// The persisted state of this window, or `nil` when the window has no
    /// persistable URL.
    var savedWindow: SavedWindow? {
        guard let url = displayed.url else { return nil }
        return SavedWindow(
            persisting: url,
            frame: windowedFrame,
            fullScreen: isFullScreen,
            pageZoom: webView.pageZoom
        )
    }

    @discardableResult
    func load(_ url: URL) -> WKNavigation? {
        if url.isFileURL,
           (try? url.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) == true {
            showLoadFailure(for: url, message: "Cannot display a folder in WebWindow.")
            return nil
        }
        switch displayed {
        case .uncommitted:
            displayed = .uncommitted(initialURL: url)
        case .errorPage:
            displayed = .errorPage(failedURL: url)
        case .rendered:
            break
        }
        provisionalNavigation = nil
        committedNavigation = nil
        suppressedFailureNavigation = nil
        awaitingErrorPagePolicy = false
        pendingActionURL = url
        provisionalURL = url
        updateWindowTitle()
        controller?.windowStateDidChange()
        if url.isFileURL {
            provisionalNavigation = webView.loadFileURL(url, allowingReadAccessTo: URL(fileURLWithPath: "/"))
        } else {
            provisionalNavigation = webView.load(URLRequest(url: url))
        }
        return provisionalNavigation
    }

    private var reloadTargetURL: URL? {
        pendingActionURL ?? provisionalURL ?? displayed.url
    }

    private var canReloadCurrentDocument: Bool {
        if case .rendered = displayed,
           provisionalNavigation == nil,
           pendingActionURL == nil,
           webView.backForwardList.currentItem != nil {
            return true
        }
        return false
    }

    @objc func reloadPage(_ sender: NSMenuItem?) {
        if canReloadCurrentDocument {
            provisionalNavigation = webView.reload()
        } else if let target = reloadTargetURL {
            load(target)
        }
    }

    @objc func zoomPageIn(_ sender: NSMenuItem?) {
        if let next = Self.zoomLevels.first(where: { $0 > webView.pageZoom }) {
            webView.pageZoom = next
            controller?.windowStateDidChange()
        }
    }

    @objc func zoomPageOut(_ sender: NSMenuItem?) {
        if let previous = Self.zoomLevels.last(where: { $0 < webView.pageZoom }) {
            webView.pageZoom = previous
            controller?.windowStateDidChange()
        }
    }

    @objc func resetPageZoom(_ sender: NSMenuItem?) {
        if webView.pageZoom != 1.0 {
            webView.pageZoom = 1.0
            controller?.windowStateDidChange()
        }
    }

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        switch menuItem.action {
        case #selector(zoomPageIn(_:)):
            return Self.zoomLevels.contains { $0 > webView.pageZoom }
        case #selector(zoomPageOut(_:)):
            return Self.zoomLevels.contains { $0 < webView.pageZoom }
        case #selector(resetPageZoom(_:)):
            return webView.pageZoom != 1.0
        case #selector(reloadPage(_:)):
            return canReloadCurrentDocument || reloadTargetURL != nil
        default:
            return true
        }
    }

    fileprivate func cancelPendingFullScreen() {
        fullScreenState = .windowed
        controller?.windowStateDidChange()
    }

    private var isShowingErrorPage: Bool {
        if case .errorPage = displayed { return true }
        return false
    }

    private func updateWindowTitle() {
        if !isShowingErrorPage,
           let title = webView.title?.trimmingCharacters(in: .whitespacesAndNewlines),
           !title.isEmpty {
            window.title = title
            return
        }
        if let url = reloadTargetURL,
           let scheme = url.scheme?.lowercased(),
           isSupportedWebDocumentScheme(scheme) {
            window.title = url.absoluteString
        } else {
            window.title = applicationName
        }
    }

    private func showLoadFailure(for url: URL?, message: String) {
        provisionalNavigation = nil
        committedNavigation = nil
        suppressedFailureNavigation = nil
        pendingActionURL = nil
        provisionalURL = nil
        displayed = .errorPage(failedURL: url)
        updateWindowTitle()
        controller?.windowStateDidChange()
        let target = escapeHTML(url?.absoluteString ?? "")
        let detail = escapeHTML(message)
        let html = """
        <!doctype html>
        <html><head><meta charset="utf-8"><title>Cannot Open Page</title>
        <style>body{font:14px -apple-system,sans-serif;margin:40px;color:#222}code{word-break:break-all}</style>
        </head><body data-error="true"><h1>Cannot Open Page</h1><p><code>\(target)</code></p><p>\(detail)</p></body></html>
        """
        awaitingErrorPagePolicy = true
        if let nav = webView.loadHTMLString(html, baseURL: nil) {
            errorNavigations.insert(ObjectIdentifier(nav))
        }
    }

    private static let pristineBlankDOMPredicate = """
        !document.doctype && (!document.documentElement || (
            document.documentElement.tagName === 'HTML'
            && document.documentElement.attributes.length === 0
            && Array.from(document.documentElement.childNodes).every(n => n === document.head || n === document.body)
            && (!document.head || (document.head.attributes.length === 0 && document.head.childNodes.length === 0))
            && (!document.body || (document.body.attributes.length === 0 && document.body.childNodes.length === 0))
        ))
        """

    private func evaluateUncommittedDOM(expectPristine: Bool, _ onMatch: @escaping (BrowserWindow) -> Void) {
        let condition = expectPristine ? "!(pristine)" : "pristine"
        let script = "(function() { const pristine = \(Self.pristineBlankDOMPredicate); if (\(condition)) { throw new Error('mismatch'); } })()"
        webView.evaluateJavaScript(script) { [weak self] _, error in
            guard let self, error == nil, case .uncommitted = self.displayed else { return }
            onMatch(self)
        }
    }

    private func clearUncommittedInitialURLIfIdle() {
        guard case .uncommitted(.some) = displayed,
              provisionalNavigation == nil,
              pendingActionURL == nil else {
            return
        }
        displayed = .uncommitted(initialURL: nil)
        updateWindowTitle()
        controller?.windowStateDidChange()
    }

    private func sourceFullScreen(for navigationAction: WKNavigationAction) -> Bool {
        controller?.browserWindow(for: navigationAction.sourceFrame.webView)?.isFullScreen ?? isFullScreen
    }

    // MARK: - WKNavigationDelegate

    func webView(
        _ webView: WKWebView,
        decidePolicyFor navigationAction: WKNavigationAction,
        decisionHandler: @escaping (WKNavigationActionPolicy) -> Void
    ) {
        if let url = navigationAction.request.url, let scheme = url.scheme?.lowercased() {
            if scheme == "javascript" {
                decisionHandler(navigationAction.targetFrame == nil ? .cancel : .allow)
                return
            }
            if !isSupportedWebDocumentScheme(scheme) {
                var closeSynchronously = false
                var inspectPopupDOM = false
                if navigationAction.targetFrame?.isMainFrame == true,
                   navigationAction.navigationType != .linkActivated {
                    suppressedFailureNavigation = provisionalNavigation
                    pendingActionURL = nil
                    provisionalURL = nil
                    if case .uncommitted = displayed {
                        if !createdAsPopup {
                            closeSynchronously = true
                        } else {
                            inspectPopupDOM = true
                        }
                    }
                    if !closeSynchronously {
                        updateWindowTitle()
                        controller?.windowStateDidChange()
                    }
                }
                decisionHandler(.cancel)
                controller?.openExternalURL(url)
                if closeSynchronously {
                    window.close()
                } else if inspectPopupDOM {
                    evaluateUncommittedDOM(expectPristine: true) { window in
                        if window.provisionalNavigation == nil && window.pendingActionURL == nil {
                            window.window.close()
                        }
                    }
                    if case .uncommitted(.some) = displayed {
                        evaluateUncommittedDOM(expectPristine: false) { $0.clearUncommittedInitialURLIfIdle() }
                    }
                }
                return
            }
        }

        if navigationAction.navigationType == .linkActivated {
            let fullScreen = sourceFullScreen(for: navigationAction)
            decisionHandler(.cancel)
            if let url = navigationAction.request.url {
                _ = controller?.openWindow(url: url, fullScreen: fullScreen)
            }
            return
        }

        if navigationAction.targetFrame?.isMainFrame == true {
            let isErrorAboutBlank = awaitingErrorPagePolicy
                && navigationAction.request.url?.absoluteString.caseInsensitiveCompare("about:blank") == .orderedSame
            awaitingErrorPagePolicy = false
            if !isErrorAboutBlank,
               let url = navigationAction.request.url,
               let scheme = url.scheme?.lowercased(),
               !scheme.isEmpty,
               !isNoOpFragmentAction(to: url, type: navigationAction.navigationType) {
                suppressedFailureNavigation = nil
                pendingActionURL = url
                if case .uncommitted(.some) = displayed {
                    displayed = .uncommitted(initialURL: url)
                }
                updateWindowTitle()
                controller?.windowStateDidChange()
            }
        }
        decisionHandler(.allow)
    }

    private func isNoOpFragmentAction(to url: URL, type: WKNavigationType) -> Bool {
        guard provisionalNavigation == nil, type == .other, url.fragment != nil else {
            return false
        }
        switch displayed {
        case .rendered(let committed):
            return url == committed
        case .uncommitted(nil):
            guard let current = webView.url else { return false }
            return urlWithoutFragment(url) == urlWithoutFragment(current)
        case .uncommitted(.some), .errorPage:
            return false
        }
    }

    func webView(
        _ webView: WKWebView,
        decidePolicyFor navigationResponse: WKNavigationResponse,
        decisionHandler: @escaping (WKNavigationResponsePolicy) -> Void
    ) {
        if !navigationResponse.canShowMIMEType {
            if navigationResponse.isForMainFrame {
                suppressedFailureNavigation = nil
            }
            decisionHandler(.cancel)
            return
        }
        decisionHandler(.allow)
    }

    private func promotePendingActionURL() {
        if let pendingActionURL {
            provisionalURL = pendingActionURL
            self.pendingActionURL = nil
        }
        updateWindowTitle()
        controller?.windowStateDidChange()
    }

    func webView(_ webView: WKWebView, didStartProvisionalNavigation navigation: WKNavigation!) {
        if let navigation, errorNavigations.contains(ObjectIdentifier(navigation)) { return }
        provisionalNavigation = navigation
        promotePendingActionURL()
        if case .uncommitted(nil) = displayed {
            let activeNav = navigation
            evaluateUncommittedDOM(expectPristine: true) { window in
                guard case .uncommitted(nil) = window.displayed,
                      window.provisionalNavigation === activeNav,
                      let target = window.provisionalURL else {
                    return
                }
                window.displayed = .uncommitted(initialURL: target)
                window.updateWindowTitle()
                window.controller?.windowStateDidChange()
            }
        }
    }

    func webView(_ webView: WKWebView, didReceiveServerRedirectForProvisionalNavigation navigation: WKNavigation!) {
        guard navigation === provisionalNavigation else { return }
        promotePendingActionURL()
        if case .uncommitted(.some) = displayed, let redirected = provisionalURL {
            displayed = .uncommitted(initialURL: redirected)
            controller?.windowStateDidChange()
        }
    }

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        if let navigation, errorNavigations.remove(ObjectIdentifier(navigation)) != nil {
            if provisionalNavigation == nil {
                pendingActionURL = nil
                provisionalURL = nil
                updateWindowTitle()
            }
            return
        }
        errorNavigations.removeAll()
        if provisionalNavigation === navigation {
            provisionalNavigation = nil
        }
        committedNavigation = navigation
        suppressedFailureNavigation = nil
        provisionalURL = nil
        pendingActionURL = nil
        if let url = webView.url,
           !url.absoluteString.isEmpty,
           webView.backForwardList.currentItem != nil {
            displayed = .rendered(committedURL: url)
        }
        updateWindowTitle()
        controller?.windowStateDidChange()
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        if committedNavigation === navigation {
            committedNavigation = nil
        }
        completedLoads += 1
        updateWindowTitle()
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: any Error) {
        handleNavigationFailure(navigation, provisional: true, error: error)
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: any Error) {
        handleNavigationFailure(navigation, provisional: false, error: error)
    }

    private func handleNavigationFailure(_ navigation: WKNavigation?, provisional: Bool, error: any Error) {
        if let navigation, errorNavigations.remove(ObjectIdentifier(navigation)) != nil {
            return
        }
        let expected = provisional ? provisionalNavigation : committedNavigation
        guard let navigation, navigation === expected else {
            return
        }
        if provisional {
            provisionalNavigation = nil
            let isSuppressed = suppressedFailureNavigation === navigation
            suppressedFailureNavigation = nil
            if isSuppressed {
                provisionalURL = nil
                if case .uncommitted(.some) = displayed {
                    evaluateUncommittedDOM(expectPristine: false) { $0.clearUncommittedInitialURLIfIdle() }
                }
                return
            }
        } else {
            committedNavigation = nil
        }
        let targetURL = reloadTargetURL ?? webView.url
        do {
            throw error
        } catch URLError.cancelled {
            if provisional && pendingActionURL == nil {
                provisionalURL = nil
                if case .uncommitted(.some) = displayed {
                    evaluateUncommittedDOM(expectPristine: false) { $0.clearUncommittedInitialURLIfIdle() }
                }
                updateWindowTitle()
                controller?.windowStateDidChange()
            }
        } catch {
            showLoadFailure(for: targetURL, message: error.localizedDescription)
        }
    }

    // MARK: - WKUIDelegate

    func webView(
        _ webView: WKWebView,
        createWebViewWith configuration: WKWebViewConfiguration,
        for navigationAction: WKNavigationAction,
        windowFeatures: WKWindowFeatures
    ) -> WKWebView? {
        if let url = navigationAction.request.url,
           let scheme = url.scheme?.lowercased(),
           !scheme.isEmpty,
           !isSupportedWebDocumentScheme(scheme) {
            if scheme != "javascript" {
                controller?.openExternalURL(url)
            }
            return nil
        }
        let popupURL: URL?
        if let candidate = navigationAction.request.url, !candidate.absoluteString.isEmpty {
            popupURL = candidate
        } else {
            popupURL = nil
        }
        let child = controller?.makeWindow(
            configuration: configuration,
            fullScreen: sourceFullScreen(for: navigationAction),
            initialURL: popupURL,
            createdAsPopup: true
        )
        return child?.webView
    }

    func webViewDidClose(_ webView: WKWebView) {
        window.close()
    }

    // MARK: - NSWindowDelegate

    func windowDidMove(_ notification: Notification) {
        recordWindowedFrameIfNeeded()
    }

    func windowDidResize(_ notification: Notification) {
        recordWindowedFrameIfNeeded()
    }

    func windowDidBecomeKey(_ notification: Notification) {
        controller?.windowDidBecomeActive(self)
    }

    private func recordWindowedFrameIfNeeded() {
        guard fullScreenState == .windowed else { return }
        if windowedFrame != window.frame {
            windowedFrame = window.frame
            controller?.windowStateDidChange()
        }
    }

    func windowWillEnterFullScreen(_ notification: Notification) {
        fullScreenState = .entering
        controller?.windowDidBeginFullScreenTransition(self)
    }

    func windowDidEnterFullScreen(_ notification: Notification) {
        fullScreenState = .active
        controller?.windowDidFinishFullScreenTransition(self)
    }

    func windowDidFailToEnterFullScreen(_ window: NSWindow) {
        fullScreenState = .windowed
        windowedFrame = self.window.frame
        controller?.windowDidFinishFullScreenTransition(self)
    }

    func windowWillExitFullScreen(_ notification: Notification) {
        fullScreenState = .exiting
        controller?.windowDidBeginFullScreenTransition(self)
    }

    func windowDidExitFullScreen(_ notification: Notification) {
        fullScreenState = .windowed
        windowedFrame = window.frame
        controller?.windowDidFinishFullScreenTransition(self)
    }

    func windowDidFailToExitFullScreen(_ window: NSWindow) {
        fullScreenState = .active
        controller?.windowDidFinishFullScreenTransition(self)
    }

    func windowWillClose(_ notification: Notification) {
        window.delegate = nil
        observations.removeAll()
        webView.navigationDelegate = nil
        webView.uiDelegate = nil
        webView.stopLoading()
        controller?.windowDidClose(self)
    }
}

/// Owns the open browser windows, the Command-O URL dialog, session persistence,
/// and the queue of full-screen Space transitions.
final class BrowserController: NSObject {
    private(set) var windows: [BrowserWindow] = []
    let dialog: OpenURLDialog
    private let websiteDataStore: WKWebsiteDataStore
    private let driver: WindowDriver
    private var sessionStore: SessionStore?
    private var lastPersistedWindows: [SavedWindow]?
    private var cascadePoint: NSPoint = .zero
    private var activeTransitions = Set<ObjectIdentifier>()
    private var pendingFullScreenWindows: [BrowserWindow] = []
    private var restoringFullScreenWindows = Set<ObjectIdentifier>()
    private var restoringSessionLoop = false
    private var showingStartupDialog = false
    private var restoredSession = false

    init(
        websiteDataStore: WKWebsiteDataStore = .default(),
        driver: WindowDriver = .live,
        sessionStore: SessionStore? = nil
    ) {
        NSWindow.allowsAutomaticWindowTabbing = false
        self.websiteDataStore = websiteDataStore
        self.driver = driver
        self.sessionStore = sessionStore
        self.dialog = OpenURLDialog(presentWindow: driver.presentWindow)
        super.init()
        dialog.onOpen = { [weak self] url in
            self?.showingStartupDialog = false
            _ = self?.openWindow(url: url, fullScreen: false)
        }
        dialog.onCancel = { [weak self] in
            self?.showingStartupDialog = false
        }
    }

    var currentSavedWindows: [SavedWindow] {
        windows.compactMap(\.savedWindow)
    }

    /// Restores any windows saved from the previous run, once per controller
    /// lifetime.
    func restoreSavedSession(visibleFrames: [NSRect] = NSScreen.screens.map(\.visibleFrame)) {
        guard !restoredSession else { return }
        restoredSession = true
        guard let store = sessionStore else { return }
        let entries = store.load()
        lastPersistedWindows = entries
        guard !entries.isEmpty else { return }
        restoringSessionLoop = true
        for entry in entries {
            let frame = clampRestoredFrame(entry.frame, visibleFrames: visibleFrames)
            _ = openWindow(
                url: entry.url,
                fullScreen: entry.fullScreen,
                restoredFrame: frame,
                pageZoom: entry.pageZoom
            )
        }
        restoringSessionLoop = false
        windowStateDidChange()
    }

    /// Disconnects the session store from subsequent window close events.
    /// Flushes queued window state updates to disk.
    func prepareForTermination() {
        guard let store = sessionStore else { return }
        sessionStore = nil
        store.flush()
    }

    @objc func showOpenURLDialog() {
        showingStartupDialog = false
        dialog.show()
    }

    fileprivate func showStartupDialog() {
        showingStartupDialog = true
        dialog.show()
    }

    fileprivate var isShowingUntouchedStartupDialog: Bool {
        showingStartupDialog && dialog.urlField.stringValue.isEmpty
    }

    fileprivate func dismissUntouchedStartupDialogIfNeeded() {
        if isShowingUntouchedStartupDialog && !windows.isEmpty {
            showingStartupDialog = false
            dialog.cancel()
        }
    }

    @discardableResult
    func openWindow(
        url: URL,
        fullScreen: Bool = false,
        restoredFrame: NSRect? = nil,
        pageZoom: CGFloat = 1.0
    ) -> BrowserWindow {
        let configuration = WKWebViewConfiguration()
        configuration.websiteDataStore = websiteDataStore
        let browserWindow = makeWindow(
            configuration: configuration,
            fullScreen: fullScreen,
            restoredFrame: restoredFrame,
            pageZoom: pageZoom
        )
        browserWindow.load(url)
        return browserWindow
    }

    func browserWindow(for webView: WKWebView?) -> BrowserWindow? {
        windows.first { $0.webView === webView }
    }

    fileprivate func openExternalURL(_ url: URL) {
        driver.openExternalURL(url)
    }

    fileprivate func windowStateDidChange() {
        guard !restoringSessionLoop, let sessionStore else { return }
        let current = currentSavedWindows
        guard current != lastPersistedWindows else { return }
        lastPersistedWindows = current
        sessionStore.save(current)
    }

    fileprivate func windowDidBecomeActive(_ browserWindow: BrowserWindow) {
        guard !restoringSessionLoop,
              restoringFullScreenWindows.isEmpty,
              activeTransitions.isEmpty,
              pendingFullScreenWindows.isEmpty,
              windows.last !== browserWindow,
              let index = windows.firstIndex(where: { $0 === browserWindow }) else {
            return
        }
        windows.remove(at: index)
        windows.append(browserWindow)
        windowStateDidChange()
    }

    fileprivate func makeWindow(
        configuration: WKWebViewConfiguration,
        fullScreen: Bool,
        restoredFrame: NSRect? = nil,
        pageZoom: CGFloat = 1.0,
        initialURL: URL? = nil,
        createdAsPopup: Bool = false
    ) -> BrowserWindow {
        let isFirstWindow = windows.isEmpty
        let browserWindow = BrowserWindow(
            configuration: configuration,
            contentRect: defaultWindowRect(),
            fullScreen: fullScreen,
            pageZoom: pageZoom,
            initialURL: initialURL,
            createdAsPopup: createdAsPopup,
            controller: self
        ) { [self] window in
            if let restoredFrame {
                window.setFrame(restoredFrame, display: false)
                cascadePoint = window.cascadeTopLeft(from: .zero)
            } else {
                if isFirstWindow {
                    window.center()
                    cascadePoint = .zero
                }
                cascadePoint = window.cascadeTopLeft(from: cascadePoint)
            }
        }
        windows.append(browserWindow)
        if fullScreen {
            if restoringSessionLoop {
                restoringFullScreenWindows.insert(ObjectIdentifier(browserWindow))
            }
            pendingFullScreenWindows.append(browserWindow)
            advanceFullScreenQueue()
        } else {
            driver.presentWindow(browserWindow.window)
        }
        return browserWindow
    }

    private func defaultWindowRect() -> NSRect {
        let screen = NSScreen.main?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1280, height: 800)
        let width = min(1024, max(480, screen.width * 0.8))
        let height = min(768, max(360, screen.height * 0.8))
        return NSRect(x: 0, y: 0, width: width, height: height)
    }

    fileprivate func windowDidBeginFullScreenTransition(_ browserWindow: BrowserWindow) {
        guard windows.contains(where: { $0 === browserWindow }) else { return }
        pendingFullScreenWindows.removeAll { $0 === browserWindow }
        windowDidBecomeActive(browserWindow)
        activeTransitions.insert(ObjectIdentifier(browserWindow))
        windowStateDidChange()
    }

    fileprivate func windowDidFinishFullScreenTransition(_ browserWindow: BrowserWindow) {
        let id = ObjectIdentifier(browserWindow)
        activeTransitions.remove(id)
        let wasRestoring = restoringFullScreenWindows.remove(id) != nil
        windowStateDidChange()
        advanceFullScreenQueue()
        if wasRestoring,
           restoringFullScreenWindows.isEmpty,
           let front = windows.last,
           !front.isFullScreen {
            driver.presentWindow(front.window)
        }
    }

    fileprivate func windowDidClose(_ browserWindow: BrowserWindow) {
        windows.removeAll { $0 === browserWindow }
        pendingFullScreenWindows.removeAll { $0 === browserWindow }
        windowDidFinishFullScreenTransition(browserWindow)
    }

    private func advanceFullScreenQueue() {
        while activeTransitions.isEmpty, let next = pendingFullScreenWindows.first {
            let id = ObjectIdentifier(next)
            driver.presentWindow(next.window)
            pendingFullScreenWindows.removeAll { $0 === next }
            driver.toggleFullScreen(next.window)
            if !activeTransitions.contains(id) && !next.hasEnteredFullScreen {
                restoringFullScreenWindows.remove(id)
                next.cancelPendingFullScreen()
            }
        }
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    let controller: BrowserController
    private let initialURLs: [URL]
    private let instanceGuard: SingleInstanceGuard?
    private let activateApplication: () -> Void

    init(
        controller: BrowserController,
        initialURLs: [URL],
        instanceGuard: SingleInstanceGuard? = nil,
        activateApplication: @escaping () -> Void = { NSApp.activate() }
    ) {
        self.controller = controller
        self.initialURLs = initialURLs
        self.instanceGuard = instanceGuard
        self.activateApplication = activateApplication
        super.init()
    }

    func openIncomingURLs(_ urls: [URL]) {
        controller.restoreSavedSession()
        if urls.isEmpty {
            if controller.windows.isEmpty {
                if controller.isShowingUntouchedStartupDialog {
                    controller.dialog.show()
                } else {
                    controller.showOpenURLDialog()
                }
            }
            return
        }
        for url in urls {
            guard let scheme = url.scheme?.lowercased(), !scheme.isEmpty else { continue }
            if !isSupportedWebDocumentScheme(scheme) {
                if scheme != "javascript" {
                    controller.openExternalURL(url)
                }
                continue
            }
            _ = controller.openWindow(url: url, fullScreen: false)
        }
        controller.dismissUntouchedStartupDialogIfNeeded()
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        openIncomingURLs(urls)
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        controller.restoreSavedSession()
        for url in initialURLs {
            _ = controller.openWindow(url: url, fullScreen: false)
        }
        if controller.windows.isEmpty {
            controller.showStartupDialog()
        }
        instanceGuard?.setHandler { [weak self] urls in
            guard let self else { return }
            self.activateApplication()
            self.openIncomingURLs(urls)
        }
    }

    private func shutDown() {
        instanceGuard?.close()
        controller.prepareForTermination()
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        shutDown()
        return .terminateNow
    }

    func applicationWillTerminate(_ notification: Notification) {
        shutDown()
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        guard controller.windows.isEmpty else { return true }
        controller.showOpenURLDialog()
        return false
    }
}

private func urlWithoutFragment(_ url: URL) -> String {
    let text = url.absoluteString
    guard let hash = text.firstIndex(of: "#") else { return text }
    return String(text[..<hash])
}

private func escapeHTML(_ text: String) -> String {
    var escaped = ""
    escaped.reserveCapacity(text.count)
    for character in text {
        switch character {
        case "&": escaped += "&amp;"
        case "<": escaped += "&lt;"
        case ">": escaped += "&gt;"
        case "\"": escaped += "&quot;"
        default: escaped.append(character)
        }
    }
    return escaped
}
