import AppKit
import Darwin

func resolveSessionStateURL(
    environment: [String: String] = ProcessInfo.processInfo.environment,
    homeDirectory: String = NSHomeDirectory()
) -> URL {
    if let override = environment["WEBWINDOW_STATE"], !override.isEmpty {
        return URL(fileURLWithPath: override)
    }
    return URL(fileURLWithPath: homeDirectory)
        .appendingPathComponent("Library/Application Support/\(applicationName)/state")
}

let defaultSessionStateURL = resolveSessionStateURL()

/// Why a saved session file could not be decoded.
struct SessionFormatProblem: Error, Equatable, CustomStringConvertible {
    let description: String
}

/// The persisted state of one open browser window.
struct SavedWindow: Equatable {
    let url: URL
    let frame: NSRect
    let fullScreen: Bool
    let pageZoom: CGFloat

    init?(persisting url: URL, frame: NSRect, fullScreen: Bool = false, pageZoom: CGFloat = 1.0) {
        let maxCoordinate: CGFloat = 1_000_000
        guard let canonicalURL = parsePersistedWindowURL(url.absoluteString),
              frame.origin.x.isFinite && frame.origin.y.isFinite
                  && frame.size.width.isFinite && frame.size.height.isFinite
                  && abs(frame.origin.x) <= maxCoordinate && abs(frame.origin.y) <= maxCoordinate
                  && frame.size.width > 0 && frame.size.width <= maxCoordinate
                  && frame.size.height > 0 && frame.size.height <= maxCoordinate
                  && pageZoom.isFinite && pageZoom >= 0.05 && pageZoom <= 100.0 else {
            return nil
        }
        self.url = canonicalURL
        self.frame = frame
        self.fullScreen = fullScreen
        self.pageZoom = pageZoom
    }
}

private func isASCIIIdentifier(_ bytes: ArraySlice<UInt8>) -> Bool {
    !bytes.isEmpty && bytes.allSatisfy {
        ($0 >= 0x41 && $0 <= 0x5A) || ($0 >= 0x61 && $0 <= 0x7A) || ($0 >= 0x30 && $0 <= 0x39) || $0 == 0x5F
    }
}

/// Serializes open browser windows as UTF-8 tab-separated `key=value` lines.
func encodeSavedWindows(_ windows: [SavedWindow]) -> Data {
    var lines = ""
    for entry in windows {
        let r = entry.frame
        lines += "window\tx=\(Double(r.origin.x))\ty=\(Double(r.origin.y))\twidth=\(Double(r.size.width))\theight=\(Double(r.size.height))\tfullScreen=\(entry.fullScreen)\tpageZoom=\(Double(entry.pageZoom))\turl=\(entry.url.absoluteString)\n"
    }
    return Data(lines.utf8)
}

/// Parses UTF-8 tab-separated `key=value` lines into saved browser windows.
/// Unknown record types and unknown keys are ignored. Omitted optional keys
/// use their default values. Malformed entries throw `SessionFormatProblem`.
func decodeSavedWindows(_ data: Data) throws -> [SavedWindow] {
    guard let text = String(data: data, encoding: .utf8) else {
        throw SessionFormatProblem(description: "Session state is not valid UTF-8.")
    }
    if text.unicodeScalars.contains(where: {
        $0 != "\t" && $0 != "\n" && $0.properties.generalCategory == .control
    }) {
        throw SessionFormatProblem(description: "Session state contains control characters.")
    }
    if text.isEmpty {
        return []
    }
    guard data.last == 0x0A else {
        throw SessionFormatProblem(description: "Session state is missing a trailing newline.")
    }
    var windows: [SavedWindow] = []
    let utf8Bytes = Array(data.dropLast())
    for rawLine in utf8Bytes.split(separator: 0x0A, omittingEmptySubsequences: false) {
        let parts = rawLine.split(separator: 0x09, omittingEmptySubsequences: false)
        guard parts.count >= 2,
              let kindBytes = parts.first,
              isASCIIIdentifier(kindBytes) else {
            throw SessionFormatProblem(description: "Malformed record in session state.")
        }
        let kind = String(decoding: kindBytes, as: UTF8.self)
        var fields: [String: String] = [:]
        for field in parts.dropFirst() {
            guard let eq = field.firstIndex(of: 0x3D) else {
                throw SessionFormatProblem(description: "Missing '=' in session state field.")
            }
            let keyBytes = field[..<eq]
            let key = String(decoding: keyBytes, as: UTF8.self)
            let value = String(decoding: field[field.index(after: eq)...], as: UTF8.self)
            guard isASCIIIdentifier(keyBytes),
                  fields.updateValue(value, forKey: key) == nil else {
                throw SessionFormatProblem(description: "Invalid or duplicate field key in session state.")
            }
        }
        guard kind == "window" else { continue }

        guard let urlText = fields["url"],
              let url = parsePersistedWindowURL(urlText) else {
            throw SessionFormatProblem(description: "Invalid or unsupported window URL in session state.")
        }
        guard let x = parseFiniteCGFloat(fields["x"]),
              let y = parseFiniteCGFloat(fields["y"]),
              let width = parseFiniteCGFloat(fields["width"]),
              let height = parseFiniteCGFloat(fields["height"]) else {
            throw SessionFormatProblem(description: "Window frame must have finite x, y, width, and height.")
        }
        let fullScreen: Bool
        if let rawFullScreen = fields["fullScreen"] {
            switch rawFullScreen {
            case "true": fullScreen = true
            case "false": fullScreen = false
            default: throw SessionFormatProblem(description: "Invalid fullScreen flag in session state.")
            }
        } else {
            fullScreen = false
        }
        let pageZoom: CGFloat
        if let rawZoom = fields["pageZoom"] {
            guard let parsedZoom = parseFiniteCGFloat(rawZoom),
                  parsedZoom >= 0.05,
                  parsedZoom <= 100.0 else {
                throw SessionFormatProblem(description: "Window pageZoom must be between 0.05 and 100.")
            }
            pageZoom = parsedZoom
        } else {
            pageZoom = 1.0
        }
        let frame = NSRect(x: x, y: y, width: width, height: height)
        guard let entry = SavedWindow(
            persisting: url,
            frame: frame,
            fullScreen: fullScreen,
            pageZoom: pageZoom
        ) else {
            throw SessionFormatProblem(description: "Window frame must have positive finite size and finite bounds.")
        }
        windows.append(entry)
    }
    return windows
}

private func parseFiniteCGFloat(_ text: String?) -> CGFloat? {
    guard let text, let value = Double(text), value.isFinite else { return nil }
    return CGFloat(value)
}

/// Expands `frame` to at least 200 by 150 points. Keeps the frame's origin when
/// its top 28-point title bar overlaps an entry in `visibleFrames` by at least
/// 64 by 20 points and does not extend above that area's top edge. Moves frames
/// outside those bounds onto the overlapping visible screen area with the
/// largest intersection. Falls back to the first visible screen area when none
/// overlaps.
func clampRestoredFrame(_ frame: NSRect, visibleFrames: [NSRect]) -> NSRect {
    let minWidth: CGFloat = 200
    let minHeight: CGFloat = 150
    let titleBarHeight: CGFloat = 28
    let sized = NSRect(
        x: frame.origin.x,
        y: frame.origin.y,
        width: max(minWidth, frame.size.width),
        height: max(minHeight, frame.size.height)
    )
    guard let primary = visibleFrames.first else {
        return sized
    }
    let titleBar = NSRect(
        x: sized.minX,
        y: sized.maxY - titleBarHeight,
        width: sized.width,
        height: titleBarHeight
    )
    let staysReachable = visibleFrames.contains { screen in
        let overlap = screen.intersection(titleBar)
        return !overlap.isNull && overlap.width >= 64 && overlap.height >= 20 && sized.maxY <= screen.maxY
    }
    if staysReachable {
        return sized
    }
    let target = visibleFrames
        .filter { !$0.intersection(sized).isNull }
        .max { a, b in
            let ia = a.intersection(sized)
            let ib = b.intersection(sized)
            return ia.width * ia.height < ib.width * ib.height
        } ?? primary
    let width = min(sized.width, max(minWidth, target.width))
    let height = min(sized.height, max(minHeight, target.height))
    let x = max(target.minX, min(sized.origin.x, target.maxX - width))
    let y = max(target.minY, min(sized.origin.y, target.maxY - height))
    return NSRect(x: x, y: y, width: width, height: height)
}

/// Reads and writes saved window records atomically.
/// Rapid window updates coalesce onto a single serial background queue.
final class SessionStore {
    let url: URL
    private let onProblem: (String) -> Void
    private let queue = DispatchQueue(label: "local.webwindow.session")
    private let lock = NSLock()
    private var pending: [SavedWindow]?
    private var writesDisabled = false

    init(
        url: URL,
        diagnosticHandle: FileHandle = .standardError,
        onProblem: ((String) -> Void)? = nil
    ) {
        self.url = url
        self.onProblem = onProblem ?? { writeDiagnostic($0, to: diagnosticHandle) }
    }

    func load() -> [SavedWindow] {
        queue.sync {
            drain()
            let data: Data
            do {
                data = try Data(contentsOf: url)
            } catch CocoaError.fileReadNoSuchFile {
                lock.withLock { writesDisabled = false }
                return []
            } catch {
                lock.withLock { writesDisabled = true }
                onProblem("cannot read \(url.path): \(error)")
                return []
            }
            lock.withLock { writesDisabled = false }
            do {
                return try decodeSavedWindows(data)
            } catch {
                let aside = url.appendingPathExtension("unreadable")
                if Darwin.rename(url.path, aside.path) == 0 {
                    onProblem("cannot decode \(url.path); moved to \(aside.lastPathComponent): \(error)")
                } else {
                    lock.withLock { writesDisabled = true }
                    let reason = String(cString: strerror(errno))
                    onProblem("cannot decode \(url.path) (\(error)), and moving aside failed: \(reason)")
                }
                return []
            }
        }
    }

    func save(_ windows: [SavedWindow]) {
        let shouldSchedule = lock.withLock {
            guard !writesDisabled else { return false }
            let wasIdle = pending == nil
            pending = windows
            return wasIdle
        }
        if shouldSchedule {
            queue.async { [self] in
                drain()
            }
        }
    }

    func flush() {
        queue.sync {
            drain()
        }
    }

    private func drain() {
        guard let next = lock.withLock({ () -> [SavedWindow]? in
            defer { pending = nil }
            return writesDisabled ? nil : pending
        }) else {
            return
        }
        do {
            try writePrivateDataAtomically(encodeSavedWindows(next), to: url)
        } catch {
            onProblem("cannot save window state to \(url.path): \(error)")
        }
    }
}

private struct FileOperationProblem: Error, CustomStringConvertible {
    let description: String
}

private func writePrivateDataAtomically(_ data: Data, to destination: URL) throws {
    let directory = destination.deletingLastPathComponent()
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    let temporary = directory.appendingPathComponent(".\(destination.lastPathComponent).\(arc4random()).tmp")
    let fd = Darwin.open(temporary.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0o600)
    guard fd >= 0 else {
        throw FileOperationProblem(description: String(cString: strerror(errno)))
    }
    _ = Darwin.fchmod(fd, 0o600)
    let wroteAll = writeAllBytes(fd: fd, data: data)
    let writeErrno = errno
    Darwin.close(fd)
    guard wroteAll else {
        _ = Darwin.unlink(temporary.path)
        throw FileOperationProblem(description: String(cString: strerror(writeErrno)))
    }
    if Darwin.rename(temporary.path, destination.path) != 0 {
        let reason = String(cString: strerror(errno))
        _ = Darwin.unlink(temporary.path)
        throw FileOperationProblem(description: reason)
    }
}

private func writeAllBytes(fd: Int32, data: Data) -> Bool {
    data.withUnsafeBytes { raw -> Bool in
        guard let base = raw.baseAddress, !data.isEmpty else { return true }
        var sent = 0
        while sent < raw.count {
            let wrote = Darwin.write(fd, base.advanced(by: sent), raw.count - sent)
            if wrote < 0 && errno == EINTR { continue }
            if wrote <= 0 { return false }
            sent += wrote
        }
        return true
    }
}

/// Default per-user directory holding `WebWindow` single-instance sockets.
func defaultControlSocketDirectory() -> String {
    URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
        .appendingPathComponent("webwindow-\(Darwin.getuid())", isDirectory: true)
        .path
}

/// Outcome of checking whether another `WebWindow` process already owns a
/// session state file.
enum InstanceAcquisition {
    case primary(SingleInstanceGuard)
    case forwarded
    case failed(String)
}

/// Coordinates single-instance ownership of a session state path using
/// advisory file locks and a user-private Unix domain socket.
final class SingleInstanceGuard {
    private final class ClientConnection {
        let fd: Int32
        let source: DispatchSourceRead
        var payload = Data()
        var completedURLs: [URL]?
        var abortAck: UInt8 = 0
        var alreadyAcked = false

        init(fd: Int32, source: DispatchSourceRead) {
            self.fd = fd
            self.source = source
        }
    }

    private let lock = NSLock()
    private let gateURL: URL
    private var ownerFD: Int32
    private let listenFD: Int32
    private let socketPath: String
    private let queue: DispatchQueue
    private let listenSource: DispatchSourceRead
    private var clients: [Int32: ClientConnection] = [:]
    private var pendingBatches: [(urls: [URL], clientFD: Int32)] = []
    private var handler: (([URL]) -> Void)?
    private var isClosed = false

    private init(gateURL: URL, ownerFD: Int32, listenFD: Int32, socketPath: String, queue: DispatchQueue) {
        self.gateURL = gateURL
        self.ownerFD = ownerFD
        self.listenFD = listenFD
        self.socketPath = socketPath
        self.queue = queue
        let source = DispatchSource.makeReadSource(fileDescriptor: listenFD, queue: queue)
        self.listenSource = source
        source.setEventHandler { [weak self] in
            guard let self else { return }
            self.acceptClients(listenFD: listenFD)
        }
        source.setCancelHandler {
            Darwin.close(listenFD)
        }
        source.resume()
    }

    static func acquireOrForward(
        stateURL: URL,
        urls: [URL],
        socketDirectory: String = defaultControlSocketDirectory()
    ) -> InstanceAcquisition {
        try? FileManager.default.createDirectory(
            at: stateURL.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        let normalizedDir = trimTrailingSlashes(socketDirectory)
        let gateURL = stateURL.appendingPathExtension("gate")
        let ownerURL = stateURL.appendingPathExtension("lock")
        var outcome: InstanceAcquisition = .failed("cannot coordinate with running \(applicationName) instance")
        for attempt in 0..<2 {
            let gateFD = Darwin.open(gateURL.path, O_CREAT | O_RDWR, 0o600)
            guard gateFD >= 0 else {
                outcome = .failed("cannot open \(gateURL.path): \(String(cString: strerror(errno)))")
                break
            }
            _ = lockExclusiveInterruptibly(gateFD)
            let ownerFD = Darwin.open(ownerURL.path, O_CREAT | O_RDWR, 0o600)
            guard ownerFD >= 0 else {
                let reason = String(cString: strerror(errno))
                Darwin.close(gateFD)
                outcome = .failed("cannot open \(ownerURL.path): \(reason)")
                break
            }
            guard let socketPath = controlSocketPath(forLockFD: ownerFD, socketDirectory: normalizedDir),
                  let address = makeUnixSocketAddress(socketPath) else {
                Darwin.close(ownerFD)
                Darwin.close(gateFD)
                outcome = .failed("control socket path exceeds sun_path limit in \(normalizedDir)")
                break
            }
            if applyFlock(ownerFD, LOCK_EX | LOCK_NB) == 0 {
                outcome = startPrimary(
                    gateURL: gateURL,
                    ownerFD: ownerFD,
                    socketPath: socketPath,
                    socketDirectory: normalizedDir,
                    address: address
                )
                Darwin.close(gateFD)
                break
            }
            Darwin.close(ownerFD)
            let connectResult = connectToOwner(address: address)
            Darwin.close(gateFD)
            switch connectResult {
            case .failure(let problem):
                outcome = .failed(problem.description)
            case .success(let clientFD):
                let status = sendURLsAndReadStatus(clientFD: clientFD, urls: urls)
                Darwin.close(clientFD)
                switch status {
                case .accepted:
                    outcome = .forwarded
                case .handover where attempt == 0:
                    continue
                case .handover:
                    break
                case .rejected:
                    outcome = .failed("running \(applicationName) instance rejected forwarded URLs")
                }
            }
            break
        }
        return outcome
    }

    private static func startPrimary(
        gateURL: URL,
        ownerFD: Int32,
        socketPath: String,
        socketDirectory: String,
        address: sockaddr_un
    ) -> InstanceAcquisition {
        _ = Darwin.mkdir(socketDirectory, 0o700)
        var dirStat = Darwin.stat()
        guard Darwin.lstat(socketDirectory, &dirStat) == 0,
              (dirStat.st_mode & S_IFMT) == S_IFDIR,
              dirStat.st_uid == Darwin.getuid(),
              Darwin.chmod(socketDirectory, 0o700) == 0 else {
            Darwin.close(ownerFD)
            return .failed("cannot secure socket directory \(socketDirectory)")
        }
        _ = Darwin.unlink(socketPath)
        let listenFD = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        var started = false
        defer {
            if !started {
                if listenFD >= 0 { Darwin.close(listenFD) }
                _ = Darwin.unlink(socketPath)
                Darwin.close(ownerFD)
            }
        }
        guard listenFD >= 0 else { return .failed("cannot create control socket: \(String(cString: strerror(errno)))") }
        let flags = Darwin.fcntl(listenFD, F_GETFL, 0)
        _ = Darwin.fcntl(listenFD, F_SETFL, flags | O_NONBLOCK)
        var mutableAddress = address
        let bound = withUnsafePointer(to: &mutableAddress) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.bind(listenFD, sockPtr, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard bound == 0, Darwin.listen(listenFD, 16) == 0 else { return .failed("cannot listen on \(socketPath): \(String(cString: strerror(errno)))") }
        _ = Darwin.chmod(socketPath, 0o600)
        started = true
        let queue = DispatchQueue(label: "local.webwindow.instance")
        return .primary(SingleInstanceGuard(
            gateURL: gateURL,
            ownerFD: ownerFD,
            listenFD: listenFD,
            socketPath: socketPath,
            queue: queue
        ))
    }

    func setHandler(_ handler: @escaping ([URL]) -> Void) {
        lock.withLock {
            if !isClosed {
                self.handler = handler
            }
        }
        drainPendingOnMain()
    }

    func close() {
        let gateFD = Darwin.open(gateURL.path, O_CREAT | O_RDWR, 0o600)
        if gateFD >= 0 { _ = lockExclusiveInterruptibly(gateFD) }
        defer { if gateFD >= 0 { Darwin.close(gateFD) } }
        guard lock.withLock({ () -> Bool in
            guard !isClosed else { return false }
            isClosed = true
            return true
        }) else {
            return
        }
        _ = Darwin.unlink(socketPath)
        queue.sync {
            acceptClients(listenFD: listenFD)
            listenSource.cancel()
            for client in clients.values {
                var handover: UInt8 = 2
                _ = Darwin.write(client.fd, &handover, 1)
                client.alreadyAcked = true
                client.source.cancel()
            }
            clients.removeAll()
        }
        let state: (fd: Int32, pending: [(urls: [URL], clientFD: Int32)]) = lock.withLock {
            let currentFD = ownerFD
            ownerFD = -1
            let batches = pendingBatches
            pendingBatches.removeAll()
            return (currentFD, batches)
        }
        for batch in state.pending {
            writeAckAndClose(batch.clientFD, ack: 2)
        }
        if state.fd >= 0 {
            Darwin.close(state.fd)
        }
    }

    private func acceptClients(listenFD: Int32) {
        while true {
            let clientFD = Darwin.accept(listenFD, nil, nil)
            if clientFD < 0 { break }
            let flags = Darwin.fcntl(clientFD, F_GETFL, 0)
            _ = Darwin.fcntl(clientFD, F_SETFL, flags | O_NONBLOCK)
            disableSigPipe(on: clientFD)
            let clientSource = DispatchSource.makeReadSource(fileDescriptor: clientFD, queue: queue)
            let connection = ClientConnection(fd: clientFD, source: clientSource)
            clients[clientFD] = connection
            clientSource.setEventHandler { [weak self, weak connection] in
                guard let self, let connection else { return }
                self.readAvailableBytes(from: connection)
            }
            clientSource.setCancelHandler { [weak self] in
                guard let self, !connection.alreadyAcked else {
                    Darwin.close(connection.fd)
                    return
                }
                self.finalizeClient(connection)
            }
            clientSource.resume()
        }
    }

    private func disconnectClient(_ connection: ClientConnection, ack: UInt8) {
        clients.removeValue(forKey: connection.fd)
        connection.abortAck = ack
        connection.source.cancel()
    }

    private func readAvailableBytes(from connection: ClientConnection) {
        var buffer = [UInt8](repeating: 0, count: 4096)
        let maxPayloadBytes = 1_048_576
        while true {
            let count = Darwin.read(connection.fd, &buffer, buffer.count)
            if count < 0 {
                if errno == EINTR { continue }
                if errno != EAGAIN && errno != EWOULDBLOCK { disconnectClient(connection, ack: 0) }
                break
            }
            if count == 0 {
                clients.removeValue(forKey: connection.fd)
                connection.completedURLs = decodeForwardedURLs(connection.payload)
                connection.source.cancel()
                break
            }
            connection.payload.append(buffer, count: count)
            if connection.payload.count > maxPayloadBytes {
                disconnectClient(connection, ack: 0)
                break
            }
        }
    }

    private func finalizeClient(_ connection: ClientConnection) {
        guard let urls = connection.completedURLs else {
            writeAckAndClose(connection.fd, ack: connection.abortAck)
            return
        }
        let state: (closed: Bool, hasHandler: Bool) = lock.withLock {
            if isClosed { return (true, false) }
            pendingBatches.append((urls: urls, clientFD: connection.fd))
            return (false, handler != nil)
        }
        if state.closed {
            writeAckAndClose(connection.fd, ack: 2)
        } else if state.hasHandler {
            DispatchQueue.main.async { [self] in
                drainPendingOnMain()
            }
        }
    }

    private func drainPendingOnMain() {
        while true {
            let next: (urls: [URL], clientFD: Int32, handler: ([URL]) -> Void)? = lock.withLock {
                guard !isClosed, let handler, !pendingBatches.isEmpty else { return nil }
                let batch = pendingBatches.removeFirst()
                return (batch.urls, batch.clientFD, handler)
            }
            guard let next else { break }
            next.handler(next.urls)
            writeAckAndClose(next.clientFD, ack: 1)
        }
    }
}

private let applyFlock: (Int32, Int32) -> Int32 = flock

private func lockExclusiveInterruptibly(_ fd: Int32) -> Int32 {
    var rc: Int32 = 0
    repeat {
        rc = applyFlock(fd, LOCK_EX)
    } while rc < 0 && errno == EINTR
    return rc
}

private func trimTrailingSlashes(_ path: String) -> String {
    var trimmed = path
    while trimmed.count > 1 && trimmed.hasSuffix("/") {
        trimmed.removeLast()
    }
    return trimmed
}

func controlSocketPath(forLockFD lockFD: Int32, socketDirectory: String) -> String? {
    var st = Darwin.stat()
    guard Darwin.fstat(lockFD, &st) == 0 else { return nil }
    let devHex = String(UInt64(bitPattern: Int64(st.st_dev)), radix: 16)
    let inoHex = String(st.st_ino, radix: 16)
    return "\(trimTrailingSlashes(socketDirectory))/\(devHex)-\(inoHex).sock"
}

private func connectToOwner(address: sockaddr_un) -> Result<Int32, FileOperationProblem> {
    let clientFD = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
    guard clientFD >= 0 else { return .failure(FileOperationProblem(description: "cannot create client socket: \(String(cString: strerror(errno)))")) }
    disableSigPipe(on: clientFD)
    var mutableAddress = address
    let connected = withUnsafePointer(to: &mutableAddress) { ptr in
        ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
            Darwin.connect(clientFD, sockPtr, socklen_t(MemoryLayout<sockaddr_un>.size))
        }
    }
    guard connected == 0 else {
        let reason = String(cString: strerror(errno))
        Darwin.close(clientFD)
        return .failure(FileOperationProblem(description: "cannot connect to running \(applicationName) instance: \(reason)"))
    }
    return .success(clientFD)
}

private enum ForwardStatus {
    case accepted
    case handover
    case rejected
}

private func sendURLsAndReadStatus(clientFD: Int32, urls: [URL]) -> ForwardStatus {
    let payload = encodeForwardedURLs(urls)
    if writeAllBytes(fd: clientFD, data: payload) {
        _ = Darwin.shutdown(clientFD, SHUT_WR)
    }
    var ack: UInt8 = 0
    var readCount = 0
    repeat {
        readCount = Darwin.read(clientFD, &ack, 1)
    } while readCount < 0 && errno == EINTR
    guard readCount == 1 else { return .handover }
    switch ack {
    case 1: return .accepted
    case 2: return .handover
    default: return .rejected
    }
}

private func writeAckAndClose(_ fd: Int32, ack: UInt8) {
    var byte = ack
    _ = Darwin.write(fd, &byte, 1)
    Darwin.close(fd)
}

private func encodeForwardedURLs(_ urls: [URL]) -> Data {
    guard !urls.isEmpty else { return Data() }
    return Data(urls.map(\.absoluteString).joined(separator: "\0").utf8)
}

private func decodeForwardedURLs(_ payload: Data) -> [URL]? {
    if payload.isEmpty {
        return []
    }
    var urls: [URL] = []
    for slice in payload.split(separator: 0, omittingEmptySubsequences: false) {
        guard !slice.isEmpty,
              let text = String(data: Data(slice), encoding: .utf8),
              let url = URL(string: text),
              let scheme = url.scheme,
              !scheme.isEmpty else {
            return nil
        }
        urls.append(url)
    }
    return urls
}

private func disableSigPipe(on fd: Int32) {
    var one: Int32 = 1
    _ = Darwin.setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
}

private func makeUnixSocketAddress(_ path: String) -> sockaddr_un? {
    let utf8 = Array(path.utf8)
    var address = sockaddr_un()
    let capacity = MemoryLayout.size(ofValue: address.sun_path)
    guard !utf8.isEmpty, utf8.count < capacity else { return nil }
    address.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
    address.sun_family = sa_family_t(AF_UNIX)
    withUnsafeMutableBytes(of: &address.sun_path) { raw in
        for (index, byte) in utf8.enumerated() {
            raw[index] = byte
        }
    }
    return address
}
