import AppKit
import Darwin
import WebKit

// Tests for the webwindow library files and built application binary. Run them
// with `make test`. The test runner stays out of the Dock and menu bar, and
// keeps its windows transparent and ignored by the mouse.

signal(SIGPIPE, SIG_IGN)
let app = NSApplication.shared
app.setActivationPolicy(.prohibited)

var failures = 0

func expect(_ condition: Bool, _ message: String, line: Int = #line) {
    if !condition {
        print("FAIL (line \(line)): \(message)")
        failures += 1
    }
}

var runningMainLoop = false

/// Runs the main run loop until `done` returns true, checking whenever the loop
/// finishes handling a batch of events and is about to wait.
func runMainLoop(until done: @escaping () -> Bool) {
    precondition(!runningMainLoop, "runMainLoop must not be nested")
    runningMainLoop = true
    defer { runningMainLoop = false }
    let observer = CFRunLoopObserverCreateWithHandler(
        nil,
        CFRunLoopActivity.beforeWaiting.rawValue,
        true,
        0
    ) { _, _ in
        if done() {
            CFRunLoopStop(CFRunLoopGetMain())
        }
    }
    CFRunLoopAddObserver(CFRunLoopGetMain(), observer, .defaultMode)
    while !done() {
        CFRunLoopRun()
    }
    CFRunLoopRemoveObserver(CFRunLoopGetMain(), observer, .defaultMode)
}

/// Evaluates JavaScript in `webView` and returns the stringified result once
/// the call completes.
@discardableResult
func evaluateJS(_ script: String, in webView: WKWebView) -> String? {
    var finished = false
    var output: String?
    webView.evaluateJavaScript(script) { value, error in
        if let error {
            output = "ERROR: \(error)"
        } else if let value {
            output = "\(value)"
        }
        finished = true
    }
    runMainLoop { finished }
    return output
}

/// Runs an asynchronous JavaScript function body in `webView` and waits for its
/// returned Promise to settle.
@discardableResult
func callAsyncJS(_ body: String, in webView: WKWebView) -> String? {
    var finished = false
    var output: String?
    webView.callAsyncJavaScript(body, arguments: [:], in: nil, in: .page) { result in
        switch result {
        case .success(let value):
            output = "\(value)"
        case .failure(let error):
            output = "ERROR: \(error)"
        }
        finished = true
    }
    runMainLoop { finished }
    return output
}

/// Local HTTP server bound to `127.0.0.1` on an ephemeral port.
final class LoopbackServer {
    let port: UInt16
    private let listenFD: Int32
    private let queue = DispatchQueue(label: "webwindow.tests.http")
    private let source: DispatchSourceRead
    private let routes: (String) -> (status: String, headers: [(String, String)], body: String)
    private let heldLock = NSLock()
    private var heldClients: [Int32] = []

    init(routes: @escaping (String) -> (status: String, headers: [(String, String)], body: String)) {
        self.routes = routes
        let fd = Darwin.socket(AF_INET, SOCK_STREAM, 0)
        precondition(fd >= 0, "socket failed")
        var reuse: Int32 = 1
        _ = setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &reuse, socklen_t(MemoryLayout<Int32>.size))

        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = 0
        addr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))

        let bound = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.bind(fd, sockPtr, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        precondition(bound == 0, "bind failed")
        precondition(Darwin.listen(fd, 32) == 0, "listen failed")

        var assigned = sockaddr_in()
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        _ = withUnsafeMutablePointer(to: &assigned) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.getsockname(fd, sockPtr, &length)
            }
        }
        self.port = UInt16(bigEndian: assigned.sin_port)
        self.listenFD = fd

        let flags = fcntl(fd, F_GETFL, 0)
        _ = fcntl(fd, F_SETFL, flags | O_NONBLOCK)

        let source = DispatchSource.makeReadSource(fileDescriptor: fd, queue: queue)
        self.source = source
        source.setEventHandler { [weak self] in
            self?.acceptPending()
        }
        source.setCancelHandler {
            Darwin.close(fd)
        }
        source.resume()
    }

    func url(_ path: String) -> URL {
        URL(string: "http://127.0.0.1:\(port)\(path)")!
    }

    func stop() {
        closeHeldClients()
        source.cancel()
    }

    var heldClientCount: Int {
        heldLock.withLock { heldClients.count }
    }

    func resetHeldClients() {
        let fds = heldLock.withLock {
            let current = heldClients
            heldClients.removeAll()
            return current
        }
        for fd in fds {
            var lingerOpt = Darwin.linger(l_onoff: 1, l_linger: 0)
            _ = setsockopt(fd, SOL_SOCKET, SO_LINGER, &lingerOpt, socklen_t(MemoryLayout<Darwin.linger>.size))
            Darwin.close(fd)
        }
    }

    func closeHeldClients() {
        let fds = heldLock.withLock {
            let current = heldClients
            heldClients.removeAll()
            return current
        }
        for fd in fds {
            Darwin.close(fd)
        }
    }

    private func acceptPending() {
        while true {
            var clientAddr = sockaddr_in()
            var clientLen = socklen_t(MemoryLayout<sockaddr_in>.size)
            let client = withUnsafeMutablePointer(to: &clientAddr) { ptr in
                ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                    Darwin.accept(listenFD, sockPtr, &clientLen)
                }
            }
            if client < 0 { break }
            // Accepted sockets inherit O_NONBLOCK from the listening socket on
            // macOS; clear O_NONBLOCK for the synchronous worker read.
            let clientFlags = fcntl(client, F_GETFL, 0)
            _ = fcntl(client, F_SETFL, clientFlags & ~O_NONBLOCK)
            var noSigPipe: Int32 = 1
            _ = setsockopt(client, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, socklen_t(MemoryLayout<Int32>.size))
            DispatchQueue.global().async { [weak self, routes] in
                Self.handleClient(client, owner: self, routes: routes)
            }
        }
    }

    private static func handleClient(
        _ fd: Int32,
        owner: LoopbackServer?,
        routes: (String) -> (status: String, headers: [(String, String)], body: String)
    ) {
        var buffer = [UInt8](repeating: 0, count: 8192)
        var collected = Data()
        while collected.range(of: Data("\r\n\r\n".utf8)) == nil && collected.count < 16384 {
            let count = Darwin.read(fd, &buffer, buffer.count)
            if count < 0 && errno == EINTR { continue }
            if count <= 0 { break }
            collected.append(buffer, count: count)
        }
        let requestText = String(decoding: collected, as: UTF8.self)
        let firstLine = requestText.split(separator: "\r\n", maxSplits: 1).first ?? ""
        let parts = firstLine.split(separator: " ")
        let path = parts.count >= 2 ? String(parts[1]) : "/"
        if path == "/hold", let owner {
            owner.heldLock.withLock { owner.heldClients.append(fd) }
            DispatchQueue.main.async {}
            return
        }
        if path == "/drop-body", let owner {
            let prefix = Data((
                "HTTP/1.1 200 OK\r\n" +
                "Content-Type: text/html; charset=utf-8\r\n" +
                "Content-Length: 1048576\r\n\r\n" +
                "<!doctype html><html><head><title>Partial Stream</title></head><body>" +
                String(repeating: "x", count: 8192)
            ).utf8)
            prefix.withUnsafeBytes { raw in
                if let base = raw.baseAddress {
                    _ = Darwin.write(fd, base, raw.count)
                }
            }
            owner.heldLock.withLock { owner.heldClients.append(fd) }
            DispatchQueue.main.async {}
            return
        }

        let reply = routes(path)
        let bodyBytes = Data(reply.body.utf8)
        var headerText = "HTTP/1.1 \(reply.status)\r\n"
        headerText += "Content-Length: \(bodyBytes.count)\r\n"
        headerText += "Connection: close\r\n"
        for (name, value) in reply.headers {
            headerText += "\(name): \(value)\r\n"
        }
        headerText += "\r\n"

        var payload = Data(headerText.utf8)
        payload.append(bodyBytes)
        payload.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return }
            var sent = 0
            while sent < raw.count {
                let wrote = Darwin.write(fd, base.advanced(by: sent), raw.count - sent)
                if wrote <= 0 { break }
                sent += wrote
            }
        }
        Darwin.close(fd)
    }
}

/// Off-screen harness that tracks window presentations, full-screen transitions,
/// and external URL opens.
final class TestHarness {
    var autoCompleteFullScreen = true
    var simulateKeyOnPresent = false
    var onToggleFullScreen: ((NSWindow) -> Void)?
    var ignoredFullScreenWindows = Set<ObjectIdentifier>()
    private let sessionStore: SessionStore?
    private(set) var presentedWindows: [NSWindow] = []
    private(set) var fullScreenRequests: [NSWindow] = []
    private(set) var inFlightFullScreen: [NSWindow] = []
    private(set) var activeFullScreen = Set<ObjectIdentifier>()
    private(set) var externalURLs: [URL] = []

    init(sessionStore: SessionStore? = nil) {
        self.sessionStore = sessionStore
    }

    lazy var controller = BrowserController(
        websiteDataStore: .nonPersistent(),
        driver: WindowDriver(
            presentWindow: { [weak self] window in
                window.alphaValue = 0
                window.ignoresMouseEvents = true
                window.orderFrontRegardless()
                self?.presentedWindows.append(window)
                if self?.simulateKeyOnPresent == true {
                    window.delegate?.windowDidBecomeKey?(
                        Notification(name: NSWindow.didBecomeKeyNotification, object: window)
                    )
                }
            },
            toggleFullScreen: { [weak self] window in
                self?.handleToggleFullScreen(window)
            },
            openExternalURL: { [weak self] url in
                self?.externalURLs.append(url)
            }
        ),
        sessionStore: sessionStore
    )

    private func handleToggleFullScreen(_ window: NSWindow) {
        fullScreenRequests.append(window)
        let id = ObjectIdentifier(window)
        if ignoredFullScreenWindows.contains(id) {
            return
        }
        if activeFullScreen.contains(id) {
            window.delegate?.windowWillExitFullScreen?(
                Notification(name: NSWindow.willExitFullScreenNotification, object: window)
            )
            if autoCompleteFullScreen {
                completeExitFullScreen(window)
            } else {
                inFlightFullScreen.append(window)
            }
        } else {
            window.delegate?.windowWillEnterFullScreen?(
                Notification(name: NSWindow.willEnterFullScreenNotification, object: window)
            )
            onToggleFullScreen?(window)
            if autoCompleteFullScreen {
                completeEnterFullScreen(window)
            } else {
                inFlightFullScreen.append(window)
            }
        }
    }

    func completeEnterFullScreen(_ window: NSWindow) {
        inFlightFullScreen.removeAll { $0 === window }
        activeFullScreen.insert(ObjectIdentifier(window))
        window.delegate?.windowDidEnterFullScreen?(
            Notification(name: NSWindow.didEnterFullScreenNotification, object: window)
        )
    }

    func failEnterFullScreen(_ window: NSWindow) {
        inFlightFullScreen.removeAll { $0 === window }
        activeFullScreen.remove(ObjectIdentifier(window))
        window.delegate?.windowDidFailToEnterFullScreen?(window)
    }

    func completeExitFullScreen(_ window: NSWindow) {
        inFlightFullScreen.removeAll { $0 === window }
        activeFullScreen.remove(ObjectIdentifier(window))
        window.delegate?.windowDidExitFullScreen?(
            Notification(name: NSWindow.didExitFullScreenNotification, object: window)
        )
    }

    func failExitFullScreen(_ window: NSWindow) {
        inFlightFullScreen.removeAll { $0 === window }
        window.delegate?.windowDidFailToExitFullScreen?(window)
    }

    func enterFullScreen(_ browserWindow: BrowserWindow) {
        handleToggleFullScreen(browserWindow.window)
    }

    func exitFullScreen(_ browserWindow: BrowserWindow) {
        precondition(activeFullScreen.contains(ObjectIdentifier(browserWindow.window)))
        handleToggleFullScreen(browserWindow.window)
    }

    func closeAll() {
        for browserWindow in controller.windows {
            browserWindow.window.close()
        }
        controller.dialog.panel?.close()
    }
}

func waitForLoad(_ browserWindow: BrowserWindow, count: Int = 1, expectedMarker: String, line: Int = #line) {
    runMainLoop { browserWindow.completedLoads >= count }
    let marker = evaluateJS("document.body ? document.body.dataset.page : ''", in: browserWindow.webView)
    expect(marker == expectedMarker, "expected page marker '\(expectedMarker)', got '\(marker ?? "nil")'", line: line)
}

func waitForErrorPage(_ browserWindow: BrowserWindow, count: Int = 1, containing snippet: String, line: Int = #line) {
    runMainLoop { browserWindow.completedLoads >= count }
    let isError = evaluateJS("document.body ? document.body.dataset.error : ''", in: browserWindow.webView)
    let text = evaluateJS("document.body ? document.body.innerText : ''", in: browserWindow.webView) ?? ""
    expect(isError == "true" && text.contains(snippet),
           "expected error page containing '\(snippet)', got '\(text)'", line: line)
}

// MARK: - URL parsing

do {
    expect(parseUserURL("  https://example.com/a?b=1#c \n") == .success(URL(string: "https://example.com/a?b=1#c")!),
           "explicit https URLs keep their scheme, path, query, and fragment")
    expect(parseUserURL("http://example.com:8080/test") == .success(URL(string: "http://example.com:8080/test")!),
           "explicit http URLs keep the http scheme")
    expect(parseUserURL("example.com/docs") == .success(URL(string: "https://example.com/docs")!),
           "bare domain names receive the https scheme")
    expect(parseUserURL("example.com:8443/docs") == .success(URL(string: "https://example.com:8443/docs")!),
           "bare domain names with ports receive the https scheme")
    expect(parseUserURL("example.com/login?next=https://example.com/home")
           == .success(URL(string: "https://example.com/login?next=https://example.com/home")!),
           "bare domain names with :// in query parameters receive the https scheme")
    expect(parseUserURL("https://user:pass@example.com/private")
           == .success(URL(string: "https://user:pass@example.com/private")!),
           "https URLs with userinfo credentials preserve their scheme and authority")
    expect(parseUserURL("devbox:8080/status") == .success(URL(string: "https://devbox:8080/status")!),
           "single-label hostnames with numeric ports parse as host and port")
    expect(parseUserURL("devbox:8080?x=1") == .success(URL(string: "https://devbox:8080?x=1")!),
           "single-label hostnames with port and query parse as host and port")
    expect(parseUserURL("devbox:8080#top") == .success(URL(string: "https://devbox:8080#top")!),
           "single-label hostnames with port and fragment parse as host and port")
    expect(parseUserURL("localhost:8000/app") == .success(URL(string: "http://localhost:8000/app")!),
           "bare localhost with a port receives the http scheme")
    expect(parseUserURL("127.0.0.1:3000") == .success(URL(string: "http://127.0.0.1:3000")!),
           "bare IPv4 loopback receives the http scheme")
    expect(parseUserURL("[::1]:9000/ok") == .success(URL(string: "http://[::1]:9000/ok")!),
           "bare IPv6 loopback receives the http scheme")
    expect(parseUserURL("/tmp/sample.html") == .success(URL(fileURLWithPath: "/tmp/sample.html")),
           "absolute paths become file URLs")
    expect(parseUserURL("./page.html", currentDirectory: "/Users/alice/site")
           == .success(URL(fileURLWithPath: "/Users/alice/site/page.html")),
           "dot-slash relative paths resolve against the current directory")
    expect(parseUserURL("../shared/page.html", currentDirectory: "/Users/alice/site/sub")
           == .success(URL(fileURLWithPath: "/Users/alice/site/shared/page.html")),
           "dot-dot relative paths resolve against the current directory")
    expect(parseUserURL("~/notes/index.html", homeDirectory: "/Users/alice")
           == .success(URL(fileURLWithPath: "/Users/alice/notes/index.html")),
           "tilde paths expand against the given home directory")
    expect(parseUserURL("~/notes/index.html", homeDirectory: "/Users/alice/")
           == .success(URL(fileURLWithPath: "/Users/alice/notes/index.html")),
           "tilde paths handle a trailing slash on the home directory")
    expect(parseUserURL("~", homeDirectory: "/Users/alice") == .success(URL(fileURLWithPath: "/Users/alice")),
           "a lone tilde expands to the home directory")
    let currentUser = NSUserName()
    if let resolvedUserHome = NSHomeDirectoryForUser(currentUser) {
        expect(parseUserURL("~\(currentUser)/doc.html")
               == .success(URL(fileURLWithPath: resolvedUserHome + "/doc.html")),
               "named user tilde paths expand to that user's system home directory")
        expect(parseUserURL("~\(currentUser)")
               == .success(URL(fileURLWithPath: resolvedUserHome)),
               "bare ~username paths expand to that user's home directory")
    }
    expect(parseUserURL("example.com.") == .success(URL(string: "https://example.com.")!),
           "fully qualified domain names ending with a trailing dot succeed")
    expect(parseUserURL("http://[::ffff:127.0.0.1]:8080/ok")
           == .success(URL(string: "http://[::ffff:127.0.0.1]:8080/ok")!),
           "IPv4-mapped IPv6 addresses succeed")
    expect(parseUserURL("https://例え.テスト/path")
           == .success(URL(string: "https://例え.テスト/path")!),
           "internationalized domain names with non-ASCII letters succeed")
    expect(parseUserURL("http://web_app:3000/health")
           == .success(URL(string: "http://web_app:3000/health")!),
           "intranet hostnames containing underscores succeed")
    expect(parseUserURL("http://[fe80::1%25en0]:8080/status")
           == .success(URL(string: "http://[fe80::1%25en0]:8080/status")!),
           "IPv6 link-local addresses with zone identifiers succeed")
    expect(parseUserURL("ABOUT:blank") == .success(URL(string: "ABOUT:blank")!),
           "uppercase ABOUT:blank parses as an about URL")
    expect(parseUserURL("file:/tmp/sample.html") == .success(URL(string: "file:/tmp/sample.html")!),
           "explicit file: URLs with a single slash parse as file URLs")
    expect(parseUserURL("about:blank") == .success(URL(string: "about:blank")!),
           "about:blank parses as an about URL")
    expect(parseUserURL("blob:https://example.com/550e8400-e29b-41d4-a716-446655440000")
           == .success(URL(string: "blob:https://example.com/550e8400-e29b-41d4-a716-446655440000")!),
           "blob: URLs embedding an https origin parse with the blob scheme")
    if case .success(let dataURL) = parseUserURL("data:text/html,<a href=\"https://example.com\">Hello world</a>") {
        expect(dataURL.scheme == "data", "data URLs containing spaces and https:// parse with the data scheme")
    } else {
        expect(false, "data URLs should succeed")
    }

    // Negative URL inputs.
    expect(parseUserURL("   \n\t ") == .failure(URLProblem(description: "Enter a URL.")),
           "blank input is rejected")
    expect(parseUserURL("://example.com") == .failure(URLProblem(description: "Enter a valid URL.")),
           "a missing scheme before :// is rejected")
    expect(parseUserURL("1http://example.com") == .failure(URLProblem(description: "Enter a valid URL.")),
           "a scheme starting with a digit is rejected")
    expect(parseUserURL("é://example.com") == .failure(URLProblem(description: "Enter a valid URL.")),
           "a non-ASCII scheme is rejected")
    expect(parseUserURL("https://example.com/with space") == .failure(URLProblem(description: "Enter a valid URL.")),
           "unencoded spaces inside an explicit http or https URL are rejected")
    expect(parseUserURL("https://") == .failure(URLProblem(description: "The URL has no host.")),
           "https:// with no host is rejected")
    expect(parseUserURL("http:///only-path") == .failure(URLProblem(description: "The URL has no host.")),
           "http URL with an empty authority is rejected")
    expect(parseUserURL(";;;") == .failure(URLProblem(description: "Enter a valid URL.")),
           "punctuation-only strings are rejected as hostnames")
    expect(parseUserURL("a.…") == .failure(URLProblem(description: "Enter a valid URL.")),
           "hostnames containing non-ASCII punctuation are rejected")
    expect(parseUserURL("-badhost.com") == .failure(URLProblem(description: "Enter a valid URL.")),
           "host labels starting with a hyphen are rejected")
    expect(parseUserURL("http://..") == .failure(URLProblem(description: "Enter a valid URL.")),
           "dot-dot hostnames are rejected")
    expect(parseUserURL(".example.com") == .failure(URLProblem(description: "Enter a valid URL.")),
           "leading-dot hostnames are rejected")
    expect(parseUserURL("example..com") == .failure(URLProblem(description: "Enter a valid URL.")),
           "consecutive-dot hostnames are rejected")
    expect(parseUserURL("http://-badhost.com") == .failure(URLProblem(description: "Enter a valid URL.")),
           "an explicit URL with a malformed host reports invalid URL syntax")
    expect(parseUserURL("http://[::1") == .failure(URLProblem(description: "Enter a valid URL.")),
           "an explicit URL with an unclosed IPv6 bracket is rejected")
    expect(parseUserURL("http://[fe80::1%25]:8080") == .failure(URLProblem(description: "Enter a valid URL.")),
           "an IPv6 link-local address with an empty zone identifier is rejected")
    expect(parseUserURL("http://[fe80::1%25en$0]:8080") == .failure(URLProblem(description: "Enter a valid URL.")),
           "an IPv6 link-local address with an invalid zone character is rejected")
    expect(parseUserURL("file:") == .failure(URLProblem(description: "Enter a valid URL.")),
           "bare file: with no path is rejected")
    expect(parseUserURL("file://") == .failure(URLProblem(description: "Enter a valid URL.")),
           "file:// with an empty path is rejected")
    expect(parseUserURL("file://example.com/a.html") == .failure(URLProblem(description: "Enter a valid URL.")),
           "file: URLs naming a remote host are rejected")
    if case .failure(let unknownUser) = parseUserURL("~nonexistent_webwindow_user_99999/a.html") {
        expect(unknownUser.description.contains("~nonexistent_webwindow_user_99999"),
               "unknown ~user paths fail with an explicit error")
    } else {
        expect(false, "unknown ~user paths should fail")
    }
    if case .failure(let mailProblem) = parseUserURL("mailto:user@example.com") {
        expect(mailProblem.description.contains("mailto:"), "unsupported bare schemes name the rejected scheme")
    } else {
        expect(false, "mailto: should be rejected by the dialog parser")
    }
    if case .failure(let customProblem) = parseUserURL("custom+app://open") {
        expect(customProblem.description.contains("custom+app:"),
               "unsupported schemes containing + name the rejected scheme")
    } else {
        expect(false, "custom+app:// should be rejected by the dialog parser")
    }
    if case .failure(let ftpProblem) = parseUserURL("ftp://files.example.com/archive.zip") {
        expect(ftpProblem.description.contains("ftp:"), "ftp:// names the rejected scheme")
    } else {
        expect(false, "ftp:// should be rejected by the dialog parser")
    }
    if case .failure(let jsProblem) = parseUserURL("javascript:open('https://example.com')") {
        expect(jsProblem.description.contains("javascript:"),
               "javascript: URLs containing :// still report the javascript: scheme")
    } else {
        expect(false, "javascript: should be rejected by the dialog parser")
    }
    if case .failure = parseUserURL("two separate words") {
        // Expected failure.
    } else {
        expect(false, "whitespace-separated words are rejected")
    }
    if case .failure(let badPort) = parseUserURL("example.com:notaport") {
        expect(!badPort.description.contains("example.com:"), "a non-numeric port on a domain reports invalid URL syntax")
    } else {
        expect(false, "a non-numeric port is rejected")
    }
}

// MARK: - Command-line argument parsing

do {
    let parsed = parseLaunchArguments(
        ["/Applications/WebWindow.app/Contents/MacOS/webwindow",
         "-psn_0_12345",
         "-ApplePersistenceIgnoreState", "YES",
         "-NSFoo=1",
         "example.com",
         "localhost:4000"],
        homeDirectory: "/Users/alice"
    )
    expect(parsed == .success(.open([URL(string: "https://example.com")!, URL(string: "http://localhost:4000")!])),
           "LaunchServices and AppKit runtime flags are skipped in both two-token and = forms")

    expect(parseLaunchArguments(["webwindow", "-h"]) == .success(.help), "-h selects the help action")
    expect(parseLaunchArguments(["webwindow", "--help"]) == .success(.help), "--help selects the help action")
    expect(parseLaunchArguments(["webwindow", "example.com"]) == .success(.open([URL(string: "https://example.com")!])),
           "parseLaunchArguments resolves positional URLs using default directory parameters")

    let literalHelp = parseLaunchArguments(["webwindow", "--", "--help"])
    expect(literalHelp == .failure(URLProblem(description: "--help: Enter a valid URL.")),
           "-- treats a following --help token as a positional URL argument")

    let doubleDash = parseLaunchArguments(["webwindow", "--", "/tmp/-weird.html"])
    expect(doubleDash == .success(.open([URL(fileURLWithPath: "/tmp/-weird.html")])),
           "-- passes file paths beginning with a dash as positional arguments")

    expect(parseLaunchArguments(["webwindow", "--bogus"])
           == .failure(URLProblem(description: "Unknown option: --bogus")),
           "unknown options fail with an error")

    if case .failure(let badArg) = parseLaunchArguments(["webwindow", "https://"]) {
        expect(badArg.description.contains("https://"), "invalid URL arguments name the offending argument")
    } else {
        expect(false, "invalid URL argument should fail")
    }
}

// MARK: - Test HTTP routes

let routeLock = NSLock()
var flakyFailuresRemaining = 1
var selfHashShouldFail = false

let server = LoopbackServer { path in
    switch path {
    case "/one":
        return (
            "200 OK",
            [("Content-Type", "text/html; charset=utf-8")],
            """
            <!doctype html>
            <html><head><title>Page One</title></head>
            <body data-page="one">
              <a id="plain" href="/two">Plain</a>
              <a id="frag" href="#details">Fragment</a>
              <a id="blank" href="/two" target="_blank">Blank</a>
              <a id="js" href="javascript:document.body.dataset.js='ran'">JS</a>
              <a id="jsblank" href="javascript:void(0)" target="_blank">JS Blank</a>
              <a id="mail" href="mailto:test@example.com">Mail</a>
              <a id="mailblank" href="mailto:blank@example.com" target="_blank">Mail Blank</a>
              <a id="mailredir" href="/redirect-mailto">Mail Redirect</a>
              <button id="mailwin" onclick="window.open('mailto:win@example.com')">Mail Window</button>
              <button id="mailpopredir" onclick="const w = window.open('', '_blank'); w.location.href = 'mailto:popredir@example.com';">Mail Popup Redirect</button>
              <button id="popup" onclick="window.open('/popup')">Popup</button>
              <button id="flakypopup" onclick="window.open('/flaky-once')">Flaky Popup</button>
              <button id="written" onclick="const w = window.open('', '_blank'); w.document.write('<!doctype html><html><head><title>Written Popup</title></head><body data-page=written><a id=fromwritten href=/three>Three</a><a id=mailfromwritten href=mailto:written@example.com>Mail</a></body></html>'); w.document.close();">Written</button>
              <a id="redir" href="/redirect">Redirect</a>
              <a id="binarylink" href="/binary">Binary</a>
              <div id="details">Details</div>
            </body></html>
            """
        )
    case "/two":
        return (
            "200 OK",
            [("Content-Type", "text/html; charset=utf-8")],
            """
            <!doctype html>
            <html><head><title>Page Two</title></head>
            <body data-page="two">
              <a id="to-three" href="/three">Three</a>
            </body></html>
            """
        )
    case "/three":
        return (
            "200 OK",
            [("Content-Type", "text/html; charset=utf-8")],
            """
            <!doctype html>
            <html><head><title></title></head>
            <body data-page="three">Three</body></html>
            """
        )
    case "/popup":
        return (
            "200 OK",
            [("Content-Type", "text/html; charset=utf-8")],
            """
            <!doctype html>
            <html><head><title>Popup Window</title></head>
            <body data-page="popup">
              <button id="closer" onclick="window.close()">Close</button>
            </body></html>
            """
        )
    case "/redirect":
        return ("302 Found", [("Location", "/three")], "")
    case "/redirect-hold":
        return ("302 Found", [("Location", "/hold")], "")
    case "/redirect-binary":
        return ("302 Found", [("Location", "/binary")], "")
    case "/redirect-self-hash":
        return ("302 Found", [("Location", "/self-hash-doc#welcome")], "")
    case "/self-hash-doc":
        let failNow = routeLock.withLock { selfHashShouldFail }
        if failNow {
            return ("200 OK", [("Content-Type", "application/zip"), ("Cache-Control", "no-store")], "PK")
        }
        return (
            "200 OK",
            [("Content-Type", "text/html; charset=utf-8"), ("Cache-Control", "no-store")],
            "<!doctype html><html><head><title>Self Hash</title></head><body data-page=\"selfhash\">OK</body></html>"
        )
    case "/redirect-mailto":
        return ("302 Found", [("Location", "mailto:redir@example.com")], "")
    case "/binary":
        return ("200 OK", [("Content-Type", "application/zip")], "PK\u{03}\u{04}")
    case "/flaky-once":
        let shouldFail: Bool = routeLock.withLock {
            if flakyFailuresRemaining > 0 {
                flakyFailuresRemaining -= 1
                return true
            }
            return false
        }
        if shouldFail {
            return ("200 OK", [("Content-Type", "application/zip")], "PK")
        }
        return (
            "200 OK",
            [("Content-Type", "text/html; charset=utf-8")],
            "<!doctype html><html><head><title>Recovered</title></head><body data-page=\"recovered\">OK</body></html>"
        )
    case "/with-frame":
        return (
            "200 OK",
            [("Content-Type", "text/html; charset=utf-8")],
            """
            <!doctype html>
            <html><head><title>Parent Frame</title></head>
            <body data-page="with-frame">
              <iframe id="sub" src="/frame-inner"></iframe>
            </body></html>
            """
        )
    case "/frame-inner":
        return (
            "200 OK",
            [("Content-Type", "text/html; charset=utf-8")],
            """
            <!doctype html>
            <html><body data-page="frame-inner">
              <a id="frame-link" href="/two">From Frame</a>
            </body></html>
            """
        )
    default:
        return ("404 Not Found", [("Content-Type", "text/plain")], "missing: \(path)")
    }
}

// MARK: - AppDelegate lifecycle and Dock reopen

do {
    let emptyHarness = TestHarness()
    let emptyDelegate = AppDelegate(controller: emptyHarness.controller, initialURLs: [])
    emptyDelegate.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    expect(emptyHarness.controller.windows.isEmpty, "launching with no URLs opens zero browser windows")
    expect(emptyHarness.controller.dialog.isVisible, "launching with no URLs shows the Open URL dialog")
    expect(!emptyDelegate.applicationShouldTerminateAfterLastWindowClosed(app),
           "closing the last window keeps the application running")
    emptyHarness.controller.dialog.cancel()
    expect(!emptyHarness.controller.dialog.isVisible, "canceling hides the Open URL dialog")
    expect(!emptyDelegate.applicationShouldHandleReopen(app, hasVisibleWindows: false),
           "reopening with zero windows handles reopen directly")
    expect(emptyHarness.controller.dialog.isVisible, "reopening with zero windows brings back the Open URL dialog")
    emptyHarness.closeAll()

    let openHarness = TestHarness()
    let openDelegate = AppDelegate(controller: openHarness.controller, initialURLs: [])
    openDelegate.application(app, open: [
        URL(string: "mailto:launch@example.com")!,
        URL(string: "javascript:alert(1)")!,
        server.url("/three"),
    ])
    openDelegate.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    expect(openHarness.externalURLs == [URL(string: "mailto:launch@example.com")!],
           "LaunchServices external URLs forward to the external opener while ignoring javascript:")
    expect(openHarness.controller.windows.count == 1, "LaunchServices document URLs open one browser window")
    expect(!openHarness.controller.dialog.isVisible, "opening a URL at launch leaves the dialog hidden")
    expect(openDelegate.applicationShouldHandleReopen(app, hasVisibleWindows: false),
           "reopening while minimized windows exist returns true so AppKit restores them")
    expect(!openHarness.controller.dialog.isVisible,
           "reopening while minimized windows exist leaves the Open URL dialog closed")
    openHarness.closeAll()

    let cliHarness = TestHarness()
    let cliDelegate = AppDelegate(controller: cliHarness.controller, initialURLs: [server.url("/one")])
    cliDelegate.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    expect(cliHarness.controller.windows.count == 1, "command-line URLs open one window per URL on launch")
    expect(!cliHarness.controller.dialog.isVisible, "command-line URLs leave the empty-launch dialog closed")
    cliHarness.closeAll()

    // When LaunchServices delivers application(_:open:) after
    // applicationDidFinishLaunching, the untouched startup dialog closes.
    let lateOpenHarness = TestHarness()
    let lateOpenDelegate = AppDelegate(controller: lateOpenHarness.controller, initialURLs: [])
    lateOpenDelegate.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    expect(lateOpenHarness.controller.dialog.isVisible, "startup shows the dialog before late URLs arrive")
    lateOpenDelegate.openIncomingURLs([])
    expect(lateOpenHarness.controller.dialog.isVisible, "an empty activation keeps the untouched startup dialog visible")
    lateOpenDelegate.application(app, open: [server.url("/three")])
    expect(lateOpenHarness.controller.windows.count == 1, "late LaunchServices URLs open a browser window")
    expect(!lateOpenHarness.controller.dialog.isVisible, "late LaunchServices URLs dismiss the untouched startup dialog")
    // Manually opening Command-O after canceling the startup dialog stays
    // visible when LaunchServices opens another URL.
    lateOpenHarness.controller.showOpenURLDialog()
    expect(lateOpenHarness.controller.dialog.isVisible, "Command-O reopens the dialog manually")
    lateOpenDelegate.application(app, open: [server.url("/one")])
    expect(lateOpenHarness.controller.dialog.isVisible,
           "incoming LaunchServices URLs keep a manually opened Command-O dialog visible")
    lateOpenHarness.closeAll()
}

// MARK: - Menu structure, Command-O shortcut, Open URL dialog, failure pages, and reload

do {
    let harness = TestHarness()
    let menu = makeMainMenu(controller: harness.controller)

    let submenuTitles = menu.items.compactMap { $0.submenu?.title }
    expect(submenuTitles == ["", "File", "Edit", "View", "Window"],
           "main menu contains the application, File, Edit, View, and Window menus")
    let viewMenu = menu.item(withTitle: "View")?.submenu
    let visibleViewTitles = viewMenu?.items.filter { !$0.isHidden && !$0.isSeparatorItem }.map(\.title) ?? []
    expect(visibleViewTitles == ["Reload Page", "Actual Size", "Zoom In", "Zoom Out", "Enter Full Screen"],
           "View menu displays one visible item per command and hides the Command-= alternate item")
    expect(viewMenu?.item(withTitle: "Reload Page")?.action == #selector(BrowserWindow.reloadPage(_:)),
           "Reload Page dispatches through BrowserWindow so it works when the window is first responder")
    expect(viewMenu?.item(withTitle: "Actual Size")?.action == #selector(BrowserWindow.resetPageZoom(_:)),
           "Actual Size dispatches resetPageZoom:")
    expect(viewMenu?.item(withTitle: "Zoom In")?.action == #selector(BrowserWindow.zoomPageIn(_:)),
           "Zoom In dispatches zoomPageIn:")
    expect(viewMenu?.item(withTitle: "Zoom Out")?.action == #selector(BrowserWindow.zoomPageOut(_:)),
           "Zoom Out dispatches zoomPageOut:")
    expect(viewMenu?.item(withTitle: "Enter Full Screen")?.action == #selector(NSWindow.toggleFullScreen(_:)),
           "Enter Full Screen dispatches toggleFullScreen:")

    final class ZoomShortcutRecorder: NSObject, NSApplicationDelegate {
        var actions: [String] = []
        @objc func zoomPageIn(_ sender: NSMenuItem?) { actions.append("in") }
        @objc func zoomPageOut(_ sender: NSMenuItem?) { actions.append("out") }
        @objc func resetPageZoom(_ sender: NSMenuItem?) { actions.append("reset") }
    }
    let recorder = ZoomShortcutRecorder()
    app.delegate = recorder
    func keyDown(
        flags: NSEvent.ModifierFlags,
        characters: String,
        ignoringModifiers: String,
        keyCode: UInt16
    ) -> NSEvent {
        NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: flags,
            timestamp: 0,
            windowNumber: 0,
            context: nil,
            characters: characters,
            charactersIgnoringModifiers: ignoringModifiers,
            isARepeat: false,
            keyCode: keyCode
        )!
    }
    expect(menu.performKeyEquivalent(with: keyDown(flags: [.command, .numericPad], characters: "+", ignoringModifiers: "+", keyCode: 69)),
           "Command-+ on the numeric keypad triggers Zoom In")
    expect(menu.performKeyEquivalent(with: keyDown(flags: [.command], characters: "+", ignoringModifiers: "+", keyCode: 30)),
           "unshifted Command-+ on the main keyboard triggers Zoom In")
    expect(menu.performKeyEquivalent(with: keyDown(flags: [.command, .shift], characters: "=", ignoringModifiers: "+", keyCode: 24)),
           "Shift-Command-= triggers Zoom In")
    expect(menu.performKeyEquivalent(with: keyDown(flags: [.command], characters: "=", ignoringModifiers: "=", keyCode: 24)),
           "Command-= triggers Zoom In")
    expect(menu.performKeyEquivalent(with: keyDown(flags: [.command], characters: "-", ignoringModifiers: "-", keyCode: 27)),
           "Command-- triggers Zoom Out")
    expect(menu.performKeyEquivalent(with: keyDown(flags: [.command], characters: "0", ignoringModifiers: "0", keyCode: 29)),
           "Command-0 triggers Actual Size")
    expect(!menu.performKeyEquivalent(with: keyDown(flags: [], characters: "+", ignoringModifiers: "+", keyCode: 24)),
           "unmodified + does not trigger Zoom In")
    expect(!menu.performKeyEquivalent(with: keyDown(flags: [], characters: "-", ignoringModifiers: "-", keyCode: 27)),
           "unmodified - does not trigger Zoom Out")
    expect(!menu.performKeyEquivalent(with: keyDown(flags: [], characters: "0", ignoringModifiers: "0", keyCode: 29)),
           "unmodified 0 does not trigger Actual Size")
    expect(!menu.performKeyEquivalent(with: keyDown(flags: [.command, .option], characters: "=", ignoringModifiers: "=", keyCode: 24)),
           "Option-Command-= does not trigger Zoom In")
    expect(!menu.performKeyEquivalent(with: keyDown(flags: [.command, .shift], characters: "-", ignoringModifiers: "_", keyCode: 27)),
           "Shift-Command-- does not trigger Zoom Out")
    expect(!menu.performKeyEquivalent(with: keyDown(flags: [.command, .shift], characters: "0", ignoringModifiers: ")", keyCode: 29)),
           "Shift-Command-0 does not trigger Actual Size")
    expect(recorder.actions == ["in", "in", "in", "in", "out", "reset"],
           "only matching zoom key equivalents dispatch actions")
    let realDelegate = AppDelegate(controller: harness.controller, initialURLs: [])
    app.delegate = realDelegate
    expect(app.target(forAction: #selector(BrowserWindow.zoomPageIn(_:))) == nil,
           "no responder claims zoom actions when zero browser windows are active")
    viewMenu?.update()
    expect(viewMenu?.item(withTitle: "Zoom In")?.isEnabled == false
           && viewMenu?.item(withTitle: "Zoom Out")?.isEnabled == false
           && viewMenu?.item(withTitle: "Actual Size")?.isEnabled == false,
           "View zoom menu items disable automatically when zero browser windows are active")
    app.delegate = nil

    let cmdO = NSEvent.keyEvent(
        with: .keyDown,
        location: .zero,
        modifierFlags: [.command],
        timestamp: 0,
        windowNumber: 0,
        context: nil,
        characters: "o",
        charactersIgnoringModifiers: "o",
        isARepeat: false,
        keyCode: 31
    )!
    expect(menu.performKeyEquivalent(with: cmdO), "Command-O is handled by the main menu")
    expect(harness.controller.dialog.isVisible, "Command-O opens the URL dialog")

    harness.controller.dialog.urlField.stringValue = "   "
    harness.controller.dialog.submit()
    expect(harness.controller.dialog.isVisible, "submitting an empty URL keeps the dialog open")
    expect(harness.controller.dialog.problemLabel.stringValue == "Enter a URL.",
           "submitting an empty URL shows an inline message")
    expect(harness.controller.windows.isEmpty, "submitting an empty URL opens zero windows")

    harness.controller.dialog.urlField.stringValue = "not a valid url"
    harness.controller.dialog.submit()
    expect(harness.controller.dialog.isVisible, "submitting invalid text keeps the dialog open")
    expect(!harness.controller.dialog.problemLabel.stringValue.isEmpty, "invalid text reports an error")

    expect(menu.performKeyEquivalent(with: cmdO), "Command-O works while the dialog is already open")
    expect(harness.controller.dialog.urlField.stringValue == "not a valid url",
           "re-invoking Command-O keeps draft text in the field")
    expect(harness.controller.dialog.problemLabel.stringValue.isEmpty,
           "re-invoking Command-O clears the previous error message")

    let dummyTextView = NSTextView()
    expect(!harness.controller.dialog.control(
        harness.controller.dialog.urlField,
        textView: dummyTextView,
        doCommandBy: #selector(NSResponder.moveLeft(_:))
    ), "cursor-movement commands remain handled by the field editor")
    expect(harness.controller.dialog.control(
        harness.controller.dialog.urlField,
        textView: dummyTextView,
        doCommandBy: #selector(NSResponder.cancelOperation(_:))
    ), "Escape in the URL field cancels the dialog")
    expect(!harness.controller.dialog.isVisible, "Escape hides the dialog")

    expect(menu.performKeyEquivalent(with: cmdO), "Command-O reopens the dialog after Escape")
    harness.controller.dialog.urlField.stringValue = "127.0.0.1:\(server.port)/one"
    expect(harness.controller.dialog.control(
        harness.controller.dialog.urlField,
        textView: dummyTextView,
        doCommandBy: #selector(NSResponder.insertNewline(_:))
    ), "Return in the URL field submits the dialog")
    expect(!harness.controller.dialog.isVisible, "submitting a valid URL hides the dialog")
    expect(harness.controller.dialog.urlField.stringValue.isEmpty, "submitting a valid URL clears the field")
    expect(harness.controller.windows.count == 1, "submitting a valid URL opens a new window")

    let first = harness.controller.windows[0]
    expect(!NSWindow.allowsAutomaticWindowTabbing, "automatic window tabbing is disabled at the application level")
    expect(first.window.tabbingMode == .disallowed, "browser windows disallow automatic AppKit tab bars")
    expect(first.window.toolbar == nil, "the browser window has no toolbar")
    expect(first.window.contentView === first.webView, "the web view is the sole content view of the window")
    expect(first.window.collectionBehavior.contains(.fullScreenPrimary),
           "the browser window supports macOS full screen")
    expect(first.window.styleMask.contains([.titled, .closable, .miniaturizable, .resizable]),
           "the browser window supports resizing and closing")
    expect(!first.isFullScreen, "a window opened from Command-O starts in windowed mode")
    expect(harness.fullScreenRequests.isEmpty, "opening from Command-O requests zero full-screen transitions")

    waitForLoad(first, expectedMarker: "one")
    expect(first.window.title == "Page One", "the window title tracks the loaded page title")

    expect(harness.controller.dialog.panel?.collectionBehavior.contains([.moveToActiveSpace, .fullScreenAuxiliary]) == true,
           "the Command-O dialog panel can appear over an active full-screen Space")
    harness.enterFullScreen(first)
    expect(first.isFullScreen, "the first window is in full screen")
    let fullScreenCountBeforeDialog = harness.fullScreenRequests.count

    expect(menu.performKeyEquivalent(with: cmdO), "Command-O works while a full-screen window is active")
    harness.controller.dialog.urlField.stringValue = server.url("/three").absoluteString
    harness.controller.dialog.submit()
    expect(harness.controller.windows.count == 2, "Command-O opens a second window")
    let second = harness.controller.windows[1]
    waitForLoad(second, expectedMarker: "three")
    expect(!second.isFullScreen, "a window opened via Command-O starts in windowed mode")
    expect(harness.fullScreenRequests.count == fullScreenCountBeforeDialog,
           "Command-O leaves full-screen transition count unchanged")
    expect(second.window.title == server.url("/three").absoluteString,
           "a page with an empty title uses its URL as the window title")

    // Failed loads and unrenderable MIME responses show an error page, keep the
    // attempted URL as the window title, and retry on reloadPage(_:).
    let recovering = harness.controller.openWindow(url: server.url("/flaky-once"), fullScreen: false)
    waitForErrorPage(recovering, count: 1, containing: "/flaky-once")
    expect(recovering.window.title == server.url("/flaky-once").absoluteString,
           "an error page preserves the attempted URL in the window title")
    expect(recovering.validateMenuItem(viewMenu!.item(withTitle: "Reload Page")!),
           "Reload Page stays enabled on an error page so the failed URL can be retried")
    recovering.reloadPage(nil)
    waitForLoad(recovering, count: 2, expectedMarker: "recovered")
    expect(recovering.window.title == "Recovered", "reloading a failed window retries the requested URL")

    // Unreachable port triggers provisional navigation failure, escapes HTML
    // special characters in the displayed address, and updates requestedURL on
    // subsequent in-window navigations.
    let deadSocket = Darwin.socket(AF_INET, SOCK_STREAM, 0)
    var deadAddr = sockaddr_in()
    deadAddr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
    deadAddr.sin_family = sa_family_t(AF_INET)
    deadAddr.sin_port = 0
    deadAddr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
    _ = withUnsafePointer(to: &deadAddr) { ptr in
        ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.bind(deadSocket, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) }
    }
    var assignedLen = socklen_t(MemoryLayout<sockaddr_in>.size)
    _ = withUnsafeMutablePointer(to: &deadAddr) { ptr in
        ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.getsockname(deadSocket, $0, &assignedLen) }
    }
    let closedPort = UInt16(bigEndian: deadAddr.sin_port)
    Darwin.close(deadSocket)

    let specialURL = URL(string: "http://127.0.0.1:\(closedPort)/down?a=1&b=%3Ctag%3E")!
    let unreachable = harness.controller.openWindow(url: specialURL)
    waitForErrorPage(unreachable, count: 1, containing: "127.0.0.1:\(closedPort)/down?a=1&b=%3Ctag%3E")

    // Error descriptions containing HTML metacharacters (<, >, ", &) render as
    // escaped literal text on the failure page.
    let htmlErrorWin = harness.controller.openWindow(url: URL(string: "about:blank")!)
    runMainLoop { htmlErrorWin.completedLoads >= 1 }
    if let activeNav = htmlErrorWin.load(server.url("/hold")) {
        runMainLoop { server.heldClientCount >= 1 }
        htmlErrorWin.webView(
            htmlErrorWin.webView,
            didFailProvisionalNavigation: activeNav,
            withError: NSError(domain: NSURLErrorDomain, code: NSURLErrorCannotConnectToHost,
                               userInfo: [NSLocalizedDescriptionKey: "Peer rejected <script>\"quote\" & tag</script>"])
        )
    }
    server.closeHeldClients()
    waitForErrorPage(htmlErrorWin, count: 2, containing: "<script>\"quote\" & tag</script>")
    htmlErrorWin.window.close()

    // Navigating an already-loaded window directly to mailto: via location.href
    // leaves failure reporting active for a subsequent failing navigation.
    let inPlace = harness.controller.openWindow(url: server.url("/one"))
    waitForLoad(inPlace, expectedMarker: "one")
    let directMailBefore = harness.externalURLs.count
    _ = evaluateJS("window.location.href = 'mailto:direct@example.com'", in: inPlace.webView)
    runMainLoop { harness.externalURLs.count == directMailBefore + 1 }
    let laterDeadURL = "http://127.0.0.1:\(closedPort)/later-step"
    _ = evaluateJS("window.location.href = '\(laterDeadURL)'", in: inPlace.webView)
    waitForErrorPage(inPlace, count: 2, containing: "/later-step")
    expect(inPlace.window.title == laterDeadURL, "a failed post-load navigation updates the window title to the failed URL")

    // Failed window.open('/flaky-once') popup also records requestedURL, shows
    // the failed popup URL, and recovers on reloadPage(_:).
    routeLock.withLock { flakyFailuresRemaining = 1 }
    let popupHost = harness.controller.openWindow(url: server.url("/one"))
    waitForLoad(popupHost, expectedMarker: "one")
    let beforePopupCount = harness.controller.windows.count
    _ = evaluateJS("document.getElementById('flakypopup').click()", in: popupHost.webView)
    runMainLoop { harness.controller.windows.count == beforePopupCount + 1 }
    let flakyPopup = harness.controller.windows.last!
    waitForErrorPage(flakyPopup, count: 1, containing: "/flaky-once")
    expect(flakyPopup.window.title == server.url("/flaky-once").absoluteString,
           "a failing window.open popup displays the attempted URL in its window title")
    flakyPopup.reloadPage(nil)
    waitForLoad(flakyPopup, count: 2, expectedMarker: "recovered")
    expect(flakyPopup.window.title == "Recovered", "reloading a failed window.open popup retries its target URL")

    let upperAbout = harness.controller.openWindow(url: URL(string: "ABOUT:blank")!)
    runMainLoop { upperAbout.completedLoads >= 1 }
    expect(upperAbout.window.title.lowercased() == "about:blank",
           "ABOUT:blank preserves its URL as the window title regardless of scheme case")

    // Reload Page is enabled during an initial provisional load and after
    // stopping that initial load.
    let reloadMenuItem = viewMenu!.item(withTitle: "Reload Page")!
    let initialHoldWin = harness.controller.openWindow(url: server.url("/hold"), fullScreen: false)
    runMainLoop { server.heldClientCount >= 1 }
    expect(initialHoldWin.validateMenuItem(reloadMenuItem),
           "Reload Page is enabled while an initial load is still provisional")
    initialHoldWin.reloadPage(nil)
    runMainLoop { server.heldClientCount >= 2 }
    initialHoldWin.webView.stopLoading()
    runMainLoop { !initialHoldWin.webView.isLoading }
    server.closeHeldClients()
    expect(initialHoldWin.validateMenuItem(reloadMenuItem) && initialHoldWin.savedWindow?.url == server.url("/hold"),
           "stopping an initial provisional load keeps Reload Page enabled and retains the target URL")
    initialHoldWin.window.close()

    // Page zoom steps through discrete presets via the responder chain. Each
    // window keeps its own zoom factor and validates View menu items at the
    // default, minimum, and maximum bounds.
    let zoomInItem = viewMenu!.item(withTitle: "Zoom In")!
    let zoomOutItem = viewMenu!.item(withTitle: "Zoom Out")!
    let actualSizeItem = viewMenu!.item(withTitle: "Actual Size")!
    let reloadItem = viewMenu!.item(withTitle: "Reload Page")!
    let otherItem = NSMenuItem(title: "Other", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w")

    expect(first.webView.pageZoom == 1.0, "new windows start at 1.0 page zoom")
    expect(!first.validateMenuItem(actualSizeItem), "Actual Size is disabled at 1.0 page zoom")
    expect(first.validateMenuItem(zoomInItem), "Zoom In is enabled at 1.0 page zoom")
    expect(first.validateMenuItem(zoomOutItem), "Zoom Out is enabled at 1.0 page zoom")
    expect(first.validateMenuItem(reloadItem), "Reload Page is enabled on a loaded window")
    expect(first.validateMenuItem(otherItem), "unrelated menu actions validate as enabled")
    let emptyConfig = WKWebViewConfiguration()
    emptyConfig.websiteDataStore = .nonPersistent()
    let unloadedWindow = BrowserWindow(
        configuration: emptyConfig,
        contentRect: NSRect(x: 0, y: 0, width: 200, height: 200),
        fullScreen: false,
        controller: harness.controller
    )
    expect(!unloadedWindow.validateMenuItem(reloadItem),
           "Reload Page is disabled before a window has a loaded or requested URL")
    unloadedWindow.window.close()

    let unzoomedWidth = Double(evaluateJS("window.innerWidth", in: first.webView) ?? "0") ?? 0
    expect(first.webView.tryToPerform(#selector(BrowserWindow.zoomPageIn(_:)), with: zoomInItem),
           "responder chain routes zoomPageIn from WKWebView to BrowserWindow")
    expect(first.webView.pageZoom == 1.1, "the first zoom-in step sets pageZoom to 1.1")
    expect(first.validateMenuItem(actualSizeItem), "Actual Size enables once pageZoom differs from 1.0")
    for _ in 0..<4 {
        _ = first.webView.tryToPerform(#selector(BrowserWindow.zoomPageIn(_:)), with: zoomInItem)
    }
    expect(first.webView.pageZoom == 2.0, "five zoom-in steps from 1.0 reach 2.0 pageZoom")
    expect(second.webView.pageZoom == 1.0, "zooming one window leaves other windows at their own zoom level")
    let zoomedWidth = Double(evaluateJS("window.innerWidth", in: first.webView) ?? "0") ?? 0
    expect(unzoomedWidth > 0 && zoomedWidth > 0 && zoomedWidth < unzoomedWidth,
           "increasing pageZoom reduces the CSS viewport width inside WKWebView")

    for _ in 0..<20 {
        first.zoomPageIn(nil)
    }
    expect(first.webView.pageZoom == 5.0, "repeated zoom-in calls clamp at 5.0")
    expect(!first.validateMenuItem(zoomInItem), "Zoom In disables at the 5.0 maximum")
    expect(first.validateMenuItem(zoomOutItem), "Zoom Out stays enabled at the 5.0 maximum")

    expect(first.webView.tryToPerform(#selector(BrowserWindow.resetPageZoom(_:)), with: actualSizeItem),
           "responder chain routes resetPageZoom from WKWebView to BrowserWindow")
    expect(first.webView.pageZoom == 1.0, "resetPageZoom restores 1.0 from maximum zoom")
    first.resetPageZoom(nil)
    expect(first.webView.pageZoom == 1.0, "resetPageZoom at 1.0 keeps pageZoom at 1.0")

    expect(first.webView.tryToPerform(#selector(BrowserWindow.zoomPageOut(_:)), with: zoomOutItem),
           "responder chain routes zoomPageOut from WKWebView to BrowserWindow")
    expect(first.webView.pageZoom == 0.9, "the first zoom-out step from 1.0 sets pageZoom to 0.9")
    first.zoomPageIn(nil)
    expect(first.webView.pageZoom == 1.0, "zooming out and back in returns to exact 1.0")

    for _ in 0..<20 {
        first.zoomPageOut(nil)
    }
    expect(first.webView.pageZoom == 0.25, "repeated zoom-out calls clamp at 0.25")
    expect(!first.validateMenuItem(zoomOutItem), "Zoom Out disables at the 0.25 minimum")
    expect(first.validateMenuItem(zoomInItem), "Zoom In stays enabled at the 0.25 minimum")
    first.resetPageZoom(nil)
    expect(first.webView.pageZoom == 1.0, "resetPageZoom restores 1.0 from minimum zoom")

    harness.closeAll()
    expect(harness.controller.windows.isEmpty, "closing every window removes them from the controller")
}

// MARK: - Link opening and in-place navigations in windowed mode

do {
    let harness = TestHarness()
    let main = harness.controller.openWindow(url: server.url("/one"), fullScreen: false)
    waitForLoad(main, expectedMarker: "one")
    expect(harness.controller.windows.count == 1, "initial page load opens one window")

    main.reloadPage(nil)
    waitForLoad(main, count: 2, expectedMarker: "one")
    expect(harness.controller.windows.count == 1, "reloading a page keeps the same window")

    let jsResult = callAsyncJS("""
        return new Promise((resolve) => {
            if (document.body.dataset.js === 'ran') {
                resolve('ran');
                return;
            }
            const observer = new MutationObserver(() => {
                if (document.body.dataset.js === 'ran') {
                    observer.disconnect();
                    resolve('ran');
                }
            });
            observer.observe(document.body, { attributes: true });
            document.getElementById('js').click();
            if (document.body.dataset.js === 'ran') {
                observer.disconnect();
                resolve('ran');
            }
        });
    """, in: main.webView)
    expect(jsResult == "ran", "a same-frame javascript: link executes in the current document")
    expect(harness.controller.windows.count == 1, "a same-frame javascript: link opens zero new windows")

    // <a href="javascript:..." target="_blank"> is cancelled with zero external
    // URL launches and zero new windows.
    _ = evaluateJS("document.getElementById('jsblank').click()", in: main.webView)
    expect(harness.externalURLs.isEmpty, "target=_blank javascript: links are never sent to the external opener")
    expect(harness.controller.windows.count == 1, "target=_blank javascript: links open zero windows")

    // External schemes via normal links, target=_blank links, window.open, and
    // HTTP 302 redirects forward to openExternalURL and leave zero blank windows.
    _ = evaluateJS("document.getElementById('mail').click()", in: main.webView)
    runMainLoop { harness.externalURLs.count == 1 }
    expect(harness.externalURLs.last == URL(string: "mailto:test@example.com"),
           "a normal mailto: link routes to the external opener")
    expect(harness.controller.windows.count == 1, "a normal mailto: link leaves window count at one")

    _ = evaluateJS("document.getElementById('mailblank').click()", in: main.webView)
    runMainLoop { harness.externalURLs.count == 2 }
    expect(harness.externalURLs.last == URL(string: "mailto:blank@example.com"),
           "a target=_blank mailto: link routes to the external opener")
    expect(harness.controller.windows.count == 1, "a target=_blank mailto: link leaves window count at one")

    _ = evaluateJS("document.getElementById('mailwin').click()", in: main.webView)
    runMainLoop { harness.externalURLs.count == 3 }
    expect(harness.externalURLs.last == URL(string: "mailto:win@example.com"),
           "window.open with mailto: routes to the external opener")
    expect(harness.controller.windows.count == 1, "window.open with mailto: opens zero browser windows")

    _ = evaluateJS("document.getElementById('mailredir').click()", in: main.webView)
    runMainLoop { harness.externalURLs.count == 4 && harness.controller.windows.count == 1 }
    expect(harness.externalURLs.last == URL(string: "mailto:redir@example.com"),
           "an HTTP redirect to mailto: routes to the external opener and closes the transient window")

    _ = evaluateJS("document.getElementById('mailpopredir').click()", in: main.webView)
    runMainLoop { harness.externalURLs.count == 5 && harness.controller.windows.count == 1 }
    expect(harness.externalURLs.last == URL(string: "mailto:popredir@example.com"),
           "an empty window.open popup redirecting to mailto: closes after forwarding the URL")

    // An in-place redirect to mailto: on an already-loaded window keeps the
    // loaded document intact and preserves its title and reload URL.
    let loadsBeforeInPlaceMail = main.completedLoads
    _ = evaluateJS("window.location.href = '/redirect-mailto'", in: main.webView)
    runMainLoop { harness.externalURLs.count == 6 }
    expect(harness.externalURLs.last == URL(string: "mailto:redir@example.com"),
           "an in-place redirect to mailto: forwards to the external opener")
    expect(main.completedLoads == loadsBeforeInPlaceMail,
           "cancelling an in-place external redirect leaves the current document in place")
    expect(main.window.title == "Page One",
           "cancelling an in-place external redirect preserves the loaded page title")
    expect(evaluateJS("document.body ? document.body.dataset.page : ''", in: main.webView) == "one",
           "cancelling an in-place external redirect keeps the loaded document content")
    main.reloadPage(nil)
    waitForLoad(main, count: loadsBeforeInPlaceMail + 1, expectedMarker: "one")

    // Plain <a href="/two"> opens a new cascaded window and leaves the source
    // window on /one.
    _ = evaluateJS("document.getElementById('plain').click()", in: main.webView)
    runMainLoop { harness.controller.windows.count == 2 }
    let plainChild = harness.controller.windows[1]
    waitForLoad(plainChild, expectedMarker: "two")
    expect(main.webView.url == server.url("/one"), "the source window remains on its original URL")
    expect(plainChild.webView.url == server.url("/two"), "the new window loads the link target")
    expect(!plainChild.isFullScreen, "a link from a windowed parent opens a windowed child")
    expect(plainChild.window.frame.origin != main.window.frame.origin || NSScreen.main == nil,
           "subsequent windows cascade across distinct coordinates")

    // Fragment link <a href="#details"> opens a new window at the fragment URL.
    _ = evaluateJS("document.getElementById('frag').click()", in: main.webView)
    runMainLoop { harness.controller.windows.count == 3 }
    let fragChild = harness.controller.windows[2]
    waitForLoad(fragChild, expectedMarker: "one")
    expect(fragChild.webView.url == server.url("/one#details"),
           "a fragment link opens a new window pointed at the fragment")

    // Link with an HTTP 302 redirect opens one new window that follows the redirect.
    _ = evaluateJS("document.getElementById('redir').click()", in: main.webView)
    runMainLoop { harness.controller.windows.count == 4 }
    let redirected = harness.controller.windows[3]
    waitForLoad(redirected, expectedMarker: "three")
    expect(harness.controller.windows.count == 4, "an HTTP redirect completes inside the newly opened window")
    expect(redirected.webView.url == server.url("/three"), "the new window lands on the redirect target")

    // <a target="_blank" href="/two"> opens one new window, and links in that
    // child window open a further window.
    _ = evaluateJS("document.getElementById('blank').click()", in: main.webView)
    runMainLoop { harness.controller.windows.count == 5 }
    let blankChild = harness.controller.windows[4]
    waitForLoad(blankChild, expectedMarker: "two")
    expect(!blankChild.isFullScreen, "target=_blank from a windowed parent opens a windowed child")

    _ = evaluateJS("document.getElementById('to-three').click()", in: blankChild.webView)
    runMainLoop { harness.controller.windows.count == 6 }
    let grandChild = harness.controller.windows[5]
    waitForLoad(grandChild, expectedMarker: "three")
    expect(blankChild.webView.url == server.url("/two"),
           "activating a link in a target=_blank window leaves that window on its page")

    // window.open('') followed by document.write opens a popup whose links open
    // new windows on the first click. Reload Page remains disabled on that
    // unnavigated popup, and fragment changes leave savedWindow nil.
    let popupReloadItem = NSMenuItem(title: "Reload Page", action: #selector(BrowserWindow.reloadPage(_:)), keyEquivalent: "r")
    _ = evaluateJS("document.getElementById('written').click()", in: main.webView)
    runMainLoop { harness.controller.windows.count == 7 }
    let writtenPopup = harness.controller.windows[6]
    waitForLoad(writtenPopup, expectedMarker: "written")
    runMainLoop { writtenPopup.window.title == "Written Popup" }
    expect(writtenPopup.window.title == "Written Popup",
           "a document.write popup displays its written <title> in the window title")
    expect(!writtenPopup.validateMenuItem(popupReloadItem),
           "Reload Page is disabled on an unnavigated document.write popup")
    writtenPopup.reloadPage(nil)
    expect(evaluateJS("document.body ? document.body.dataset.page : ''", in: writtenPopup.webView) == "written",
           "reloadPage on an unnavigated document.write popup leaves the written document intact")
    _ = evaluateJS("window.location.hash = '#sec'; window.location.hash = '#sec';", in: writtenPopup.webView)
    expect(writtenPopup.savedWindow == nil && !writtenPopup.validateMenuItem(popupReloadItem),
           "fragment navigation inside an unnavigated document.write popup leaves savedWindow nil and Reload Page disabled")
    let externalBeforeWrittenMail = harness.externalURLs.count
    _ = evaluateJS("document.getElementById('mailfromwritten').click()", in: writtenPopup.webView)
    runMainLoop { harness.externalURLs.count == externalBeforeWrittenMail + 1 }
    expect(harness.controller.windows.contains(where: { $0 === writtenPopup }),
           "activating a mailto: link inside a document.write popup keeps that popup open")
    _ = evaluateJS("window.location.href = 'mailto:writtenloc@example.com'", in: writtenPopup.webView)
    runMainLoop { harness.externalURLs.count == externalBeforeWrittenMail + 2 }
    expect(harness.controller.windows.contains(where: { $0 === writtenPopup }),
           "assigning location.href to mailto: inside a document.write popup keeps that popup open")
    _ = evaluateJS("document.getElementById('fromwritten').click()", in: writtenPopup.webView)
    runMainLoop { harness.controller.windows.count == 8 }
    waitForLoad(harness.controller.windows[7], expectedMarker: "three")

    // window.open('/popup') followed by window.close() closes that popup window.
    _ = evaluateJS("document.getElementById('popup').click()", in: main.webView)
    runMainLoop { harness.controller.windows.count == 9 }
    let closablePopup = harness.controller.windows[8]
    waitForLoad(closablePopup, expectedMarker: "popup")
    _ = evaluateJS("document.getElementById('closer').click()", in: closablePopup.webView)
    runMainLoop { harness.controller.windows.count == 8 }
    expect(!harness.controller.windows.contains(where: { $0 === closablePopup }),
           "window.close() closes the popup BrowserWindow")

    // Unrenderable binary link opens a window showing an error page for that URL.
    _ = evaluateJS("document.getElementById('binarylink').click()", in: main.webView)
    runMainLoop { harness.controller.windows.count == 9 }
    waitForErrorPage(harness.controller.windows[8], count: 1, containing: "/binary")

    harness.closeAll()
}

// MARK: - Subframe loads and links inside an iframe

do {
    let harness = TestHarness()
    let framed = harness.controller.openWindow(url: server.url("/with-frame"), fullScreen: false)
    waitForLoad(framed, expectedMarker: "with-frame")
    let frameReady = callAsyncJS("""
        const frame = document.getElementById('sub');
        if (frame.contentDocument && frame.contentDocument.getElementById('frame-link')) {
            return 'ready';
        }
        return new Promise((resolve) => {
            frame.addEventListener('load', () => resolve('ready'), { once: true });
        });
    """, in: framed.webView)
    expect(frameReady == "ready", "the iframe finished loading inside the parent window")
    expect(harness.controller.windows.count == 1, "loading an iframe keeps the window count at one")

    harness.enterFullScreen(framed)
    expect(framed.isFullScreen && framed.hasEnteredFullScreen, "the parent window is in full screen")

    _ = evaluateJS("document.getElementById('sub').contentDocument.getElementById('frame-link').click()",
                   in: framed.webView)
    runMainLoop { harness.controller.windows.count == 2 }
    let fromFrame = harness.controller.windows[1]
    waitForLoad(fromFrame, expectedMarker: "two")
    expect(fromFrame.isFullScreen && fromFrame.hasEnteredFullScreen,
           "a link activated inside an iframe of a full-screen window opens a full-screen window")

    harness.closeAll()
}

// MARK: - Full-screen inheritance, transition queuing, exit, and failure cases

do {
    let harness = TestHarness()
    let root = harness.controller.openWindow(url: server.url("/one"), fullScreen: true)
    waitForLoad(root, expectedMarker: "one")
    expect(root.isFullScreen && root.hasEnteredFullScreen, "a window created with fullScreen: true enters full screen")
    expect(harness.fullScreenRequests.count == 1, "entering full screen toggled full screen once")

    _ = evaluateJS("document.getElementById('plain').click()", in: root.webView)
    runMainLoop { harness.controller.windows.count == 2 }
    let fsPlain = harness.controller.windows[1]
    waitForLoad(fsPlain, expectedMarker: "two")
    expect(fsPlain.isFullScreen && fsPlain.hasEnteredFullScreen,
           "a plain link in a full-screen window opens a full-screen window")

    _ = evaluateJS("document.getElementById('blank').click()", in: root.webView)
    runMainLoop { harness.controller.windows.count == 3 }
    let fsBlank = harness.controller.windows[2]
    waitForLoad(fsBlank, expectedMarker: "two")
    expect(fsBlank.isFullScreen && fsBlank.hasEnteredFullScreen,
           "a target=_blank link in a full-screen window opens a full-screen window")

    _ = evaluateJS("document.getElementById('popup').click()", in: root.webView)
    runMainLoop { harness.controller.windows.count == 4 }
    let fsPopup = harness.controller.windows[3]
    waitForLoad(fsPopup, expectedMarker: "popup")
    expect(fsPopup.isFullScreen && fsPopup.hasEnteredFullScreen,
           "window.open in a full-screen window opens a full-screen window")

    harness.exitFullScreen(root)
    expect(!root.isFullScreen && !root.hasEnteredFullScreen, "exiting full screen clears full-screen state")
    let togglesBeforeWindowedClick = harness.fullScreenRequests.count
    _ = evaluateJS("document.getElementById('plain').click()", in: root.webView)
    runMainLoop { harness.controller.windows.count == 5 }
    let afterExitChild = harness.controller.windows[4]
    waitForLoad(afterExitChild, expectedMarker: "two")
    expect(!afterExitChild.isFullScreen, "a link activated after exiting full screen opens a windowed child")
    expect(harness.fullScreenRequests.count == togglesBeforeWindowedClick,
           "a windowed child triggers zero full-screen transitions")

    // Queued full-screen transitions while an animation is in flight.
    harness.autoCompleteFullScreen = false
    harness.enterFullScreen(root)
    expect(root.isFullScreen && !root.hasEnteredFullScreen,
           "a window entering full screen counts as full screen for links opened from it")
    expect(harness.inFlightFullScreen.count == 1, "one full-screen animation is in flight")

    _ = evaluateJS("document.getElementById('plain').click()", in: root.webView)
    runMainLoop { harness.controller.windows.count == 6 }
    let queuedFirst = harness.controller.windows[5]
    _ = evaluateJS("document.getElementById('blank').click()", in: root.webView)
    runMainLoop { harness.controller.windows.count == 7 }
    let queuedSecond = harness.controller.windows[6]

    expect(queuedFirst.isFullScreen && !queuedFirst.hasEnteredFullScreen,
           "the first child opened during a parent transition waits in the queue")
    expect(queuedSecond.isFullScreen && !queuedSecond.hasEnteredFullScreen,
           "the second child opened during a parent transition also waits in the queue")
    expect(harness.inFlightFullScreen.count == 1 && harness.inFlightFullScreen.first === root.window,
           "the parent remains the sole in-flight full-screen transition")

    // Completing root's transition starts queuedFirst.
    harness.completeEnterFullScreen(root.window)
    expect(root.hasEnteredFullScreen, "the parent completed full-screen entry")
    expect(harness.inFlightFullScreen.count == 1 && harness.inFlightFullScreen.first === queuedFirst.window,
           "completing the parent transition starts the first queued child")

    // Failing queuedFirst clears its state and advances the queue to queuedSecond.
    harness.failEnterFullScreen(queuedFirst.window)
    expect(!queuedFirst.isFullScreen && !queuedFirst.hasEnteredFullScreen,
           "a failed full-screen entry clears full-screen state on that window")
    expect(harness.inFlightFullScreen.count == 1 && harness.inFlightFullScreen.first === queuedSecond.window,
           "a failed entry advances the queue to the next waiting window")

    harness.completeEnterFullScreen(queuedSecond.window)
    expect(queuedSecond.isFullScreen && queuedSecond.hasEnteredFullScreen,
           "the second queued child completes full-screen entry")
    expect(harness.inFlightFullScreen.isEmpty, "the full-screen transition queue is empty")

    // While a window is mid-animation exiting full screen, links opened from it
    // open in windowed mode. If that exit fails, the window returns to active
    // full-screen state and unblocks the transition queue.
    harness.exitFullScreen(queuedSecond)
    expect(!queuedSecond.isFullScreen, "a window exiting full screen counts as windowed for new links")
    waitForLoad(queuedSecond, expectedMarker: "two")
    _ = evaluateJS("document.getElementById('to-three').click()", in: queuedSecond.webView)
    runMainLoop { harness.controller.windows.count == 8 }
    let midExitChild = harness.controller.windows[7]
    expect(!midExitChild.isFullScreen, "a link activated during full-screen exit opens in windowed mode")

    harness.failExitFullScreen(queuedSecond.window)
    expect(queuedSecond.isFullScreen && queuedSecond.hasEnteredFullScreen,
           "a failed full-screen exit restores active full-screen state")

    // When toggleFullScreen returns synchronously and posts no
    // willEnterFullScreen notification, the queue clears that window.
    // The queue then advances to the next queued window.
    harness.enterFullScreen(afterExitChild)
    let refused = harness.controller.openWindow(url: server.url("/three"), fullScreen: true)
    harness.ignoredFullScreenWindows.insert(ObjectIdentifier(refused.window))
    let afterRefused = harness.controller.openWindow(url: server.url("/three"), fullScreen: true)
    harness.completeEnterFullScreen(afterExitChild.window)
    expect(!refused.isFullScreen, "a synchronously refused full-screen request reverts to windowed state")
    expect(harness.inFlightFullScreen.contains(where: { $0 === afterRefused.window }),
           "the queue advances past a synchronously refused window to the next window")
    harness.completeEnterFullScreen(afterRefused.window)

    // Closing an in-flight full-screen window advances the queue past any
    // closed queued windows to the next surviving window.
    let closingInFlight = harness.controller.openWindow(url: server.url("/three"), fullScreen: true)
    let closedWhileQueued = harness.controller.openWindow(url: server.url("/three"), fullScreen: true)
    let survivingQueued = harness.controller.openWindow(url: server.url("/three"), fullScreen: true)
    closedWhileQueued.window.close()
    closingInFlight.window.close()
    expect(harness.inFlightFullScreen.contains(where: { $0 === survivingQueued.window }),
           "closing the in-flight window advances the queue to the surviving window")
    harness.completeEnterFullScreen(survivingQueued.window)

    harness.closeAll()
}

// MARK: - Local file:// pages across sibling directories and folder error pages

do {
    let tempDir = FileManager.default.temporaryDirectory
        .appendingPathComponent("webwindow-test-\(ProcessInfo.processInfo.globallyUniqueString)", isDirectory: true)
    let dirA = tempDir.appendingPathComponent("a", isDirectory: true)
    let dirB = tempDir.appendingPathComponent("b", isDirectory: true)
    try FileManager.default.createDirectory(at: dirA, withIntermediateDirectories: true)
    try FileManager.default.createDirectory(at: dirB, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: tempDir) }

    let indexFile = dirA.appendingPathComponent("index.html")
    let siblingFile = dirB.appendingPathComponent("next.html")
    try """
    <!doctype html>
    <html><head><title>Local Index</title></head>
    <body data-page="local-index">
      <a id="local-next" href="../b/next.html">Next</a>
      <a id="local-blank" href="../b/next.html" target="_blank">Next Blank</a>
    </body></html>
    """.write(to: indexFile, atomically: true, encoding: .utf8)
    try """
    <!doctype html>
    <html><head><title>Local Next</title></head>
    <body data-page="local-next">Done</body></html>
    """.write(to: siblingFile, atomically: true, encoding: .utf8)

    let harness = TestHarness()
    let localWindow = harness.controller.openWindow(url: indexFile, fullScreen: false)
    waitForLoad(localWindow, expectedMarker: "local-index")

    _ = evaluateJS("document.getElementById('local-next').click()", in: localWindow.webView)
    runMainLoop { harness.controller.windows.count == 2 }
    waitForLoad(harness.controller.windows[1], expectedMarker: "local-next")
    expect(harness.controller.windows[1].window.title == "Local Next",
           "relative links to sibling directories open in a new window")

    _ = evaluateJS("document.getElementById('local-blank').click()", in: localWindow.webView)
    runMainLoop { harness.controller.windows.count == 3 }
    waitForLoad(harness.controller.windows[2], expectedMarker: "local-next")

    let folderWindow = harness.controller.openWindow(url: dirA, fullScreen: false)
    waitForErrorPage(folderWindow, count: 1, containing: "Cannot display a folder")

    harness.closeAll()
}

// MARK: - Built application bundle CLI checks

do {
    let executableDir = (Bundle.main.executableURL ?? URL(fileURLWithPath: CommandLine.arguments[0]))
        .standardizedFileURL
        .deletingLastPathComponent()
    let siblingApp = executableDir.appendingPathComponent("WebWindow.app/Contents/MacOS/webwindow")
    let binaryURL = FileManager.default.isExecutableFile(atPath: siblingApp.path)
        ? siblingApp
        : URL(fileURLWithPath: "WebWindow.app/Contents/MacOS/webwindow").standardizedFileURL

    func runBinary(_ args: [String], environment: [String: String]? = nil) throws -> (status: Int32, stdout: String, stderr: String) {
        let process = Process()
        process.executableURL = binaryURL
        process.arguments = args
        if let environment {
            var merged = ProcessInfo.processInfo.environment
            for (key, value) in environment {
                merged[key] = value
            }
            process.environment = merged
        }
        let outPipe = Pipe()
        let errPipe = Pipe()
        process.standardOutput = outPipe
        process.standardError = errPipe
        try process.run()
        let outData = outPipe.fileHandleForReading.readDataToEndOfFile()
        let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        return (
            process.terminationStatus,
            String(decoding: outData, as: UTF8.self),
            String(decoding: errData, as: UTF8.self)
        )
    }

    let help = try runBinary(["--help"])
    expect(help.status == 0 && help.stdout.contains("Usage: webwindow"),
           "--help prints usage and exits with status 0")

    let badFlag = try runBinary(["--unknown-flag"])
    expect(badFlag.status == 2 && badFlag.stderr.contains("Unknown option: --unknown-flag"),
           "an unknown flag prints an error on stderr and exits with status 2")

    let badURL = try runBinary(["https://"])
    expect(badURL.status == 2 && badURL.stderr.contains("The URL has no host."),
           "an invalid URL argument prints an error on stderr and exits with status 2")

    // Single-instance lock and Unix socket forwarding across real webwindow CLI
    // subprocess invocations.
    let ipcDir = FileManager.default.temporaryDirectory
        .appendingPathComponent("webwindow-ipc-\(ProcessInfo.processInfo.globallyUniqueString)", isDirectory: true)
    try FileManager.default.createDirectory(at: ipcDir, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: ipcDir) }

    let ipcStateURL = ipcDir.appendingPathComponent("state")
    let shortSockDir = NSTemporaryDirectory() + "wwt-\(Darwin.getpid())"
    defer { try? FileManager.default.removeItem(atPath: shortSockDir) }

    expect(resolveSessionStateURL(environment: [:], homeDirectory: "/Users/alice")
           == URL(fileURLWithPath: "/Users/alice/Library/Application Support/WebWindow/state"),
           "resolveSessionStateURL defaults to Application Support/WebWindow/state")
    expect(resolveSessionStateURL(environment: ["WEBWINDOW_STATE": "/tmp/custom-state"], homeDirectory: "/Users/alice")
           == URL(fileURLWithPath: "/tmp/custom-state"),
           "resolveSessionStateURL honors a non-empty WEBWINDOW_STATE environment override")

    func testSocketPath(for stateURL: URL, socketDirectory: String) -> String {
        let lockURL = stateURL.appendingPathExtension("lock")
        try? FileManager.default.createDirectory(at: stateURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        let fd = Darwin.open(lockURL.path, O_CREAT | O_RDWR, 0o600)
        defer { if fd >= 0 { Darwin.close(fd) } }
        return controlSocketPath(forLockFD: fd, socketDirectory: socketDirectory) ?? ""
    }

    // Crash-recovery cleanup replaces a stale deterministic socket file when no
    // live process holds state.lock.
    try FileManager.default.createDirectory(atPath: shortSockDir, withIntermediateDirectories: true)
    let deterministicSock = testSocketPath(for: ipcStateURL, socketDirectory: shortSockDir)
    try Data("stale".utf8).write(to: URL(fileURLWithPath: deterministicSock))

    let ipcStore = SessionStore(url: ipcStateURL)
    let ipcHarness = TestHarness(sessionStore: ipcStore)
    let primaryGuard: SingleInstanceGuard
    switch SingleInstanceGuard.acquireOrForward(stateURL: ipcStateURL, urls: [], socketDirectory: shortSockDir) {
    case .primary(let acquired):
        primaryGuard = acquired
    default:
        primaryGuard = SingleInstanceGuard.acquireOrForward(stateURL: ipcDir.appendingPathComponent("fallback"), urls: [])
            .testPrimary!
        expect(false, "initial acquireOrForward acquires primary ownership")
    }

    func connectRawControlSocket(_ path: String) -> Int32 {
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        var addr = sockaddr_un()
        addr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        addr.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8)
        withUnsafeMutableBytes(of: &addr.sun_path) { raw in
            for (i, b) in bytes.enumerated() { raw[i] = b }
        }
        _ = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        return fd
    }

    // Invocations arriving before applicationDidFinishLaunching buffer in order
    // behind initialURLs. The startup dialog stays closed.
    let ipcDelegate = AppDelegate(
        controller: ipcHarness.controller,
        initialURLs: [server.url("/one")],
        instanceGuard: primaryGuard,
        activateApplication: {}
    )
    let rawEarlyURL = connectRawControlSocket(deterministicSock)
    let earlyURLBytes = Array(server.url("/two").absoluteString.utf8)
    _ = Darwin.write(rawEarlyURL, earlyURLBytes, earlyURLBytes.count)
    _ = Darwin.shutdown(rawEarlyURL, SHUT_WR)

    let rawEarlyEmpty = connectRawControlSocket(deterministicSock)
    _ = Darwin.shutdown(rawEarlyEmpty, SHUT_WR)

    // Reading nak == 0 on a third connection serialized on the same accept queue
    // proves the two preceding connections are already queued in pendingBatches.
    let syncBarrierClient = connectRawControlSocket(deterministicSock)
    let badSyncByte: [UInt8] = [0xff]
    _ = Darwin.write(syncBarrierClient, badSyncByte, 1)
    _ = Darwin.shutdown(syncBarrierClient, SHUT_WR)
    var barrierNak: UInt8 = 9
    _ = Darwin.read(syncBarrierClient, &barrierNak, 1)
    Darwin.close(syncBarrierClient)
    expect(barrierNak == 0, "invalid UTF-8 on barrier connection returns nak 0")

    ipcDelegate.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    var earlyAck1: UInt8 = 0
    var earlyAck2: UInt8 = 0
    _ = Darwin.read(rawEarlyURL, &earlyAck1, 1)
    _ = Darwin.read(rawEarlyEmpty, &earlyAck2, 1)
    Darwin.close(rawEarlyURL)
    Darwin.close(rawEarlyEmpty)
    expect(earlyAck1 == 1 && earlyAck2 == 1 && ipcHarness.controller.windows.count == 2,
           "pendingBatches drain synchronously on setHandler and send ack 1")
    expect(ipcHarness.controller.windows[0].savedWindow?.url == server.url("/one")
           && ipcHarness.controller.windows[1].savedWindow?.url == server.url("/two")
           && !ipcHarness.controller.dialog.isVisible,
           "early CLI calls open after initialURLs and leave the startup dialog closed")

    // A stalled socket connection that never sends EOF does not block other CLI
    // invocations from forwarding URLs.
    let stalledClient = connectRawControlSocket(deterministicSock)
    let partialBytes = Array("https://example.com".utf8)
    _ = Darwin.write(stalledClient, partialBytes, partialBytes.count)

    var besideStalledForwarded = false
    DispatchQueue.global().async {
        let res = SingleInstanceGuard.acquireOrForward(
            stateURL: ipcStateURL,
            urls: [server.url("/three")],
            socketDirectory: shortSockDir
        )
        DispatchQueue.main.async {
            if case .forwarded = res { besideStalledForwarded = true }
        }
    }
    runMainLoop { besideStalledForwarded && ipcHarness.controller.windows.count == 3 }
    expect(besideStalledForwarded, "a stalled control-socket client does not block concurrent URL forwarding")

    // Forwarding through a symlinked state directory and a trailing-slash
    // socket directory reaches the same lock inode and control socket.
    let symlinkDir = ipcDir.appendingPathComponent("symlink-view")
    try FileManager.default.createSymbolicLink(atPath: symlinkDir.path, withDestinationPath: ipcDir.path)
    var symlinkForwarded = false
    DispatchQueue.global().async {
        let res = SingleInstanceGuard.acquireOrForward(
            stateURL: symlinkDir.appendingPathComponent("state"),
            urls: [server.url("/one")],
            socketDirectory: shortSockDir + "///"
        )
        DispatchQueue.main.async {
            if case .forwarded = res { symlinkForwarded = true }
        }
    }
    runMainLoop { symlinkForwarded && ipcHarness.controller.windows.count == 4 }
    expect(symlinkForwarded, "a symlinked state path resolves to the same primary control socket")

    var emptyInProcessForwarded = false
    DispatchQueue.global().async {
        let res = SingleInstanceGuard.acquireOrForward(
            stateURL: ipcStateURL,
            urls: [],
            socketDirectory: shortSockDir
        )
        DispatchQueue.main.async {
            if case .forwarded = res { emptyInProcessForwarded = true }
        }
    }
    runMainLoop { emptyInProcessForwarded }
    expect(emptyInProcessForwarded && ipcHarness.controller.windows.count == 4,
           "forwarding an empty URL list activates the primary instance with zero new windows")

    // Spawning the built WebWindow.app executable while another instance holds
    // the default socket directory forwards http:, about:blank, data:, and
    // nonexistent file: URLs to the primary and exits with status 0.
    let cliStateURL = ipcDir.appendingPathComponent("cli-state")
    let cliHarness = TestHarness(sessionStore: SessionStore(url: cliStateURL))
    guard case .primary(let cliGuard) = SingleInstanceGuard.acquireOrForward(stateURL: cliStateURL, urls: []) else {
        expect(false, "cli primary should acquire lock")
        exit(1)
    }
    let cliDelegate = AppDelegate(
        controller: cliHarness.controller,
        initialURLs: [],
        instanceGuard: cliGuard,
        activateApplication: {}
    )
    cliDelegate.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    cliHarness.controller.dialog.cancel()

    let missingLocalHTML = ipcDir.appendingPathComponent("missing-doc.html").path
    var cliForwardResult: (status: Int32, stdout: String, stderr: String)?
    DispatchQueue.global().async {
        let result = try? runBinary(
            [
                server.url("/two").absoluteString,
                "about:blank",
                "data:text/html,%3Cbody%20data-page=%22clidata%22%3EHi%3C/body%3E",
                missingLocalHTML,
            ],
            environment: ["WEBWINDOW_STATE": cliStateURL.path]
        )
        DispatchQueue.main.async {
            cliForwardResult = result
        }
    }
    runMainLoop { cliForwardResult != nil && cliHarness.controller.windows.count == 4 }
    expect(cliForwardResult?.status == 0,
           "running the built webwindow binary against an active instance forwards URLs and exits 0")
    waitForLoad(cliHarness.controller.windows[0], expectedMarker: "two")
    runMainLoop { cliHarness.controller.windows[1].completedLoads >= 1 }
    expect(cliHarness.controller.windows[1].savedWindow?.url == URL(string: "about:blank"),
           "forwarded about:blank opens in the active instance")
    waitForLoad(cliHarness.controller.windows[2], expectedMarker: "clidata")
    waitForErrorPage(cliHarness.controller.windows[3], count: 1, containing: "missing-doc.html")

    // Running the built webwindow binary with zero arguments reopens the Open
    // URL dialog when all windows on the active instance have been closed.
    cliHarness.closeAll()
    expect(!cliHarness.controller.dialog.isVisible, "all windows and the dialog are closed before empty CLI invocation")
    var cliEmptyResult: (status: Int32, stdout: String, stderr: String)?
    DispatchQueue.global().async {
        let result = try? runBinary([], environment: ["WEBWINDOW_STATE": cliStateURL.path])
        DispatchQueue.main.async {
            cliEmptyResult = result
        }
    }
    runMainLoop { cliEmptyResult != nil && cliHarness.controller.dialog.isVisible }
    expect(cliEmptyResult?.status == 0 && cliHarness.controller.dialog.isVisible,
           "running webwindow with no arguments activates the existing instance and reopens the dialog")

    // A client buffered on a primary that closes before handling receives ack 2.
    // A client receiving ack 2 acquires primary ownership on its second gate pass.
    let handoverStateURL = ipcDir.appendingPathComponent("handover-state")
    let handoverSock = testSocketPath(for: handoverStateURL, socketDirectory: shortSockDir)
    guard case .primary(let closingPrimary) = SingleInstanceGuard.acquireOrForward(
        stateURL: handoverStateURL,
        urls: [],
        socketDirectory: shortSockDir
    ) else {
        expect(false, "handover primary acquires lock")
        exit(1)
    }
    let bufferedBeforeClose = connectRawControlSocket(handoverSock)
    _ = Darwin.shutdown(bufferedBeforeClose, SHUT_WR)
    let handoverBarrier = connectRawControlSocket(handoverSock)
    _ = Darwin.write(handoverBarrier, badSyncByte, 1)
    _ = Darwin.shutdown(handoverBarrier, SHUT_WR)
    var hNak: UInt8 = 9
    _ = Darwin.read(handoverBarrier, &hNak, 1)
    Darwin.close(handoverBarrier)
    closingPrimary.close()
    var closeAck: UInt8 = 0
    _ = Darwin.read(bufferedBeforeClose, &closeAck, 1)
    Darwin.close(bufferedBeforeClose)
    expect(closeAck == 2, "closing a primary sends handover ack 2 to buffered pending clients")

    let fakeHandoverState = ipcDir.appendingPathComponent("fake-handover-state")
    let fakeHandoverLockFD = Darwin.open(fakeHandoverState.appendingPathExtension("lock").path, O_CREAT | O_RDWR, 0o600)
    let applyLock: (Int32, Int32) -> Int32 = flock
    _ = applyLock(fakeHandoverLockFD, LOCK_EX)
    let fakeHandoverSock = testSocketPath(for: fakeHandoverState, socketDirectory: shortSockDir)
    _ = Darwin.unlink(fakeHandoverSock)
    let fakeHandoverListen = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
    var fakeAddr = sockaddr_un()
    fakeAddr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
    fakeAddr.sun_family = sa_family_t(AF_UNIX)
    for (i, b) in Array(fakeHandoverSock.utf8).enumerated() {
        withUnsafeMutableBytes(of: &fakeAddr.sun_path) { $0[i] = b }
    }
    _ = withUnsafePointer(to: &fakeAddr) { ptr in
        ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Darwin.bind(fakeHandoverListen, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
        }
    }
    _ = Darwin.listen(fakeHandoverListen, 4)
    DispatchQueue.global().async {
        let client = Darwin.accept(fakeHandoverListen, nil, nil)
        if client >= 0 {
            var buf = [UInt8](repeating: 0, count: 64)
            _ = Darwin.read(client, &buf, buf.count)
            Darwin.close(fakeHandoverListen)
            _ = Darwin.unlink(fakeHandoverSock)
            Darwin.close(fakeHandoverLockFD)
            var handoverByte: UInt8 = 2
            _ = Darwin.write(client, &handoverByte, 1)
            Darwin.close(client)
        }
    }
    if case .primary(let replacement) = SingleInstanceGuard.acquireOrForward(
        stateURL: fakeHandoverState,
        urls: [server.url("/one")],
        socketDirectory: shortSockDir
    ) {
        replacement.close()
    } else {
        expect(false, "a client receiving handover ack 2 acquires primary ownership on retry")
    }

    // A primary process that drops the accepted client socket with EOF while
    // releasing its lock also hands over primary ownership on retry.
    let eofHandoverState = ipcDir.appendingPathComponent("eof-handover-state")
    let eofHandoverLockFD = Darwin.open(eofHandoverState.appendingPathExtension("lock").path, O_CREAT | O_RDWR, 0o600)
    _ = applyLock(eofHandoverLockFD, LOCK_EX)
    let eofHandoverSock = testSocketPath(for: eofHandoverState, socketDirectory: shortSockDir)
    _ = Darwin.unlink(eofHandoverSock)
    let eofHandoverListen = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
    var eofAddr = sockaddr_un()
    eofAddr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
    eofAddr.sun_family = sa_family_t(AF_UNIX)
    for (i, b) in Array(eofHandoverSock.utf8).enumerated() {
        withUnsafeMutableBytes(of: &eofAddr.sun_path) { $0[i] = b }
    }
    _ = withUnsafePointer(to: &eofAddr) { ptr in
        ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Darwin.bind(eofHandoverListen, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
        }
    }
    _ = Darwin.listen(eofHandoverListen, 4)
    DispatchQueue.global().async {
        let client = Darwin.accept(eofHandoverListen, nil, nil)
        if client >= 0 {
            var buf = [UInt8](repeating: 0, count: 64)
            _ = Darwin.read(client, &buf, buf.count)
            Darwin.close(eofHandoverListen)
            _ = Darwin.unlink(eofHandoverSock)
            Darwin.close(eofHandoverLockFD)
            Darwin.close(client)
        }
    }
    if case .primary(let eofReplacement) = SingleInstanceGuard.acquireOrForward(
        stateURL: eofHandoverState,
        urls: [],
        socketDirectory: shortSockDir
    ) {
        eofReplacement.close()
    } else {
        expect(false, "a client seeing EOF after the peer releases its lock acquires primary ownership")
    }

    _ = cliDelegate.applicationShouldTerminate(app)
    cliDelegate.applicationWillTerminate(Notification(name: NSApplication.willTerminateNotification))
    cliHarness.closeAll()

    // Non-UTF-8 and schemeless socket payloads return nak 0.
    // openIncomingURLs ignores URLs that have no scheme.
    let badUTF8Client = connectRawControlSocket(deterministicSock)
    let invalidPayload: [UInt8] = [0xff, 0xfe]
    _ = Darwin.write(badUTF8Client, invalidPayload, invalidPayload.count)
    _ = Darwin.shutdown(badUTF8Client, SHUT_WR)
    var nak1: UInt8 = 9
    _ = Darwin.read(badUTF8Client, &nak1, 1)
    Darwin.close(badUTF8Client)
    expect(nak1 == 0, "control socket rejects non-UTF-8 payloads with a zero acknowledgement byte")

    let schemelessClient = connectRawControlSocket(deterministicSock)
    let schemelessBytes = Array("noscheme/relative".utf8)
    _ = Darwin.write(schemelessClient, schemelessBytes, schemelessBytes.count)
    _ = Darwin.shutdown(schemelessClient, SHUT_WR)
    var nak2: UInt8 = 9
    _ = Darwin.read(schemelessClient, &nak2, 1)
    Darwin.close(schemelessClient)
    expect(nak2 == 0, "control socket rejects schemeless URL strings")

    let beforeSchemelessCount = ipcHarness.controller.windows.count
    ipcDelegate.openIncomingURLs([URL(string: "relative/path")!])
    expect(ipcHarness.controller.windows.count == beforeSchemelessCount,
           "openIncomingURLs ignores URLs with no scheme")

    // Payloads larger than 1 MiB return nak 0.
    // Closing the primary sends handover ack 2 to any open stalled client.
    let oversizeClient = connectRawControlSocket(deterministicSock)
    let oversizeChunk = [UInt8](repeating: 0x61, count: 1_048_577)
    _ = Darwin.write(oversizeClient, oversizeChunk, oversizeChunk.count)
    var oversizeNak: UInt8 = 9
    _ = Darwin.read(oversizeClient, &oversizeNak, 1)
    Darwin.close(oversizeClient)
    expect(oversizeNak == 0, "control socket disconnects clients exceeding 1 MiB with nak 0")

    _ = ipcDelegate.applicationShouldTerminate(app)
    var stalledCloseAck: UInt8 = 0
    _ = Darwin.read(stalledClient, &stalledCloseAck, 1)
    Darwin.close(stalledClient)
    expect(stalledCloseAck == 2, "closing the primary cancels active in-progress client sockets with ack 2")
    ipcHarness.closeAll()

    let fileBlockingSocketDir = "\(shortSockDir)/not-a-dir"
    try Data("x".utf8).write(to: URL(fileURLWithPath: fileBlockingSocketDir))
    if case .failed(let badDirMsg) = SingleInstanceGuard.acquireOrForward(
        stateURL: ipcDir.appendingPathComponent("bad-sockdir-state"),
        urls: [],
        socketDirectory: fileBlockingSocketDir
    ) {
        expect(badDirMsg.contains("cannot secure socket directory"),
               "a regular file at socketDirectory fails directory verification in startPrimary")
    } else {
        expect(false, "a regular file at socketDirectory fails loudly")
    }
    let overlongDir = "/tmp/" + String(repeating: "w", count: 120)
    defer { try? FileManager.default.removeItem(atPath: overlongDir) }
    if case .failed = SingleInstanceGuard.acquireOrForward(
        stateURL: ipcDir.appendingPathComponent("long-sockdir-state"),
        urls: [],
        socketDirectory: overlongDir
    ) {
    } else {
        expect(false, "an overly long Unix socket path fails loudly")
    }

    // Lock-open, unconnectable-socket, and peer-rejection error paths report
    // explicit diagnostics and exit non-zero.
    let dirAsGateState = ipcDir.appendingPathComponent("dir-gate-state")
    try FileManager.default.createDirectory(at: dirAsGateState.appendingPathExtension("gate"), withIntermediateDirectories: true)
    if case .failed = SingleInstanceGuard.acquireOrForward(stateURL: dirAsGateState, urls: [], socketDirectory: shortSockDir) {
    } else {
        expect(false, "a directory at state.gate fails loudly")
    }
    let dirAsLockState = ipcDir.appendingPathComponent("dir-lock-state")
    try FileManager.default.createDirectory(at: dirAsLockState.appendingPathExtension("lock"), withIntermediateDirectories: true)
    if case .failed = SingleInstanceGuard.acquireOrForward(stateURL: dirAsLockState, urls: [], socketDirectory: shortSockDir) {
    } else {
        expect(false, "a directory at state.lock fails loudly")
    }

    let heldLockState = ipcDir.appendingPathComponent("held-lock-state")
    let heldLockURL = heldLockState.appendingPathExtension("lock")
    let heldFD = Darwin.open(heldLockURL.path, O_CREAT | O_RDWR, 0o600)
    let lockFn: (Int32, Int32) -> Int32 = flock
    _ = lockFn(heldFD, LOCK_EX)
    if case .failed(let deadMsg) = SingleInstanceGuard.acquireOrForward(stateURL: heldLockState, urls: [], socketDirectory: shortSockDir) {
        expect(deadMsg.contains("cannot connect"), "unconnectable control socket reports connection failure")
    } else {
        expect(false, "unconnectable control socket fails loudly")
    }
    let deadCLI = try runBinary(["https://example.com"], environment: ["WEBWINDOW_STATE": heldLockState.path])
    expect(deadCLI.status == 1 && deadCLI.stderr.contains("cannot connect"),
           "webwindow exits with status 1 and a diagnostic when a locked instance socket cannot connect")

    let rejectSock = testSocketPath(for: heldLockState, socketDirectory: shortSockDir)
    _ = Darwin.unlink(rejectSock)
    let rejectListen = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
    var rejectAddr = sockaddr_un()
    rejectAddr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
    rejectAddr.sun_family = sa_family_t(AF_UNIX)
    let rejectBytes = Array(rejectSock.utf8)
    withUnsafeMutableBytes(of: &rejectAddr.sun_path) { raw in
        for (i, b) in rejectBytes.enumerated() { raw[i] = b }
    }
    _ = withUnsafePointer(to: &rejectAddr) { ptr in
        ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Darwin.bind(rejectListen, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
        }
    }
    _ = Darwin.listen(rejectListen, 4)
    DispatchQueue.global().async {
        let client = Darwin.accept(rejectListen, nil, nil)
        Darwin.close(rejectListen)
        _ = Darwin.unlink(rejectSock)
        if client >= 0 {
            var buf = [UInt8](repeating: 0, count: 64)
            _ = Darwin.read(client, &buf, buf.count)
            var nak: UInt8 = 0
            _ = Darwin.write(client, &nak, 1)
            Darwin.close(client)
        }
    }
    if case .failed(let rejectMsg) = SingleInstanceGuard.acquireOrForward(
        stateURL: heldLockState,
        urls: [URL(string: "https://example.com")!],
        socketDirectory: shortSockDir
    ) {
        expect(rejectMsg.contains("rejected"), "a zero acknowledgement byte reports peer rejection")
    } else {
        expect(false, "a rejecting peer socket fails loudly")
    }

    let doubleHandoverListen = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
    _ = withUnsafePointer(to: &rejectAddr) { ptr in
        ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Darwin.bind(doubleHandoverListen, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
        }
    }
    _ = Darwin.listen(doubleHandoverListen, 4)
    DispatchQueue.global().async {
        for pass in 0..<2 {
            let client = Darwin.accept(doubleHandoverListen, nil, nil)
            if pass == 1 {
                Darwin.close(doubleHandoverListen)
                _ = Darwin.unlink(rejectSock)
            }
            if client >= 0 {
                var handoverByte: UInt8 = 2
                _ = Darwin.write(client, &handoverByte, 1)
                Darwin.close(client)
            }
        }
    }
    if case .failed(let coordMsg) = SingleInstanceGuard.acquireOrForward(
        stateURL: heldLockState,
        urls: [URL(string: "https://example.com/" + String(repeating: "a", count: 300_000))!],
        socketDirectory: shortSockDir
    ) {
        expect(coordMsg.contains("cannot coordinate"), "exhausting both handover passes reports coordination failure")
    } else {
        expect(false, "exhausting both handover passes fails loudly")
    }
    Darwin.close(heldFD)

    // Built bundle metadata and AppIcon.icns resource checks.
    struct BundleInfo: Decodable {
        let CFBundleIconFile: String?
    }
    let expectedIconName = "AppIcon"
    let contentsURL = binaryURL.deletingLastPathComponent().deletingLastPathComponent()
    let plistURL = contentsURL.appendingPathComponent("Info.plist")
    let bundleInfo = try PropertyListDecoder().decode(BundleInfo.self, from: Data(contentsOf: plistURL))
    expect(bundleInfo.CFBundleIconFile == expectedIconName,
           "Contents/Info.plist sets CFBundleIconFile to AppIcon")

    let icnsURL = contentsURL.appendingPathComponent("Resources/\(expectedIconName).icns")
    expect(FileManager.default.fileExists(atPath: icnsURL.path),
           "WebWindow.app bundles Contents/Resources/AppIcon.icns")
    let bundledIcon = NSImage(contentsOf: icnsURL)
    let repWidths = Set(bundledIcon?.representations.map(\.pixelsWide) ?? [])
    expect(repWidths.isSuperset(of: [16, 32, 128, 256, 512, 1024]),
           "AppIcon.icns includes standard Retina and 1x icon representations from 16 to 1024 pixels")

    let iconsetDir = FileManager.default.temporaryDirectory
        .appendingPathComponent("webwindow-iconset-\(ProcessInfo.processInfo.globallyUniqueString).iconset", isDirectory: true)
    defer { try? FileManager.default.removeItem(at: iconsetDir) }
    try writeAppIconset(to: iconsetDir)
    let writtenFiles = (try? FileManager.default.contentsOfDirectory(atPath: iconsetDir.path)) ?? []
    expect(writtenFiles.count == 10 && writtenFiles.contains("icon_512x512@2x.png"),
           "writeAppIconset writes all ten standard macOS iconset PNG files")
    let icon16 = NSBitmapImageRep(data: try Data(contentsOf: iconsetDir.appendingPathComponent("icon_16x16.png")))
    let icon128 = NSBitmapImageRep(data: try Data(contentsOf: iconsetDir.appendingPathComponent("icon_128x128.png")))
    expect(icon16?.pixelsWide == 16 && icon16?.pixelsHigh == 16,
           "icon_16x16.png renders at 16 by 16 pixels")
    expect(icon128?.pixelsWide == 128 && icon128?.pixelsHigh == 128,
           "icon_128x128.png renders at 128 by 128 pixels")
    expect((icon128?.colorAt(x: 0, y: 0)?.alphaComponent ?? 1) == 0,
           "outer corners outside the rounded icon margin stay transparent")
    expect((icon128?.colorAt(x: 64, y: 64)?.alphaComponent ?? 0) > 0.95,
           "interior pixels inside the rounded icon render opaque")
}

// MARK: - Session persistence, format validation, screen clamping, and window restoration

extension InstanceAcquisition {
    var testPrimary: SingleInstanceGuard? {
        if case .primary(let instance) = self { return instance }
        return nil
    }
}

extension SavedWindow {
    init(url: URL, frame: NSRect, fullScreen: Bool = false, pageZoom: CGFloat = 1.0) {
        self = SavedWindow(persisting: url, frame: frame, fullScreen: fullScreen, pageZoom: pageZoom)!
    }
}

do {
    let laptopScreen = NSRect(x: 0, y: 0, width: 1440, height: 900)
    let externalScreen = NSRect(x: 1440, y: 0, width: 2560, height: 1440)
    let leftNegativeScreen = NSRect(x: -1920, y: -240, width: 1920, height: 1080)
    let normalRect = NSRect(x: 140, y: 160, width: 640, height: 480)
    expect(clampRestoredFrame(normalRect, visibleFrames: [laptopScreen, externalScreen]) == normalRect,
           "a saved frame visible on the primary screen keeps its exact coordinates")
    let negativeRect = NSRect(x: -1500, y: -120, width: 800, height: 600)
    expect(clampRestoredFrame(negativeRect, visibleFrames: [laptopScreen, leftNegativeScreen]) == negativeRect,
           "a saved frame on a negative-coordinate secondary screen keeps its exact coordinates")
    let externalRect = NSRect(x: 2200, y: 300, width: 900, height: 700)
    expect(clampRestoredFrame(externalRect, visibleFrames: [laptopScreen, externalScreen]) == externalRect,
           "a saved frame visible on a connected external screen keeps its exact coordinates")
    let rescued = clampRestoredFrame(externalRect, visibleFrames: [laptopScreen])
    expect(laptopScreen.contains(rescued) && rescued.size == externalRect.size,
           "a saved frame from a disconnected screen moves onto the primary screen")
    let unreachableTitleBar = NSRect(x: 200, y: 860, width: 800, height: 600)
    let clampedTitleBar = clampRestoredFrame(unreachableTitleBar, visibleFrames: [laptopScreen])
    expect(clampedTitleBar.maxY <= laptopScreen.maxY,
           "a window whose title bar sat on a disconnected upper display moves down so its title bar is reachable")
    let externalHighTitleBar = NSRect(x: 1800, y: 1000, width: 800, height: 500)
    let clampedExternal = clampRestoredFrame(externalHighTitleBar, visibleFrames: [laptopScreen, externalScreen])
    expect(externalScreen.contains(clampedExternal),
           "a window on a connected secondary screen whose title bar exceeds maxY clamps within that secondary screen")
    let straddlingBoth = NSRect(x: 1340, y: 850, width: 800, height: 650)
    let clampedStraddling = clampRestoredFrame(straddlingBoth, visibleFrames: [laptopScreen, externalScreen])
    expect(externalScreen.contains(clampedStraddling),
           "a window overlapping two screens with an unreachable title bar clamps onto the screen with greater overlap")
    let tiny = clampRestoredFrame(NSRect(x: 100, y: 100, width: 20, height: 10), visibleFrames: [laptopScreen])
    expect(tiny.width == 200 && tiny.height == 150,
           "undersized saved frames expand to the 200 by 150 minimum size")
    let narrowPrimary = NSRect(x: 50, y: 60, width: 120, height: 100)
    let narrowClamped = clampRestoredFrame(externalRect, visibleFrames: [narrowPrimary])
    expect(narrowClamped.origin == narrowPrimary.origin,
           "clamping onto a screen smaller than the minimum window size pins the origin to the screen origin")
    expect(clampRestoredFrame(externalRect, visibleFrames: []) == externalRect,
           "empty screen lists leave positive saved coordinates unchanged")

    // Forward- and backward-compatible record decoding and loud rejection of invalid state.
    let forwardCompatible = Data((
        "future_header\tflag=1\n" +
        "window\tx=-1500\ty=-120\twidth=500\theight=400\turl=https://example.com/a?mode=full&x=1#sec\tfutureField=dev👩‍💻team\tcombining=\u{0301}mark\n" +
        "window\tx=10\ty=20\twidth=300\theight=250\tfullScreen=true\tpageZoom=99.0\turl=about:blank\n" +
        "window\tx=10\ty=20\twidth=300\theight=250\tpageZoom=0.05\turl=file:///tmp/doc.html\n"
    ).utf8)
    let decodedCompat = try decodeSavedWindows(forwardCompatible)
    expect(decodedCompat == [
        SavedWindow(url: URL(string: "https://example.com/a?mode=full&x=1#sec")!,
                    frame: NSRect(x: -1500, y: -120, width: 500, height: 400),
                    fullScreen: false,
                    pageZoom: 1.0),
        SavedWindow(url: URL(string: "about:blank")!,
                    frame: NSRect(x: 10, y: 20, width: 300, height: 250),
                    fullScreen: true,
                    pageZoom: 99.0),
        SavedWindow(url: URL(fileURLWithPath: "/tmp/doc.html"),
                    frame: NSRect(x: 10, y: 20, width: 300, height: 250),
                    fullScreen: false,
                    pageZoom: 0.05),
    ], "omitted fields use defaults, unknown records and fields are ignored, and positive zoom values round-trip verbatim")

    expect(try decodeSavedWindows(encodeSavedWindows(decodedCompat)) == decodedCompat,
           "encoding and decoding saved windows round-trips every field")

    expect((try? decodeSavedWindows(Data([0xff, 0xfe]))) == nil,
           "non-UTF-8 bytes are rejected")

    expect(try decodeSavedWindows(Data()).isEmpty, "an empty state file decodes to zero windows")

    for badRecord in [
        "corrupt_line_without_tabs\n",
        "future_header\tflag=1\r\nwindow\tx=0\ty=0\twidth=400\theight=300\turl=https://example.com\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=https://example.com",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=https://example.com\n\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=https://example.com/\rprofile\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=https://example.com/\rextra\tk=1\n",
        "window\tx=1e308\ty=0\twidth=1e308\theight=300\turl=https://example.com\n",
        "bad-kind\tx=0\ty=0\twidth=400\theight=300\turl=https://example.com\n",
        "window\tx=0\ty=0\twidth=400\theight=300\tmissing_equals\turl=https://example.com\n",
        "window\tx=0\ty=0\twidth=400\theight=300\tbad-key=1\turl=https://example.com\n",
        "window\tx=0\tx=1\ty=0\twidth=400\theight=300\turl=https://example.com\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=noscheme\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=https://example.com/\u{0007}\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=mailto:bad@example.com\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=javascript:alert(1)\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=blob:https://example.com/id\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=data:text/html,hi\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=https://\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=http://-badhost.com/\n",
        "window\tx=0\ty=0\twidth=400\theight=300\turl=file://remote.example.com/a.html\n",
        "window\tx=0\ty=0\twidth=0\theight=300\turl=https://example.com\n",
        "window\tx=abc\ty=0\twidth=400\theight=300\turl=https://example.com\n",
        "window\tx=0\ty=0\twidth=400\theight=-10\turl=https://example.com\n",
        "window\tx=0\ty=0\twidth=400\theight=300\tfullScreen=maybe\turl=https://example.com\n",
        "window\tx=0\ty=0\twidth=400\theight=300\tpageZoom=0\turl=https://example.com\n",
        "window\tx=0\ty=0\twidth=400\theight=300\tpageZoom=1000\turl=https://example.com\n",
        "window\tx=-1500000\ty=0\twidth=400\theight=300\turl=https://example.com\n",
        "window\tx=0\ty=0\twidth=400\theight=300\tpageZoom=nan\turl=https://example.com\n",
    ] {
        let accepted = (try? decodeSavedWindows(Data(badRecord.utf8))) != nil
        expect(!accepted, "invalid saved window record is rejected: \(badRecord)")
    }
    expect(SavedWindow(persisting: URL(string: "https://example.com")!,
                       frame: NSRect(x: 1e308, y: 0, width: 1e308, height: 300)) == nil,
           "SavedWindow(persisting:) rejects frames whose maxX overflows to infinity")
}

do {
    let tempDir = FileManager.default.temporaryDirectory
        .appendingPathComponent("webwindow-session-\(ProcessInfo.processInfo.globallyUniqueString)", isDirectory: true)
    try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: tempDir) }

    let stateFile = tempDir.appendingPathComponent("state")
    let problemLock = NSLock()
    var problems: [String] = []
    let recordProblem: (String) -> Void = { message in
        problemLock.withLock { problems.append(message) }
    }

    // A first-time corrupt state file moves aside to state.unreadable when no
    // previous backup exists. Replacing an existing state.unreadable backup
    // preserves the latest unreadable bytes.
    let unreadableURL = stateFile.appendingPathExtension("unreadable")
    try Data("first-corrupt-bytes".utf8).write(to: stateFile)
    let firstCorruptStore = SessionStore(url: stateFile, onProblem: recordProblem)
    expect(firstCorruptStore.load().isEmpty, "first-time corrupt state file loads as an empty window list")
    expect(!FileManager.default.fileExists(atPath: stateFile.path),
           "first-time corrupt state file is moved out of the active path")
    expect((try? String(contentsOf: unreadableURL, encoding: .utf8)) == "first-corrupt-bytes",
           "first-time corrupt state creates state.unreadable with the unreadable bytes")

    try Data("corrupt-line-without-tabs".utf8).write(to: stateFile)
    let corruptStore = SessionStore(url: stateFile, onProblem: recordProblem)
    expect(corruptStore.load().isEmpty, "subsequent corrupt state file loads as an empty window list")
    expect(problems.count == 2 && problems[1].contains("state.unreadable"),
           "corrupt state file reports that it was moved aside")
    expect((try? String(contentsOf: unreadableURL, encoding: .utf8)) == "corrupt-line-without-tabs",
           "state.unreadable replaces an older backup with the latest unreadable bytes")

    // Default SessionStore diagnostic handler writes webwindow-prefixed lines to its FileHandle.
    let dirForDefault = tempDir.appendingPathComponent("default-err-dir", isDirectory: true)
    try FileManager.default.createDirectory(at: dirForDefault, withIntermediateDirectories: true)
    let errPipe = Pipe()
    _ = SessionStore(url: dirForDefault, diagnosticHandle: errPipe.fileHandleForWriting).load()
    try errPipe.fileHandleForWriting.close()
    let errText = String(decoding: errPipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
    expect(errText.contains("webwindow: cannot read"),
           "default SessionStore diagnostic handler writes webwindow-prefixed lines")

    // Read, move-aside, and write errors report diagnostics through onProblem.
    let dirAsState = tempDir.appendingPathComponent("dir-state", isDirectory: true)
    try FileManager.default.createDirectory(at: dirAsState, withIntermediateDirectories: true)
    var ioProblems: [String] = []
    let unwriteableAfterReadErrorStore = SessionStore(url: dirAsState, onProblem: { ioProblems.append($0) })
    expect(unwriteableAfterReadErrorStore.load().isEmpty,
           "unreadable directory at state path returns an empty window list")
    expect(ioProblems.count == 1 && ioProblems[0].contains("cannot read"),
           "non-ENOENT read error is reported through onProblem")
    unwriteableAfterReadErrorStore.save([SavedWindow(url: server.url("/one"), frame: NSRect(x: 0, y: 0, width: 300, height: 200))])
    unwriteableAfterReadErrorStore.flush()
    expect(ioProblems.count == 1, "a store whose non-ENOENT read failed skips subsequent overwrites")

    let lockedDir = tempDir.appendingPathComponent("locked", isDirectory: true)
    try FileManager.default.createDirectory(at: lockedDir, withIntermediateDirectories: true)
    let lockedState = lockedDir.appendingPathComponent("state")
    let lockedAside = lockedState.appendingPathExtension("unreadable")
    try Data("keep-existing-backup".utf8).write(to: lockedAside)
    try Data("corrupt-locked".utf8).write(to: lockedState)
    try FileManager.default.setAttributes([.posixPermissions: 0o555], ofItemAtPath: lockedDir.path)
    defer { try? FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: lockedDir.path) }
    let lockedStore = SessionStore(url: lockedState, onProblem: { ioProblems.append($0) })
    expect(lockedStore.load().isEmpty,
           "corrupt state in a read-only directory returns an empty window list")
    expect(ioProblems.count == 2 && ioProblems[1].contains("moving aside failed"),
           "failure to move corrupt state aside is reported through onProblem")
    expect((try? String(contentsOf: lockedAside, encoding: .utf8)) == "keep-existing-backup",
           "a failed move-aside leaves any pre-existing state.unreadable backup intact")
    let readOnlyWriteStore = SessionStore(url: lockedDir.appendingPathComponent("uncreatable"), onProblem: { ioProblems.append($0) })
    readOnlyWriteStore.save([SavedWindow(url: server.url("/one"), frame: NSRect(x: 10, y: 10, width: 300, height: 200))])
    readOnlyWriteStore.flush()
    expect(ioProblems.count == 3 && ioProblems[2].contains("cannot save window state"),
           "temporary file creation failure in a read-only directory is reported through onProblem")
    try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: lockedDir.path)
    lockedStore.save([SavedWindow(url: server.url("/one"), frame: NSRect(x: 10, y: 10, width: 300, height: 200))])
    lockedStore.flush()
    expect((try? String(contentsOf: lockedState, encoding: .utf8)) == "corrupt-locked",
           "a store whose corrupt state could not be moved aside skips subsequent overwrites")

    let blockerFile = tempDir.appendingPathComponent("blocker")
    try Data("file".utf8).write(to: blockerFile)
    let blockedStore = SessionStore(
        url: blockerFile.appendingPathComponent("state"),
        onProblem: { ioProblems.append($0) }
    )
    blockedStore.save([SavedWindow(url: server.url("/one"), frame: NSRect(x: 10, y: 10, width: 300, height: 200))])
    blockedStore.flush()
    expect(ioProblems.count == 4 && ioProblems[3].contains("cannot save window state"),
           "write failures in SessionStore.drain are reported through onProblem")

    let dirDestinationStore = SessionStore(url: dirAsState, onProblem: { ioProblems.append($0) })
    dirDestinationStore.save([SavedWindow(url: server.url("/one"), frame: NSRect(x: 10, y: 10, width: 300, height: 200))])
    dirDestinationStore.flush()
    expect(ioProblems.count == 5 && ioProblems[4].contains("cannot save window state"),
           "atomic rename failure onto a directory path is reported through onProblem")

    // Consecutive background saves coalesce on the SessionStore serial queue.
    let directStore = SessionStore(url: stateFile, onProblem: recordProblem)
    let firstBatch = [SavedWindow(url: server.url("/one"), frame: NSRect(x: 10, y: 20, width: 400, height: 300))]
    let secondBatch = [SavedWindow(url: server.url("/two"), frame: NSRect(x: 30, y: 40, width: 500, height: 350))]
    directStore.save(firstBatch)
    directStore.save(secondBatch)
    directStore.flush()
    expect(SessionStore(url: stateFile, onProblem: recordProblem).load() == secondBatch,
           "rapid consecutive save calls coalesce and persist the latest window list")

    // Terminating a controller before restoreSavedSession() runs leaves the
    // existing state file on disk untouched.
    let untouchedHarness = TestHarness(sessionStore: SessionStore(url: stateFile, onProblem: recordProblem))
    untouchedHarness.controller.prepareForTermination()
    expect(SessionStore(url: stateFile, onProblem: recordProblem).load() == secondBatch,
           "terminating before session restoration leaves the saved state file intact")
    try FileManager.default.removeItem(at: stateFile)

    // Run 1: open persistable windows alongside transient and invalid-host
    // windows, move and resize them, change zoom and URL, enter full screen,
    // reorder the window stack, and quit cleanly.
    let store1 = SessionStore(url: stateFile, onProblem: recordProblem)
    let harness1 = TestHarness(sessionStore: store1)
    let delegate1 = AppDelegate(controller: harness1.controller, initialURLs: [])
    delegate1.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    expect(harness1.controller.dialog.isVisible, "first launch with no saved windows opens the Open URL dialog")
    harness1.controller.dialog.cancel()

    let winA = harness1.controller.openWindow(url: server.url("/one"), fullScreen: false)
    waitForLoad(winA, expectedMarker: "one")
    let frameA = NSRect(x: 140, y: 160, width: 640, height: 480)
    winA.window.setFrame(frameA, display: false)
    winA.windowDidMove(Notification(name: NSWindow.didMoveNotification, object: winA.window))
    winA.windowDidResize(Notification(name: NSWindow.didResizeNotification, object: winA.window))
    winA.zoomPageIn(nil)
    winA.zoomPageIn(nil)
    winA.zoomPageIn(nil)
    expect(winA.webView.pageZoom == 1.5, "window A is zoomed to 1.5")
    _ = evaluateJS("history.pushState({}, '', '/two')", in: winA.webView)
    runMainLoop { winA.webView.url == server.url("/two") }

    let winB = harness1.controller.openWindow(url: server.url("/three"), fullScreen: false)
    waitForLoad(winB, expectedMarker: "three")
    let frameB = NSRect(x: 260, y: 220, width: 720, height: 540)
    winB.window.setFrame(frameB, display: false)
    winB.windowDidMove(Notification(name: NSWindow.didMoveNotification, object: winB.window))
    winB.windowDidResize(Notification(name: NSWindow.didResizeNotification, object: winB.window))
    winB.zoomPageOut(nil)
    winB.zoomPageOut(nil)
    expect(winB.webView.pageZoom == 0.8, "window B is zoomed to 0.8")
    harness1.enterFullScreen(winB)
    winB.window.setFrame(NSRect(x: 0, y: 0, width: 1728, height: 1117), display: false)
    winB.windowDidResize(Notification(name: NSWindow.didResizeNotification, object: winB.window))
    expect(winB.windowedFrame == frameB, "entering full screen preserves the pre-fullscreen windowed frame")

    // Transient data:, blob:, document.write popup, and invalid-host error
    // windows are omitted from persisted session state.
    let dataWin = harness1.controller.openWindow(
        url: URL(string: "data:text/html,%3Cbody%20data-page=%22inline%22%3EHi%3C/body%3E")!
    )
    waitForLoad(dataWin, expectedMarker: "inline")
    expect(dataWin.savedWindow == nil, "data: URL windows are excluded from persisted session state")

    // A cancelled redirect from a data: document to an external scheme reverts
    // the provisional http: URL in persisted state. Stopping an in-place
    // navigation keeps the data: document active.
    let mailCountBefore = harness1.externalURLs.count
    _ = evaluateJS("window.location.href = '\(server.url("/redirect-mailto").absoluteString)'", in: dataWin.webView)
    runMainLoop { harness1.externalURLs.count == mailCountBefore + 1 }
    expect(dataWin.savedWindow == nil,
           "cancelled external redirect from a data: document does not leave a stale http: URL persisted")
    _ = evaluateJS("window.location.href = '\(server.url("/hold").absoluteString)'", in: dataWin.webView)
    runMainLoop { server.heldClientCount >= 1 }
    dataWin.webView.stopLoading()
    runMainLoop { !dataWin.webView.isLoading }
    server.closeHeldClients()
    expect(dataWin.savedWindow == nil && dataWin.window.title.hasPrefix("data:"),
           "stopping an in-place navigation on a data: window leaves savedWindow nil and keeps the data: title")

    // An explicit about:blank window reverts to about:blank when an in-place
    // redirect to an external scheme or a provisional load is cancelled.
    let blankWin = harness1.controller.openWindow(url: URL(string: "about:blank")!)
    runMainLoop { blankWin.completedLoads >= 1 }
    let blankMailBefore = harness1.externalURLs.count
    _ = evaluateJS("window.location.href = '\(server.url("/redirect-mailto").absoluteString)'", in: blankWin.webView)
    runMainLoop { harness1.externalURLs.count == blankMailBefore + 1 }
    expect(blankWin.savedWindow?.url == URL(string: "about:blank")! && blankWin.window.title == "about:blank",
           "cancelled external redirect on an explicit about:blank window reverts savedWindow and title to about:blank")
    _ = evaluateJS("window.location.href = '\(server.url("/hold").absoluteString)'", in: blankWin.webView)
    runMainLoop { server.heldClientCount >= 1 }
    blankWin.webView.stopLoading()
    runMainLoop { !blankWin.webView.isLoading }
    server.closeHeldClients()
    expect(blankWin.savedWindow?.url == URL(string: "about:blank")! && blankWin.window.title == "about:blank",
           "stopping an in-place provisional load on an explicit about:blank window keeps savedWindow and title at about:blank")
    blankWin.window.close()

    let winCountBeforeBlob = harness1.controller.windows.count
    _ = evaluateJS(
        """
        const blob = new Blob(['<!doctype html><html><body data-page="blobdoc">Blob</body></html>'], {type: 'text/html'});
        window.open(URL.createObjectURL(blob), '_blank');
        """,
        in: winA.webView
    )
    runMainLoop { harness1.controller.windows.count == winCountBeforeBlob + 1 }
    let blobWin = harness1.controller.windows.last!
    waitForLoad(blobWin, expectedMarker: "blobdoc")
    expect(blobWin.savedWindow == nil, "blob: URL windows are excluded from persisted session state")

    let helperOneWin = harness1.controller.openWindow(url: server.url("/one"))
    waitForLoad(helperOneWin, expectedMarker: "one")
    let winCountBeforeWritten = harness1.controller.windows.count
    _ = evaluateJS("document.getElementById('written').click()", in: helperOneWin.webView)
    runMainLoop { harness1.controller.windows.count == winCountBeforeWritten + 1 }
    let writtenWin = harness1.controller.windows.last!
    waitForLoad(writtenWin, expectedMarker: "written")
    expect(writtenWin.savedWindow == nil, "unnavigated document.write about:blank popups are excluded from persisted session state")

    // Stopping an in-place load or redirecting to an external scheme inside a
    // document.write popup keeps the popup open and excluded from saved state.
    _ = evaluateJS("window.location.href = '\(server.url("/hold").absoluteString)'", in: writtenWin.webView)
    runMainLoop { server.heldClientCount >= 1 }
    writtenWin.webView.stopLoading()
    runMainLoop { !writtenWin.webView.isLoading }
    server.closeHeldClients()
    expect(writtenWin.savedWindow == nil && writtenWin.window.title == "Written Popup",
           "stopping an in-place load on a document.write popup leaves savedWindow nil")
    let writtenMailBefore = harness1.externalURLs.count
    _ = evaluateJS("window.location.href = '\(server.url("/redirect-mailto").absoluteString)'", in: writtenWin.webView)
    runMainLoop { harness1.externalURLs.count == writtenMailBefore + 1 }
    expect(harness1.controller.windows.contains(where: { $0 === writtenWin }) && writtenWin.savedWindow == nil,
           "an HTTP redirect to mailto: inside a document.write popup keeps the popup open with savedWindow nil")

    // Same-document fragment updates and history.back() traversals update
    // savedWindow while keeping Reload Page enabled and external redirects active.
    let helperReloadItem = NSMenuItem(title: "Reload Page", action: #selector(BrowserWindow.reloadPage(_:)), keyEquivalent: "r")
    _ = evaluateJS("window.location.hash = '#details'", in: helperOneWin.webView)
    runMainLoop { helperOneWin.savedWindow?.url == URL(string: server.url("/one").absoluteString + "#details") }
    _ = evaluateJS("window.location.hash = '#details'", in: helperOneWin.webView)
    _ = evaluateJS("history.back()", in: helperOneWin.webView)
    runMainLoop { helperOneWin.savedWindow?.url == server.url("/one") }
    expect(helperOneWin.validateMenuItem(helperReloadItem),
           "same-document history.back() after a fragment change keeps Reload Page enabled")
    _ = evaluateJS("history.pushState({}, '', '/two')", in: helperOneWin.webView)
    runMainLoop { helperOneWin.savedWindow?.url == server.url("/two") }
    _ = evaluateJS("history.replaceState({}, '', '/three')", in: helperOneWin.webView)
    runMainLoop { helperOneWin.savedWindow?.url == server.url("/three") }
    _ = evaluateJS("history.back()", in: helperOneWin.webView)
    runMainLoop { helperOneWin.savedWindow?.url == server.url("/one") }
    expect(helperOneWin.validateMenuItem(helperReloadItem),
           "same-document history.back() after pushState and replaceState updates savedWindow and keeps Reload Page enabled")
    let hashMailBefore = harness1.externalURLs.count
    _ = evaluateJS("window.location.href = 'mailto:afterhash@example.com'", in: helperOneWin.webView)
    runMainLoop { harness1.externalURLs.count == hashMailBefore + 1 }

    // Superseding an in-flight provisional navigation with a reload or failing
    // navigation keeps the latest target URL in the error page and savedWindow.
    _ = evaluateJS("window.location.href = '\(server.url("/hold").absoluteString)'", in: helperOneWin.webView)
    runMainLoop { server.heldClientCount >= 1 }
    helperOneWin.reloadPage(nil)
    runMainLoop { server.heldClientCount >= 2 }
    _ = evaluateJS("window.location.href = '/binary'", in: helperOneWin.webView)
    waitForErrorPage(helperOneWin, count: 2, containing: "/binary")
    server.closeHeldClients()
    expect(helperOneWin.savedWindow?.url == server.url("/binary"),
           "a failing navigation that supersedes an in-flight load updates savedWindow to the failing URL")
    helperOneWin.reloadPage(nil)
    expect(helperOneWin.window.title == server.url("/binary").absoluteString,
           "retrying an error page keeps the attempted URL in the window title")
    waitForErrorPage(helperOneWin, count: 3, containing: "/binary")
    helperOneWin.window.close()

    // In-place navigation from an http: page to about:blank updates
    // savedWindow and window.title to about:blank. Opening about:blank in a
    // new popup window or navigating an empty popup to about:blank also
    // persists and titles that window as about:blank.
    let toBlankWin = harness1.controller.openWindow(url: server.url("/three"))
    waitForLoad(toBlankWin, expectedMarker: "three")
    let beforePopupBlank = harness1.controller.windows.count
    _ = evaluateJS("window.open('about:blank', '_blank')", in: toBlankWin.webView)
    runMainLoop { harness1.controller.windows.count == beforePopupBlank + 1 }
    let popupBlankWin = harness1.controller.windows.last!
    runMainLoop { popupBlankWin.completedLoads >= 1 }
    expect(popupBlankWin.savedWindow?.url == URL(string: "about:blank")! && popupBlankWin.window.title == "about:blank",
           "window.open('about:blank', '_blank') persists and titles the child window as about:blank")
    popupBlankWin.window.close()
    _ = evaluateJS("window.location.href = 'about:blank'", in: toBlankWin.webView)
    runMainLoop { toBlankWin.completedLoads >= 2 }
    expect(toBlankWin.savedWindow?.url == URL(string: "about:blank")! && toBlankWin.window.title == "about:blank",
           "in-place navigation from an http: page to about:blank updates savedWindow and title to about:blank")

    // A document.write popup opened from an about:blank parent stays open on
    // external redirects. Explicitly navigating that popup to about:blank makes
    // it persistable.
    let beforeFromBlankPopup = harness1.controller.windows.count
    _ = evaluateJS(
        """
        const w = window.open('', '_blank');
        w.document.write('<!doctype html><html><head><title>Blank Note</title></head><body data-page="blanknote">Note</body></html>');
        w.document.close();
        """,
        in: toBlankWin.webView
    )
    runMainLoop { harness1.controller.windows.count == beforeFromBlankPopup + 1 }
    let blankNotePopup = harness1.controller.windows.last!
    runMainLoop { blankNotePopup.window.title == "Blank Note" }
    let noteMailBefore = harness1.externalURLs.count
    _ = evaluateJS("window.location.href = 'mailto:note@example.com'", in: blankNotePopup.webView)
    runMainLoop { harness1.externalURLs.count == noteMailBefore + 1 }
    expect(harness1.controller.windows.contains(where: { $0 === blankNotePopup }) && blankNotePopup.savedWindow == nil,
           "a document.write popup from an about:blank parent stays open on mailto: and remains unpersisted")
    _ = evaluateJS("window.location.href = 'about:blank'", in: blankNotePopup.webView)
    runMainLoop { blankNotePopup.savedWindow?.url == URL(string: "about:blank") }
    expect(blankNotePopup.window.title == "about:blank",
           "explicitly navigating a popup to about:blank titles and persists it as about:blank")
    blankNotePopup.window.close()

    // Navigating an empty popup or an in-flight popup directly to about:blank
    // commits and persists about:blank.
    toBlankWin.reloadPage(nil)
    runMainLoop { toBlankWin.completedLoads >= 3 }
    let beforeDirectBlankPopup = harness1.controller.windows.count
    _ = evaluateJS("const w = window.open('', '_blank'); w.location.href = '\(server.url("/hold").absoluteString)'; queueMicrotask(() => { w.location.href = 'about:blank'; });", in: toBlankWin.webView)
    runMainLoop { harness1.controller.windows.count == beforeDirectBlankPopup + 1 }
    let directBlankPopup = harness1.controller.windows.last!
    runMainLoop { directBlankPopup.savedWindow?.url == URL(string: "about:blank") }
    server.closeHeldClients()
    expect(directBlankPopup.window.title == "about:blank" && directBlankPopup.validateMenuItem(helperReloadItem),
           "superseding an empty popup's slow navigation with about:blank titles, persists, and enables Reload Page")
    directBlankPopup.window.close()

    // An empty popup navigated to a slow URL persists that URL while loading
    // and keeps Reload Page enabled after stopLoading().
    toBlankWin.reloadPage(nil)
    runMainLoop { toBlankWin.completedLoads >= 4 }
    let beforeSlowEmptyPop = harness1.controller.windows.count
    _ = evaluateJS("window.__slowEmpty = window.open('', '_blank'); window.__slowEmpty.location.href = '\(server.url("/hold").absoluteString)'; true",
                   in: toBlankWin.webView)
    runMainLoop {
        harness1.controller.windows.count == beforeSlowEmptyPop + 1
            && server.heldClientCount >= 1
            && harness1.controller.windows.last?.savedWindow?.url == server.url("/hold")
    }
    let slowEmptyPopup = harness1.controller.windows.last!
    expect(slowEmptyPopup.savedWindow?.url == server.url("/hold"),
           "an empty popup loading a slow URL persists that URL before commit")
    slowEmptyPopup.webView.stopLoading()
    runMainLoop { !slowEmptyPopup.webView.isLoading && slowEmptyPopup.savedWindow?.url == server.url("/hold") }
    server.closeHeldClients()
    expect(slowEmptyPopup.validateMenuItem(helperReloadItem),
           "stopping a slow navigation in an empty popup retains the target URL for Reload Page")
    slowEmptyPopup.window.close()

    // Cancelling a popup's initial slow URL with document.write clears the
    // cancelled URL, disables Reload Page, and keeps the popup open on mailto:.
    toBlankWin.reloadPage(nil)
    runMainLoop { toBlankWin.completedLoads >= 5 }
    let beforeOverwrittenPop = harness1.controller.windows.count
    _ = evaluateJS("window.__overPop = window.open('\(server.url("/hold").absoluteString)', '_blank'); true",
                   in: toBlankWin.webView)
    runMainLoop { harness1.controller.windows.count == beforeOverwrittenPop + 1 && server.heldClientCount >= 1 }
    let overwrittenPopup = harness1.controller.windows.last!
    _ = evaluateJS("window.__overPop.document.open(); window.__overPop.document.write('<svg xmlns=\"http://www.w3.org/2000/svg\"><rect width=\"10\" height=\"10\"/></svg>'); window.__overPop.document.close(); true",
                   in: toBlankWin.webView)
    runMainLoop { overwrittenPopup.savedWindow == nil }
    server.closeHeldClients()
    let overMailBefore = harness1.externalURLs.count
    _ = evaluateJS("window.__overPop.location.href = 'mailto:svg@example.com'; true", in: toBlankWin.webView)
    runMainLoop { harness1.externalURLs.count == overMailBefore + 1 }
    expect(harness1.controller.windows.contains(where: { $0 === overwrittenPopup })
           && !overwrittenPopup.validateMenuItem(helperReloadItem)
           && overwrittenPopup.savedWindow == nil,
           "overwriting an in-flight popup with an SVG document clears the cancelled URL and keeps the popup open on mailto:")
    overwrittenPopup.window.close()

    toBlankWin.reloadPage(nil)
    runMainLoop { toBlankWin.completedLoads >= 6 }
    let beforeInFlightBlankPopup = harness1.controller.windows.count
    _ = evaluateJS("window.__holdPop = window.open('\(server.url("/hold").absoluteString)', '_blank'); true", in: toBlankWin.webView)
    runMainLoop { harness1.controller.windows.count == beforeInFlightBlankPopup + 1 && server.heldClientCount >= 1 }
    let inFlightBlankPopup = harness1.controller.windows.last!
    expect(inFlightBlankPopup.savedWindow?.url == server.url("/hold"),
           "a popup with an in-flight URL initially records that target URL")
    _ = evaluateJS("window.__holdPop.location.href = 'about:blank'; true", in: toBlankWin.webView)
    runMainLoop { inFlightBlankPopup.savedWindow?.url == URL(string: "about:blank") }
    server.closeHeldClients()
    store1.flush()
    var stateStat = Darwin.stat()
    expect(Darwin.lstat(stateFile.path, &stateStat) == 0 && (stateStat.st_mode & 0o777) == 0o600,
           "saved session state file is created with owner-only 0600 permissions")
    expect(inFlightBlankPopup.window.title == "about:blank"
           && inFlightBlankPopup.validateMenuItem(helperReloadItem)
           && SessionStore(url: stateFile, onProblem: recordProblem).load().contains(where: { $0.url == URL(string: "about:blank") })
           && !SessionStore(url: stateFile, onProblem: recordProblem).load().contains(where: { $0.url == server.url("/hold") }),
           "redirecting an in-flight popup to about:blank replaces the cancelled URL in saved state")
    inFlightBlankPopup.window.close()

    // An untitled document.write popup opened from an about:blank parent stays
    // open on mailto: redirects and remains unpersisted after a stopped load.
    toBlankWin.reloadPage(nil)
    runMainLoop { toBlankWin.completedLoads >= 7 }
    let beforeUntitledBlankPopup = harness1.controller.windows.count
    _ = evaluateJS(
        """
        const u = window.open('', '_blank');
        u.document.write('<!doctype html><html><body data-page="untitled">Untitled Note</body></html>');
        u.document.close();
        """,
        in: toBlankWin.webView
    )
    runMainLoop { harness1.controller.windows.count == beforeUntitledBlankPopup + 1 }
    let untitledBlankPopup = harness1.controller.windows.last!
    waitForLoad(untitledBlankPopup, expectedMarker: "untitled")
    let untitledMailBefore = harness1.externalURLs.count
    _ = evaluateJS("window.location.href = 'mailto:untitled@example.com'", in: untitledBlankPopup.webView)
    runMainLoop { harness1.externalURLs.count == untitledMailBefore + 1 }
    _ = evaluateJS("window.location.href = '\(server.url("/hold").absoluteString)'", in: untitledBlankPopup.webView)
    runMainLoop { server.heldClientCount >= 1 }
    untitledBlankPopup.webView.stopLoading()
    runMainLoop { !untitledBlankPopup.webView.isLoading }
    server.closeHeldClients()
    expect(harness1.controller.windows.contains(where: { $0 === untitledBlankPopup }) && untitledBlankPopup.savedWindow == nil,
           "an untitled document.write popup from an about:blank parent stays open on mailto: and remains unpersisted after stopping a load")
    untitledBlankPopup.window.close()

    // A popup with an attribute-only <body> stays open on mailto:.
    // That popup remains excluded from saved state.
    toBlankWin.reloadPage(nil)
    runMainLoop { toBlankWin.completedLoads >= 8 }
    let beforeStyledBlankPopup = harness1.controller.windows.count
    _ = evaluateJS("window.__styledPop = window.open('', '_blank'); true", in: toBlankWin.webView)
    runMainLoop { harness1.controller.windows.count == beforeStyledBlankPopup + 1 }
    let styledBlankPopup = harness1.controller.windows.last!
    runMainLoop { styledBlankPopup.completedLoads >= 1 }
    _ = evaluateJS("document.body.setAttribute('style', 'background:#000')", in: styledBlankPopup.webView)
    let styledMailBefore = harness1.externalURLs.count
    _ = evaluateJS("window.location.href = 'mailto:styled@example.com'", in: styledBlankPopup.webView)
    runMainLoop { harness1.externalURLs.count == styledMailBefore + 1 }
    _ = evaluateJS("1", in: styledBlankPopup.webView)
    expect(harness1.controller.windows.contains(where: { $0 === styledBlankPopup }) && styledBlankPopup.savedWindow == nil,
           "a popup with an attribute-only <body> stays open on mailto: and remains unpersisted")
    styledBlankPopup.window.close()

    // An uncommitted popup following an HTTP 302 redirect updates savedWindow before commit.
    // Mutating that popup's DOM and redirecting to mailto: clears its cancelled initialURL.
    toBlankWin.reloadPage(nil)
    runMainLoop { toBlankWin.completedLoads >= 9 }
    let beforeRedirHoldPop = harness1.controller.windows.count
    _ = evaluateJS("window.__redirHoldPop = window.open('\(server.url("/redirect-hold").absoluteString)', '_blank'); true",
                   in: toBlankWin.webView)
    runMainLoop {
        harness1.controller.windows.count == beforeRedirHoldPop + 1
            && server.heldClientCount >= 1
            && harness1.controller.windows.last?.savedWindow?.url == server.url("/hold")
    }
    let redirHoldPopup = harness1.controller.windows.last!
    expect(redirHoldPopup.savedWindow?.url == server.url("/hold"),
           "an uncommitted popup following an HTTP 302 redirect updates savedWindow to the redirected target")
    _ = evaluateJS("document.body.setAttribute('data-edited', '1')", in: redirHoldPopup.webView)
    let redirHoldMailBefore = harness1.externalURLs.count
    _ = evaluateJS("window.location.href = '\(server.url("/redirect-mailto").absoluteString)'", in: redirHoldPopup.webView)
    runMainLoop { harness1.externalURLs.count == redirHoldMailBefore + 1 && redirHoldPopup.savedWindow == nil }
    server.closeHeldClients()
    expect(harness1.controller.windows.contains(where: { $0 === redirHoldPopup }) && redirHoldPopup.savedWindow == nil,
           "a modified uncommitted popup redirecting to mailto: stays open and clears its cancelled initialURL")
    redirHoldPopup.window.close()

    // An HTTP 302 redirect to the current document's URL with a new fragment
    // updates the provisional target URL when that redirected response fails.
    routeLock.withLock { selfHashShouldFail = false }
    let selfHashWin = harness1.controller.openWindow(url: server.url("/self-hash-doc"))
    waitForLoad(selfHashWin, expectedMarker: "selfhash")
    routeLock.withLock { selfHashShouldFail = true }
    _ = evaluateJS("window.location.href = '/redirect-self-hash'", in: selfHashWin.webView)
    waitForErrorPage(selfHashWin, count: 2, containing: "/self-hash-doc#welcome")
    expect(selfHashWin.savedWindow?.url == URL(string: server.url("/self-hash-doc").absoluteString + "#welcome"),
           "an HTTP redirect to the current path with a fragment updates the failure and persisted URL")
    selfHashWin.window.close()

    // An HTTP 302 redirect to an unrenderable response renders the error page
    // and persists the redirect target address. Navigating from that error page
    // to a fragment URL loads the destination page.
    _ = evaluateJS("window.location.href = '\(server.url("/redirect-binary").absoluteString)'", in: toBlankWin.webView)
    waitForErrorPage(toBlankWin, count: 10, containing: "/binary")
    expect(toBlankWin.savedWindow?.url == server.url("/binary"),
           "an HTTP redirect that fails at its destination renders the error page and persists the destination URL")
    _ = evaluateJS("window.location.href = '\(server.url("/two").absoluteString)#top'", in: toBlankWin.webView)
    waitForLoad(toBlankWin, count: 11, expectedMarker: "two")
    expect(toBlankWin.savedWindow?.url == URL(string: server.url("/two").absoluteString + "#top"),
           "navigating from an error page to a URL with a fragment commits the destination fragment URL")
    toBlankWin.window.close()

    // A post-commit transfer failure triggers didFail and renders the error
    // page for the interrupted URL.
    let dropWin = harness1.controller.openWindow(url: server.url("/drop-body"))
    runMainLoop { server.heldClientCount >= 1 && dropWin.window.title == "Partial Stream" }
    server.resetHeldClients()
    waitForErrorPage(dropWin, count: 1, containing: "/drop-body")
    expect(dropWin.savedWindow?.url == server.url("/drop-body"),
           "a post-commit response failure displays the error page and persists the failed URL")
    dropWin.window.close()

    // Error-page windows whose URLs fail persistable host checks are omitted
    // from the saved state file.
    let badHostWin = harness1.controller.openWindow(url: URL(string: "http://-badhost.com/")!)
    let remoteFileWin = harness1.controller.openWindow(url: URL(string: "file://remote.example.com/a.html")!)
    expect(badHostWin.savedWindow == nil && remoteFileWin.savedWindow == nil,
           "invalid-host http: and remote file: error windows are excluded from persisted session state")

    let winC = harness1.controller.openWindow(url: server.url("/popup"), fullScreen: false)
    waitForLoad(winC, expectedMarker: "popup")
    winC.window.close()

    // Activating window A places it in front of window B in the saved order.
    winA.windowDidBecomeKey(Notification(name: NSWindow.didBecomeKeyNotification, object: winA.window))

    expect(delegate1.applicationShouldTerminate(app) == .terminateNow,
           "applicationShouldTerminate flushes state and allows termination")
    harness1.closeAll()

    // Run 2: relaunch with no CLI URLs and verify both windows reopen with
    // their exact frames, URLs, zoom levels, full-screen state, and stacking order.
    let store2 = SessionStore(url: stateFile, onProblem: recordProblem)
    let harness2 = TestHarness(sessionStore: store2)
    let delegate2 = AppDelegate(controller: harness2.controller, initialURLs: [])
    delegate2.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))

    expect(!harness2.controller.dialog.isVisible,
           "relaunching with saved windows suppresses the empty-launch Open URL dialog")
    expect(harness2.controller.windows.count == 2,
           "relaunching reopens the two persistable windows that were open at quit")

    let restoredB = harness2.controller.windows[0]
    let restoredA = harness2.controller.windows[1]
    waitForLoad(restoredB, expectedMarker: "three")
    waitForLoad(restoredA, expectedMarker: "two")

    expect(restoredB.webView.url == server.url("/three"), "first restored window loads window B's URL")
    expect(restoredB.isFullScreen && restoredB.hasEnteredFullScreen,
           "window B reopens in full screen")
    expect(restoredB.windowedFrame == frameB,
           "window B retains its exact pre-fullscreen desktop frame")
    expect(restoredB.webView.pageZoom == 0.8, "window B restores its 0.8 page zoom")

    expect(restoredA.webView.url == server.url("/two"),
           "frontmost restored window loads window A's pushState URL")
    expect(!restoredA.isFullScreen, "window A reopens in windowed mode")
    expect(restoredA.window.frame == frameA,
           "window A reopens at its exact saved frame")
    expect(restoredA.webView.pageZoom == 1.5, "window A restores its 1.5 page zoom")

    delegate2.applicationWillTerminate(Notification(name: NSApplication.willTerminateNotification))
    harness2.closeAll()

    // Run 3: cold-launching via LaunchServices application(_:open:) restores
    // saved windows first and opens the incoming URL alongside them.
    let store3 = SessionStore(url: stateFile, onProblem: recordProblem)
    let harness3 = TestHarness(sessionStore: store3)
    let delegate3 = AppDelegate(controller: harness3.controller, initialURLs: [])
    delegate3.application(app, open: [server.url("/one")])
    delegate3.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    expect(harness3.controller.windows.count == 3,
           "cold launch with an incoming URL restores the two saved windows and opens the incoming URL")
    waitForLoad(harness3.controller.windows[2], expectedMarker: "one")
    expect(harness3.controller.windows[1].window.frame == frameA,
           "a second consecutive restart keeps window A's exact frame")

    // Asynchronous multi-Space full-screen restoration preserves saved stacking
    // order even when queued full-screen presentations post didBecomeKey.
    harness3.closeAll()
    _ = delegate3.applicationShouldTerminate(app)

    let asyncSaved = [
        SavedWindow(url: server.url("/one"), frame: frameA, fullScreen: true, pageZoom: 1.0),
        SavedWindow(url: server.url("/two"), frame: frameB, fullScreen: true, pageZoom: 1.1),
        SavedWindow(url: server.url("/three"), frame: NSRect(x: 320, y: 260, width: 600, height: 450), fullScreen: false, pageZoom: 1.25),
    ]
    let asyncSetupStore = SessionStore(url: stateFile, onProblem: recordProblem)
    asyncSetupStore.save(asyncSaved)
    asyncSetupStore.flush()

    let asyncStore = SessionStore(url: stateFile, onProblem: recordProblem)
    let asyncHarness = TestHarness(sessionStore: asyncStore)
    asyncHarness.autoCompleteFullScreen = false
    asyncHarness.simulateKeyOnPresent = true
    let asyncDelegate = AppDelegate(controller: asyncHarness.controller, initialURLs: [])
    asyncDelegate.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))

    expect(asyncHarness.controller.windows.count == 3, "all three saved windows are created on launch")
    let fs1 = asyncHarness.controller.windows[0]
    let fs2 = asyncHarness.controller.windows[1]
    let desktopFront = asyncHarness.controller.windows[2]
    asyncHarness.completeEnterFullScreen(fs1.window)
    asyncHarness.completeEnterFullScreen(fs2.window)
    expect(asyncHarness.controller.windows[0] === fs1
           && asyncHarness.controller.windows[1] === fs2
           && asyncHarness.controller.windows[2] === desktopFront,
           "asynchronous full-screen Space transitions preserve the saved stacking order")
    expect(asyncHarness.presentedWindows.last === desktopFront.window,
           "the saved frontmost desktop window is re-presented once queued full-screen restorations finish")
    _ = asyncDelegate.applicationShouldTerminate(app)
    asyncHarness.closeAll()
    expect(SessionStore(url: stateFile, onProblem: recordProblem).load().map(\.url) == asyncSaved.map(\.url),
           "persisted window order remains intact after asynchronous full-screen restoration")

    // When a full-screen window was frontmost ahead of a desktop window,
    // automatic key notifications on that desktop window during restoration do
    // not reorder the windows. Restoration finishes on the frontmost
    // full-screen window's Space.
    let fsFrontSaved = [
        SavedWindow(url: server.url("/one"), frame: frameA, fullScreen: true, pageZoom: 1.0),
        SavedWindow(url: server.url("/two"), frame: frameB, fullScreen: false, pageZoom: 1.0),
        SavedWindow(url: server.url("/three"), frame: NSRect(x: 300, y: 240, width: 600, height: 450), fullScreen: true, pageZoom: 1.0),
    ]
    let fsFrontSetup = SessionStore(url: stateFile, onProblem: recordProblem)
    fsFrontSetup.save(fsFrontSaved)
    fsFrontSetup.flush()

    let fsFrontHarness = TestHarness(sessionStore: SessionStore(url: stateFile, onProblem: recordProblem))
    fsFrontHarness.autoCompleteFullScreen = false
    fsFrontHarness.simulateKeyOnPresent = true
    let fsFrontDelegate = AppDelegate(controller: fsFrontHarness.controller, initialURLs: [])
    fsFrontDelegate.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    let fsA = fsFrontHarness.controller.windows[0]
    let desktopMid = fsFrontHarness.controller.windows[1]
    let fsB = fsFrontHarness.controller.windows[2]
    desktopMid.windowDidBecomeKey(Notification(name: NSWindow.didBecomeKeyNotification, object: desktopMid.window))
    fsFrontHarness.completeEnterFullScreen(fsA.window)
    fsFrontHarness.completeEnterFullScreen(fsB.window)
    expect(fsFrontHarness.controller.windows == [fsA, desktopMid, fsB],
           "mid-transition desktop key notifications do not reorder windows ahead of a queued full-screen window")
    expect(fsFrontHarness.presentedWindows.last === fsB.window,
           "restoration stays on the saved frontmost full-screen window's Space")
    _ = fsFrontDelegate.applicationShouldTerminate(app)
    fsFrontHarness.closeAll()

    // Closing the frontmost desktop window while a full-screen restoration is in
    // flight re-presents the remaining desktop window once transitions finish.
    let closeMidSaved = [
        SavedWindow(url: server.url("/one"), frame: frameA, fullScreen: true, pageZoom: 1.0),
        SavedWindow(url: server.url("/two"), frame: frameB, fullScreen: false, pageZoom: 1.0),
        SavedWindow(url: server.url("/three"), frame: NSRect(x: 320, y: 260, width: 600, height: 450), fullScreen: false, pageZoom: 1.0),
    ]
    let closeMidSetup = SessionStore(url: stateFile, onProblem: recordProblem)
    closeMidSetup.save(closeMidSaved)
    closeMidSetup.flush()

    let closeMidHarness = TestHarness(sessionStore: SessionStore(url: stateFile, onProblem: recordProblem))
    closeMidHarness.autoCompleteFullScreen = false
    closeMidHarness.simulateKeyOnPresent = true
    let closeMidDelegate = AppDelegate(controller: closeMidHarness.controller, initialURLs: [])
    closeMidDelegate.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    let closeMidFS = closeMidHarness.controller.windows[0]
    let remainingDesktop = closeMidHarness.controller.windows[1]
    let closedDesktop = closeMidHarness.controller.windows[2]
    closedDesktop.window.close()
    closeMidHarness.completeEnterFullScreen(closeMidFS.window)
    expect(closeMidHarness.controller.windows == [closeMidFS, remainingDesktop],
           "closing the top desktop window mid-restoration leaves the remaining windows in order")
    expect(closeMidHarness.presentedWindows.last === remainingDesktop.window,
           "the remaining desktop window is re-presented when full-screen restoration completes")
    _ = closeMidDelegate.applicationShouldTerminate(app)
    closeMidHarness.closeAll()

    // When a desktop window sits behind a restored full-screen window,
    // synchronous key notifications during toggleFullScreen keep the
    // full-screen window frontmost.
    let backDesktopSaved = [
        SavedWindow(url: server.url("/one"), frame: frameA, fullScreen: false, pageZoom: 1.0),
        SavedWindow(url: server.url("/two"), frame: frameB, fullScreen: true, pageZoom: 1.0),
    ]
    let backDesktopSetup = SessionStore(url: stateFile, onProblem: recordProblem)
    backDesktopSetup.save(backDesktopSaved)
    backDesktopSetup.flush()

    let backDesktopHarness = TestHarness(sessionStore: SessionStore(url: stateFile, onProblem: recordProblem))
    backDesktopHarness.autoCompleteFullScreen = false
    backDesktopHarness.simulateKeyOnPresent = true
    backDesktopHarness.onToggleFullScreen = { [weak backDesktopHarness] _ in
        guard let back = backDesktopHarness?.controller.windows.first else { return }
        back.windowDidBecomeKey(Notification(name: NSWindow.didBecomeKeyNotification, object: back.window))
    }
    let backDesktopDelegate = AppDelegate(controller: backDesktopHarness.controller, initialURLs: [])
    backDesktopDelegate.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    let backWin = backDesktopHarness.controller.windows[0]
    let frontFS = backDesktopHarness.controller.windows[1]
    backDesktopHarness.completeEnterFullScreen(frontFS.window)
    expect(backDesktopHarness.controller.windows == [backWin, frontFS],
           "synchronous desktop key notifications during toggleFullScreen preserve [desktopBack, fsFront] order")
    expect(backDesktopHarness.presentedWindows.last === frontFS.window,
           "restoration stays on fsFront's Space when fsFront was frontmost behind a desktop window")
    _ = backDesktopDelegate.applicationShouldTerminate(app)
    backDesktopHarness.closeAll()

    // Runtime full-screen transitions also ignore automatic key notifications on
    // background desktop windows while the Space transition is in flight.
    let runtimeHarness = TestHarness(sessionStore: SessionStore(url: stateFile, onProblem: recordProblem))
    runtimeHarness.autoCompleteFullScreen = false
    let runtimeBack = runtimeHarness.controller.openWindow(url: server.url("/one"))
    let runtimeFront = runtimeHarness.controller.openWindow(url: server.url("/two"))
    runtimeHarness.onToggleFullScreen = { _ in
        runtimeBack.windowDidBecomeKey(Notification(name: NSWindow.didBecomeKeyNotification, object: runtimeBack.window))
    }
    runtimeHarness.enterFullScreen(runtimeFront)
    runtimeHarness.completeEnterFullScreen(runtimeFront.window)
    expect(runtimeHarness.controller.windows == [runtimeBack, runtimeFront],
           "runtime full-screen transitions keep the transitioning window ahead of background desktop windows")
    runtimeHarness.onToggleFullScreen = nil
    runtimeHarness.enterFullScreen(runtimeBack)
    runtimeHarness.completeEnterFullScreen(runtimeBack.window)
    expect(runtimeHarness.controller.windows == [runtimeFront, runtimeBack],
           "entering full screen directly on a background window brings it to the front of windows")
    runtimeHarness.exitFullScreen(runtimeFront)
    runtimeHarness.completeExitFullScreen(runtimeFront.window)
    expect(runtimeHarness.controller.windows == [runtimeBack, runtimeFront],
           "exiting full screen on a non-frontmost window brings that window to the front")
    runtimeBack.window.close()
    NotificationCenter.default.post(name: NSWindow.willExitFullScreenNotification, object: runtimeBack.window)
    let postCloseWin = runtimeHarness.controller.openWindow(url: server.url("/three"), fullScreen: true)
    runtimeHarness.completeEnterFullScreen(postCloseWin.window)
    expect(postCloseWin.hasEnteredFullScreen,
           "full-screen notifications posted after a window closes do not block subsequent full-screen transitions")
    runtimeHarness.closeAll()

    // Restoring a window whose saved frame sits on a disconnected screen clamps
    // its frame onto the connected screen. Restoration also writes the clamped
    // frame back to the state file.
    let disconnectedFrame = NSRect(x: 4000, y: 400, width: 600, height: 450)
    let clampSetup = SessionStore(url: stateFile, onProblem: recordProblem)
    clampSetup.save([SavedWindow(url: server.url("/one"), frame: disconnectedFrame)])
    clampSetup.flush()
    let clampStore = SessionStore(url: stateFile, onProblem: recordProblem)
    let clampHarness = TestHarness(sessionStore: clampStore)
    let targetScreen = NSRect(x: 0, y: 0, width: 1280, height: 800)
    clampHarness.controller.restoreSavedSession(visibleFrames: [targetScreen])
    expect(clampHarness.controller.windows.count == 1
           && targetScreen.contains(clampHarness.controller.windows[0].window.frame),
           "restoring onto a smaller screen configuration clamps off-screen windows inside the visible screen")
    clampStore.flush()
    expect(SessionStore(url: stateFile, onProblem: recordProblem).load().first?.frame == clampHarness.controller.windows[0].window.frame,
           "restoreSavedSession persists clamped window coordinates when restoration adjusts a saved frame")
    clampHarness.closeAll()

    // Closing every open window before quitting records an empty session.
    // The next launch shows the Open URL dialog again.
    let clearStore = SessionStore(url: stateFile, onProblem: recordProblem)
    let clearHarness = TestHarness(sessionStore: clearStore)
    let clearDelegate = AppDelegate(controller: clearHarness.controller, initialURLs: [])
    clearDelegate.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    clearHarness.closeAll()
    _ = clearDelegate.applicationShouldTerminate(app)

    let store4 = SessionStore(url: stateFile, onProblem: recordProblem)
    let harness4 = TestHarness(sessionStore: store4)
    let delegate4 = AppDelegate(controller: harness4.controller, initialURLs: [])
    delegate4.applicationDidFinishLaunching(Notification(name: NSApplication.didFinishLaunchingNotification))
    expect(harness4.controller.windows.isEmpty && harness4.controller.dialog.isVisible,
           "relaunching after all windows were closed shows the Open URL dialog")
    harness4.closeAll()
    expect(problemLock.withLock { problems.count } == 2,
           "no unexpected persistence errors occurred across valid session runs")
}

server.stop()

if failures > 0 {
    print("\(failures) failure(s)")
    exit(1)
}
print("all tests passed")
