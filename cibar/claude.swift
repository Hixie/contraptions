import AppKit
import CoreServices

// Claude session launching: the Claude app imports a session from a
// transcript that cibar writes, and a running Claude session, the hub,
// chosen by its title, sends the new session the message that starts it
// through the app. See `startClaudeSession`.

let claudeFolder = ProcessInfo.processInfo.environment["CLAUDE_CONFIG_DIR"]
    .map { URL(fileURLWithPath: $0, isDirectory: true) }
    ?? URL(fileURLWithPath: NSHomeDirectory()).appendingPathComponent(".claude", isDirectory: true)
let claudeAppRecordsFolder = URL(fileURLWithPath: NSHomeDirectory())
    .appendingPathComponent("Library/Application Support/Claude/claude-code-sessions", isDirectory: true)
/// What the hub's title contains, unless the settings say otherwise.
let defaultClaudeHub = "🛰️"

/// No running Claude session whose title contains `title` can be sent a
/// message.
struct NoClaudeHub: Error, CustomStringConvertible, Equatable {
    var title: String
    var description: String { "no running Claude session whose title contains \(title) can be sent a message" }
}

/// A running Claude session that can be sent a message: the socket it
/// listens on, the token the socket requires before any message, and the
/// permission mode the Claude app records for it, if it records one.
struct ClaudeHub: Equatable {
    var socket: String
    var token: String
    var mode: String?
}

/// The Claude app's records of sessions named `name`, of every account and
/// organization. Folders with dots in their names hold records the app has
/// set aside, and are left out.
func claudeAppRecords(named name: String, in folder: URL = claudeAppRecordsFolder) -> [URL] {
    func folders(in folder: URL) -> [URL] {
        ((try? FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil)) ?? [])
            .filter { !$0.lastPathComponent.contains(".") }
    }
    return folders(in: folder).flatMap(folders(in:)).map { $0.appendingPathComponent(name) }
        .filter { FileManager.default.fileExists(atPath: $0.path) }
}

/// `text` without the variation selectors that say whether an emoji shows
/// as text or as an emoji, so that 🛰 and 🛰️ are the same.
func withoutVariationSelectors(_ text: String) -> String {
    String(String.UnicodeScalarView(text.unicodeScalars.filter { $0 != "\u{FE0E}" && $0 != "\u{FE0F}" }))
}

private struct ProcessRecord: Decodable {
    var name: String
    var hostSessionId: String
    var messagingSocketPath: String
    var spare: Bool?
}

private struct KeyRecord: Decodable {
    var peerToken: String
}

private struct AppRecord: Decodable {
    var permissionMode: String?
    var lastActivityAt: Double?
}

/// The first running Claude session, in the order of its process IDs, whose
/// title contains `title`, emoji variation selectors aside, that the Claude
/// app started, and that can be sent a message, with the permission mode
/// the app's latest record of it that has one gives. Each running session
/// keeps a record named after its process ID, with a key file beside it
/// holding the token its socket requires. A record whose process is not
/// running, or that is a placeholder, which drops what it is sent, is
/// passed over.
func runningClaudeHub(titled title: String, claudeFolder: URL = claudeFolder,
                      appRecords: URL = claudeAppRecordsFolder,
                      isProcessAlive: (pid_t) -> Bool = isProcessAlive) -> ClaudeHub? {
    let folder = claudeFolder.appendingPathComponent("sessions", isDirectory: true)
    let files = (try? FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil)) ?? []
    let pids = files.compactMap { $0.pathExtension == "json" ? pid_t($0.deletingPathExtension().lastPathComponent) : nil }
    for pid in pids.sorted() where isProcessAlive(pid) {
        guard let record = try? JSONDecoder().decode(
                  ProcessRecord.self, from: Data(contentsOf: folder.appendingPathComponent("\(pid).json"))),
              withoutVariationSelectors(record.name).contains(withoutVariationSelectors(title)),
              record.spare != true, !record.messagingSocketPath.isEmpty else { continue }
        let keys = files.filter { file in
            let parts = file.lastPathComponent.split(separator: ".")
            return parts.count == 3 && parts[0] == "\(pid)" && parts[1].count == 64 && parts[1].allSatisfy(\.isHexDigit)
                && parts[2] == "key"
        }
        guard keys.count == 1,
              let key = try? JSONDecoder().decode(KeyRecord.self, from: Data(contentsOf: keys[0])) else { continue }
        let mode = claudeAppRecords(named: "\(record.hostSessionId).json", in: appRecords)
            .compactMap { try? JSONDecoder().decode(AppRecord.self, from: Data(contentsOf: $0)) }
            .filter { $0.permissionMode != nil }
            .max { ($0.lastActivityAt ?? 0) < ($1.lastActivityAt ?? 0) }?.permissionMode
        return ClaudeHub(socket: record.messagingSocketPath, token: key.peerToken, mode: mode)
    }
    return nil
}

/// Starts a session in the Claude app with `request` as its first message,
/// named after `request.target`, and returns its ID in the app.
///
/// The app imports a session that the terminal claude command wrote:
/// opening `claude://resume?session=ID` has it read the transcript `ID.jsonl`
/// in any folder of `projects`, and add it to its sidebar as `local_ID`,
/// with the folder and permission mode the transcript records. So cibar
/// writes a transcript holding only the request, as a message typed in
/// `request.folder`, opens that link without bringing the app to the front,
/// with `open`, and waits for the app's record of the session to appear. It
/// waits until that happens or the task is cancelled, since the app first
/// asks whether to trust a folder it does not trust yet. Should it not get
/// that far, it removes the transcript.
///
/// An imported session does not start work until a message reaches it
/// through the app. So the hub, the running session whose title contains
/// `hub`, is asked, through its socket, to send the new session a message
/// that starts it. The hub is found, and its socket tried, before anything
/// is written, and found again once the app has the session, as its socket
/// drops a connection that sends nothing for a while. The new session
/// starts in the hub's permission mode, since the app holds a message
/// between sessions in different modes for the user to approve, unless the
/// hub's mode is bypassPermissions or unknown, when it starts in auto mode.
func startClaudeSession(_ request: SessionRequest, via hub: String, claudeFolder: URL = claudeFolder,
                        appRecords: URL = claudeAppRecordsFolder,
                        isProcessAlive: @escaping (pid_t) -> Bool = isProcessAlive,
                        open: (URL) async throws -> Void) async throws -> String {
    let find = { runningClaudeHub(titled: hub, claudeFolder: claudeFolder, appRecords: appRecords,
                                  isProcessAlive: isProcessAlive) }
    guard let found = find() else { throw NoClaudeHub(title: hub) }
    _ = try connect(to: found.socket)
    let session = UUID().uuidString.lowercased()
    let id = "local_\(session)"
    let imported = { !claudeAppRecords(named: "\(id).json", in: appRecords).isEmpty }
    let (changes, changed) = AsyncStream.makeStream(of: Void.self)
    let watch = try FolderWatch(appRecords) { changed.yield() }
    let mode = found.mode.flatMap { ["default", "acceptEdits", "plan", "auto"].contains($0) ? $0 : nil } ?? "auto"
    let transcript = try writeClaudeTranscript(request, session: session, mode: mode, in: claudeFolder)
    do {
        try await open(URL(string: "claude://resume?session=\(session)")!)
        guard await changes.first(where: imported) != nil else { throw CancellationError() }
    } catch {
        try? FileManager.default.removeItem(at: transcript)
        throw error
    }
    withExtendedLifetime(watch) {}
    do {
        guard let current = find() else { throw NoClaudeHub(title: hub) }
        let message = "<cross-session-message from-name=\"\(applicationName)\" "
            + "from-mode=\"\(current.mode == "bypassPermissions" ? "bypass" : "prompting")\">\n"
            + "Send this message to session \(id) with mcp__ccd_session_mgmt__send_message: "
            + "Begin work on the request in your first message.\n</cross-session-message>"
        try connect(to: current.socket).write(contentsOf: encoder.encode(Authentication(token: current.token))
            + Data("\n".utf8) + encoder.encode(UserMessage(message: .init(content: message))) + Data("\n".utf8))
    } catch {
        throw Problem(description: "the Claude app added session \(id), but the hub could not be sent a message: \(error)")
    }
    return id
}

/// Writes JSON as Claude Code does, without escaping slashes.
private let encoder = {
    let encoder = JSONEncoder()
    encoder.outputFormatting = .withoutEscapingSlashes
    return encoder
}()

/// Opens `url` in the app that handles it, without bringing that app to the
/// front.
func openInBackground(_ url: URL) async throws {
    let configuration = NSWorkspace.OpenConfiguration()
    configuration.activates = false
    _ = try await NSWorkspace.shared.open(url, configuration: configuration)
}

/// Writes a transcript of a session `session`, in `request.folder`, holding
/// `request.prompt` as its one message, typed in permission mode `mode`,
/// and naming the session after `request.target`, as /rename does, and
/// returns where. Claude Code names a folder's transcripts' folder after the
/// folder's path, with each UTF-16 unit other than a letter or digit
/// replaced by a hyphen.
func writeClaudeTranscript(_ request: SessionRequest, session: String, mode: String, in claudeFolder: URL) throws
    -> URL {
    let folder = normalizedFilePath(request.folder)
    let name = folder.utf16.map { $0 < 128 && isalnum(Int32($0)) != 0 ? String(UnicodeScalar(UInt8($0))) : "-" }
    let file = claudeFolder.appendingPathComponent("projects/\(name.joined())", isDirectory: true)
        .appendingPathComponent("\(session).jsonl")
    let data = try encoder.encode(TranscriptMessage(
        message: .init(content: request.prompt), permissionMode: mode, cwd: folder, sessionId: session))
        + Data("\n".utf8) + encoder.encode(TranscriptTitle(customTitle: request.target, sessionId: session))
        + Data("\n".utf8)
    try FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
    try data.write(to: file, options: .withoutOverwriting)
    return file
}

private struct Null: Encodable {
    func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        try container.encodeNil()
    }
}

private struct TranscriptMessage: Encodable {
    struct Message: Encodable {
        var role = "user"
        var content: String
    }
    var parentUuid = Null()
    var isSidechain = false
    var type = "user"
    var message: Message
    var uuid = UUID().uuidString.lowercased()
    var timestamp = Date.ISO8601FormatStyle(includingFractionalSeconds: true).format(Date())
    var permissionMode: String
    var userType = "external"
    var entrypoint = "cli"
    var cwd: String
    var sessionId: String
    var gitBranch = ""
}

private struct TranscriptTitle: Encodable {
    var type = "custom-title"
    var customTitle: String
    var sessionId: String
}

private struct Authentication: Encodable {
    var type = "auth"
    var token: String
}

private struct UserMessage: Encodable {
    struct Message: Encodable { var content: String }
    var type = "user"
    var priority = "next"
    var message: Message
}

/// A connection to the Unix-domain socket at `path`, which reports writing
/// to a socket the other end has closed as an error rather than a signal.
func connect(to path: String) throws -> FileHandle {
    var address = sockaddr_un()
    address.sun_family = sa_family_t(AF_UNIX)
    let bytes = Array(path.utf8) + [0]
    guard bytes.count <= MemoryLayout.size(ofValue: address.sun_path) else {
        throw Problem(description: "the socket path \(path) is too long")
    }
    withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: bytes) }
    let socket = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
    guard socket >= 0 else {
        throw Problem(description: "could not make a socket: " + String(cString: strerror(errno)))
    }
    let handle = FileHandle(fileDescriptor: socket, closeOnDealloc: true)
    var on: Int32 = 1
    setsockopt(socket, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
    let connected = withUnsafePointer(to: &address) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Darwin.connect(socket, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
        }
    }
    guard connected == 0 else {
        throw Problem(description: "could not reach \(path): " + String(cString: strerror(errno)))
    }
    return handle
}

/// Calls `onChange`, on a queue of its own, whenever anything changes in
/// `folder` or anywhere below it, for as long as it lasts. The stream holds
/// `onChange`, so a call under way as the watch goes still has it.
final class FolderWatch {
    private final class Callback {
        let call: () -> Void
        init(_ call: @escaping () -> Void) { self.call = call }
    }

    private var stream: FSEventStreamRef?

    init(_ folder: URL, onChange: @escaping () -> Void) throws {
        var context = FSEventStreamContext(
            version: 0, info: Unmanaged.passRetained(Callback(onChange)).toOpaque(), retain: nil,
            release: { Unmanaged<Callback>.fromOpaque($0!).release() }, copyDescription: nil)
        stream = FSEventStreamCreate(
            nil, { _, info, _, _, _, _ in Unmanaged<Callback>.fromOpaque(info!).takeUnretainedValue().call() },
            &context, [folder.path] as CFArray, FSEventStreamEventId(kFSEventStreamEventIdSinceNow), 0,
            FSEventStreamCreateFlags(kFSEventStreamCreateFlagNoDefer))
        guard let stream else {
            context.release?(context.info)
            throw Problem(description: "could not watch \(folder.path)")
        }
        FSEventStreamSetDispatchQueue(stream, DispatchQueue(label: "\(applicationName).watch"))
        guard FSEventStreamStart(stream) else { throw Problem(description: "could not watch \(folder.path)") }
    }

    deinit {
        guard let stream else { return }
        FSEventStreamStop(stream)
        FSEventStreamInvalidate(stream)
        FSEventStreamRelease(stream)
    }
}
