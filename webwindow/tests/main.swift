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
        source.cancel()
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
            DispatchQueue.global().async { [routes] in
                Self.handleClient(client, routes: routes)
            }
        }
    }

    private static func handleClient(
        _ fd: Int32,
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
    var ignoredFullScreenWindows = Set<ObjectIdentifier>()
    private(set) var fullScreenRequests: [NSWindow] = []
    private(set) var inFlightFullScreen: [NSWindow] = []
    private(set) var activeFullScreen = Set<ObjectIdentifier>()
    private(set) var externalURLs: [URL] = []

    lazy var controller = BrowserController(
        websiteDataStore: .nonPersistent(),
        driver: WindowDriver(
            presentWindow: { window in
                window.alphaValue = 0
                window.ignoresMouseEvents = true
                window.orderFrontRegardless()
            },
            toggleFullScreen: { [weak self] window in
                self?.handleToggleFullScreen(window)
            },
            openExternalURL: { [weak self] url in
                self?.externalURLs.append(url)
            }
        )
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
    }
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
    expect(parseUserURL("http://-badhost.com") == .failure(URLProblem(description: "Enter a valid URL.")),
           "an explicit URL with a malformed host reports invalid URL syntax")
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
    expect(viewMenu?.item(withTitle: "Reload Page")?.action == #selector(BrowserWindow.reloadPage(_:)),
           "Reload Page dispatches through BrowserWindow so it works when the window is first responder")
    expect(viewMenu?.item(withTitle: "Enter Full Screen")?.action == #selector(NSWindow.toggleFullScreen(_:)),
           "Enter Full Screen dispatches toggleFullScreen:")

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
    // new windows on the first click.
    _ = evaluateJS("document.getElementById('written').click()", in: main.webView)
    runMainLoop { harness.controller.windows.count == 7 }
    let writtenPopup = harness.controller.windows[6]
    expect(evaluateJS("document.body ? document.body.dataset.page : ''", in: writtenPopup.webView) == "written",
           "document.write populates the about:blank popup")
    expect(writtenPopup.window.title == "Written Popup",
           "a document.write popup displays its written <title> in the window title")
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

    // If toggleFullScreen synchronously refuses to start on a window (posting
    // no willEnterFullScreen notification), the queue clears that window and
    // continues to the next queued window without wedging.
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

    func runBinary(_ args: [String]) throws -> (status: Int32, stdout: String, stderr: String) {
        let process = Process()
        process.executableURL = binaryURL
        process.arguments = args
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
}

server.stop()

if failures > 0 {
    print("\(failures) failure(s)")
    exit(1)
}
print("all tests passed")
