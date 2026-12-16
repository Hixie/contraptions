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
final class BrowserWindow: NSObject, NSWindowDelegate, WKNavigationDelegate, WKUIDelegate {
    enum FullScreenState {
        case windowed
        case entering
        case active
        case exiting
    }

    let window: NSWindow
    let webView: WKWebView
    private weak var controller: BrowserController?

    fileprivate private(set) var fullScreenState: FullScreenState
    private(set) var completedLoads = 0
    private var hasCommittedDocument = false
    private var provisionalLoadInProgress = false
    private var suppressNextNavigationFailure = false
    private var showingErrorPage = false
    private var loadingErrorHTML = false
    private var requestedURL: URL?
    private var observations: [NSKeyValueObservation] = []

    init(
        configuration: WKWebViewConfiguration,
        contentRect: NSRect,
        fullScreen: Bool,
        controller: BrowserController
    ) {
        self.fullScreenState = fullScreen ? .entering : .windowed
        self.controller = controller

        configuration.preferences.isElementFullscreenEnabled = true
        let webView = WKWebView(frame: NSRect(origin: .zero, size: contentRect.size), configuration: configuration)
        webView.autoresizingMask = [.width, .height]

        let window = NSWindow(
            contentRect: contentRect,
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.collectionBehavior = [.fullScreenPrimary]
        window.tabbingMode = .disallowed
        window.isReleasedWhenClosed = false
        window.title = applicationName
        window.contentView = webView
        window.initialFirstResponder = webView

        self.window = window
        self.webView = webView
        super.init()

        window.delegate = self
        webView.navigationDelegate = self
        webView.uiDelegate = self

        observations = [
            webView.observe(\.title, options: [.new]) { [weak self] _, _ in
                self?.updateWindowTitle()
            },
            webView.observe(\.url, options: [.new]) { [weak self] _, _ in
                self?.updateWindowTitle()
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

    func load(_ url: URL) {
        provisionalLoadInProgress = false
        suppressNextNavigationFailure = false
        showingErrorPage = false
        loadingErrorHTML = false
        requestedURL = url
        updateWindowTitle()
        if url.isFileURL {
            if (try? url.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) == true {
                showLoadFailure(for: url, message: "Cannot display a folder in WebWindow.")
                return
            }
            webView.loadFileURL(url, allowingReadAccessTo: URL(fileURLWithPath: "/"))
        } else {
            webView.load(URLRequest(url: url))
        }
    }

    @objc func reloadPage(_ sender: NSMenuItem?) {
        if !showingErrorPage, webView.url != nil {
            webView.reload()
        } else if let requestedURL {
            load(requestedURL)
        }
    }

    fileprivate func cancelPendingFullScreen() {
        fullScreenState = .windowed
    }

    private func updateWindowTitle() {
        if showingErrorPage {
            if let requestedText = requestedURL?.absoluteString, !requestedText.isEmpty {
                window.title = requestedText
            } else {
                window.title = applicationName
            }
            return
        }
        let requestedScheme = requestedURL?.scheme?.lowercased()
        if let title = webView.title?.trimmingCharacters(in: .whitespacesAndNewlines), !title.isEmpty {
            window.title = title
        } else if let urlText = webView.url?.absoluteString,
                  !urlText.isEmpty,
                  urlText.lowercased() != "about:blank" || requestedScheme == "about" {
            window.title = urlText
        } else if let requestedText = requestedURL?.absoluteString, !requestedText.isEmpty {
            window.title = requestedText
        } else {
            window.title = applicationName
        }
    }

    private func showLoadFailure(for url: URL?, message: String) {
        showingErrorPage = true
        loadingErrorHTML = true
        updateWindowTitle()
        let target = escapeHTML(url?.absoluteString ?? "")
        let detail = escapeHTML(message)
        let html = """
        <!doctype html>
        <html><head><meta charset="utf-8"><title>Cannot Open Page</title>
        <style>body{font:14px -apple-system,sans-serif;margin:40px;color:#222}code{word-break:break-all}</style>
        </head><body data-error="true"><h1>Cannot Open Page</h1><p><code>\(target)</code></p><p>\(detail)</p></body></html>
        """
        webView.loadHTMLString(html, baseURL: nil)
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
                let isMainFrame = navigationAction.targetFrame?.isMainFrame == true
                let isUntouchedBlankPopup = webView.url == nil || webView.url?.absoluteString.lowercased() == "about:blank"
                let closeTransientWindow = isMainFrame
                    && navigationAction.navigationType != .linkActivated
                    && !hasCommittedDocument
                    && (provisionalLoadInProgress || isUntouchedBlankPopup)
                if !closeTransientWindow && isMainFrame && navigationAction.navigationType != .linkActivated {
                    if provisionalLoadInProgress {
                        suppressNextNavigationFailure = true
                    }
                    if hasCommittedDocument,
                       let committed = webView.url,
                       committed.scheme?.lowercased() != "about" {
                        requestedURL = committed
                        updateWindowTitle()
                    }
                }
                decisionHandler(.cancel)
                controller?.openExternalURL(url)
                if closeTransientWindow {
                    window.close()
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
            if loadingErrorHTML {
                loadingErrorHTML = false
            } else if let url = navigationAction.request.url,
                      let scheme = url.scheme?.lowercased(),
                      !scheme.isEmpty,
                      url.absoluteString.lowercased() != "about:blank" || requestedURL?.scheme?.lowercased() == "about" {
                showingErrorPage = false
                requestedURL = url
                updateWindowTitle()
            }
        }
        decisionHandler(.allow)
    }

    func webView(
        _ webView: WKWebView,
        decidePolicyFor navigationResponse: WKNavigationResponse,
        decisionHandler: @escaping (WKNavigationResponsePolicy) -> Void
    ) {
        decisionHandler(navigationResponse.canShowMIMEType ? .allow : .cancel)
    }

    func webView(_ webView: WKWebView, didStartProvisionalNavigation navigation: WKNavigation!) {
        provisionalLoadInProgress = true
    }

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        provisionalLoadInProgress = false
        suppressNextNavigationFailure = false
        if !showingErrorPage,
           webView.url?.absoluteString.lowercased() != "about:blank" || requestedURL?.scheme?.lowercased() == "about" {
            hasCommittedDocument = true
        }
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        provisionalLoadInProgress = false
        suppressNextNavigationFailure = false
        completedLoads += 1
        updateWindowTitle()
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: any Error) {
        provisionalLoadInProgress = false
        handleNavigationFailure(error)
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: any Error) {
        provisionalLoadInProgress = false
        handleNavigationFailure(error)
    }

    private func handleNavigationFailure(_ error: any Error) {
        if suppressNextNavigationFailure {
            suppressNextNavigationFailure = false
            return
        }
        do {
            throw error
        } catch URLError.cancelled {
            return
        } catch {
            showLoadFailure(for: requestedURL ?? webView.url, message: error.localizedDescription)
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
        let child = controller?.makeWindow(
            configuration: configuration,
            fullScreen: sourceFullScreen(for: navigationAction)
        )
        return child?.webView
    }

    func webViewDidClose(_ webView: WKWebView) {
        window.close()
    }

    // MARK: - NSWindowDelegate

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
        controller?.windowDidFinishFullScreenTransition(self)
    }

    func windowWillExitFullScreen(_ notification: Notification) {
        fullScreenState = .exiting
        controller?.windowDidBeginFullScreenTransition(self)
    }

    func windowDidExitFullScreen(_ notification: Notification) {
        fullScreenState = .windowed
        controller?.windowDidFinishFullScreenTransition(self)
    }

    func windowDidFailToExitFullScreen(_ window: NSWindow) {
        fullScreenState = .active
        controller?.windowDidFinishFullScreenTransition(self)
    }

    func windowWillClose(_ notification: Notification) {
        observations.removeAll()
        webView.navigationDelegate = nil
        webView.uiDelegate = nil
        webView.stopLoading()
        controller?.windowDidClose(self)
    }
}

/// Owns the open browser windows, the Command-O URL dialog, and the queue of
/// full-screen Space transitions.
final class BrowserController: NSObject {
    private(set) var windows: [BrowserWindow] = []
    let dialog: OpenURLDialog
    private let websiteDataStore: WKWebsiteDataStore
    private let driver: WindowDriver
    private var cascadePoint: NSPoint = .zero
    private var activeTransitions = Set<ObjectIdentifier>()
    private var pendingFullScreenWindows: [BrowserWindow] = []
    private var showingStartupDialog = false

    init(websiteDataStore: WKWebsiteDataStore = .default(), driver: WindowDriver = .live) {
        NSWindow.allowsAutomaticWindowTabbing = false
        self.websiteDataStore = websiteDataStore
        self.driver = driver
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

    @objc func showOpenURLDialog() {
        showingStartupDialog = false
        dialog.show()
    }

    fileprivate func showStartupDialog() {
        showingStartupDialog = true
        dialog.show()
    }

    fileprivate func dismissUntouchedStartupDialogIfNeeded() {
        if showingStartupDialog && !windows.isEmpty && dialog.urlField.stringValue.isEmpty {
            showingStartupDialog = false
            dialog.cancel()
        }
    }

    @discardableResult
    func openWindow(url: URL, fullScreen: Bool = false) -> BrowserWindow {
        let configuration = WKWebViewConfiguration()
        configuration.websiteDataStore = websiteDataStore
        let browserWindow = makeWindow(configuration: configuration, fullScreen: fullScreen)
        browserWindow.load(url)
        return browserWindow
    }

    func browserWindow(for webView: WKWebView?) -> BrowserWindow? {
        windows.first { $0.webView === webView }
    }

    fileprivate func openExternalURL(_ url: URL) {
        driver.openExternalURL(url)
    }

    fileprivate func makeWindow(configuration: WKWebViewConfiguration, fullScreen: Bool) -> BrowserWindow {
        let browserWindow = BrowserWindow(
            configuration: configuration,
            contentRect: defaultWindowRect(),
            fullScreen: fullScreen,
            controller: self
        )
        if windows.isEmpty {
            browserWindow.window.center()
            cascadePoint = .zero
        }
        cascadePoint = browserWindow.window.cascadeTopLeft(from: cascadePoint)
        windows.append(browserWindow)
        if fullScreen {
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
        activeTransitions.insert(ObjectIdentifier(browserWindow))
    }

    fileprivate func windowDidFinishFullScreenTransition(_ browserWindow: BrowserWindow) {
        activeTransitions.remove(ObjectIdentifier(browserWindow))
        advanceFullScreenQueue()
    }

    fileprivate func windowDidClose(_ browserWindow: BrowserWindow) {
        windows.removeAll { $0 === browserWindow }
        pendingFullScreenWindows.removeAll { $0 === browserWindow }
        windowDidFinishFullScreenTransition(browserWindow)
    }

    private func advanceFullScreenQueue() {
        while activeTransitions.isEmpty && !pendingFullScreenWindows.isEmpty {
            let next = pendingFullScreenWindows.removeFirst()
            guard next.fullScreenState == .entering else { continue }
            driver.presentWindow(next.window)
            let id = ObjectIdentifier(next)
            driver.toggleFullScreen(next.window)
            if !activeTransitions.contains(id) && !next.hasEnteredFullScreen {
                next.cancelPendingFullScreen()
            }
        }
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    let controller: BrowserController
    private let initialURLs: [URL]

    init(controller: BrowserController, initialURLs: [URL]) {
        self.controller = controller
        self.initialURLs = initialURLs
        super.init()
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        for url in urls {
            if let scheme = url.scheme?.lowercased(), !isSupportedWebDocumentScheme(scheme) {
                if scheme != "javascript" {
                    controller.openExternalURL(url)
                }
                continue
            }
            _ = controller.openWindow(url: url, fullScreen: false)
        }
        controller.dismissUntouchedStartupDialogIfNeeded()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        for url in initialURLs {
            _ = controller.openWindow(url: url, fullScreen: false)
        }
        if controller.windows.isEmpty {
            controller.showStartupDialog()
        }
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
