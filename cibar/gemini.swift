import AppKit
import Foundation
import SQLite3

let antigravityBundleIdentifier = "com.google.antigravity"
let antigravityFolder = URL(fileURLWithPath: NSHomeDirectory())
    .appendingPathComponent(".gemini/antigravity", isDirectory: true)
let antigravityDaemonFolder = antigravityFolder.appendingPathComponent("daemon", isDirectory: true)
let antigravityDatabaseURL = antigravityFolder.appendingPathComponent("conversation_summaries.db")

/// Connection metadata for a running Antigravity language server instance,
/// read from `~/.gemini/antigravity/daemon/hub_*.json`.
struct AntigravityHub: Decodable, Equatable {
    var pid: pid_t
    var httpPort: Int
    var csrfToken: String
}

enum GeminiSessionError: Error, CustomStringConvertible, Equatable {
    case notRunning
    case failed(String)

    var description: String {
        switch self {
        case .notRunning: "Antigravity is not running"
        case .failed(let message): message
        }
    }
}

/// Whether `pid` currently refers to a live process owned by the current user.
func isProcessAlive(_ pid: pid_t) -> Bool {
    pid > 0 && kill(pid, 0) == 0
}

/// Running Antigravity language servers whose hub files record a live PID,
/// newest file first.
func runningAntigravityHubs(in daemonFolder: URL = antigravityDaemonFolder,
                            isProcessAlive: (pid_t) -> Bool = isProcessAlive) -> [AntigravityHub] {
    guard let files = try? FileManager.default.contentsOfDirectory(
        at: daemonFolder, includingPropertiesForKeys: [.contentModificationDateKey],
        options: [.skipsHiddenFiles]) else { return [] }
    let candidates = files
        .filter { $0.lastPathComponent.hasPrefix("hub_") && $0.pathExtension == "json" }
        .map { file in
            let modified = (try? file.resourceValues(forKeys: [.contentModificationDateKey]))?.contentModificationDate
                ?? .distantPast
            return (file: file, modified: modified)
        }
        .sorted { a, b in
            a.modified != b.modified ? a.modified > b.modified : a.file.lastPathComponent > b.file.lastPathComponent
        }
    return candidates.compactMap { entry in
        guard let data = try? Data(contentsOf: entry.file),
              let hub = try? JSONDecoder().decode(AntigravityHub.self, from: data),
              (1...65535).contains(hub.httpPort), !hub.csrfToken.isEmpty,
              isProcessAlive(hub.pid) else { return nil }
        return hub
    }
}

/// A canonical file-system path with symlinks resolved and trailing slashes removed.
func normalizedFilePath(_ url: URL) -> String {
    let path = url.resolvingSymlinksInPath().standardizedFileURL.path
    return path.count > 1 && path.hasSuffix("/") ? String(path.dropLast()) : path
}

/// Looks up the Antigravity `project_id` whose recorded `workspace_uris`
/// includes `folder`, matching after symlink resolution and trailing-slash
/// normalization.
func resolveAntigravityProjectID(for folder: URL, databaseURL: URL = antigravityDatabaseURL) -> String? {
    guard FileManager.default.fileExists(atPath: databaseURL.path) else { return nil }
    var db: OpaquePointer?
    defer {
        if let db { sqlite3_close(db) }
    }
    guard sqlite3_open_v2(databaseURL.path, &db, SQLITE_OPEN_READONLY, nil) == SQLITE_OK, let db else {
        let message = db.map { String(cString: sqlite3_errmsg($0)) } ?? "open failed"
        log("cannot open \(databaseURL.path): \(message)")
        return nil
    }
    let query = """
        SELECT workspace_uris, project_id FROM conversation_summaries
        WHERE workspace_uris != '' AND project_id != ''
        ORDER BY last_modified_time DESC
        """
    var statement: OpaquePointer?
    guard sqlite3_prepare_v2(db, query, -1, &statement, nil) == SQLITE_OK else {
        log("cannot query \(databaseURL.path): \(String(cString: sqlite3_errmsg(db)))")
        return nil
    }
    defer { sqlite3_finalize(statement) }
    let target = normalizedFilePath(folder)
    while true {
        let step = sqlite3_step(statement)
        if step == SQLITE_DONE { break }
        guard step == SQLITE_ROW else {
            log("cannot step \(databaseURL.path): \(String(cString: sqlite3_errmsg(db)))")
            return nil
        }
        guard let urisPointer = sqlite3_column_text(statement, 0),
              let projectPointer = sqlite3_column_text(statement, 1) else { continue }
        let urisText = String(cString: urisPointer)
        let projectID = String(cString: projectPointer)
        guard let uris = try? JSONDecoder().decode([String].self, from: Data(urisText.utf8)) else { continue }
        if uris.compactMap(URL.init(string:)).contains(where: { $0.isFileURL && normalizedFilePath($0) == target }) {
            return projectID
        }
    }
    return nil
}

private struct CreateConversationRequest: Encodable {
    struct PromptPart: Encodable {
        var text: String
    }

    var title: String
    var projectId: String?
    var prompt: [PromptPart]
}

private struct CreateConversationResponse: Decodable {
    struct Conversation: Decodable {
        var id: String?
    }

    var id: String?
    var conversation: Conversation?
}

/// Starts a new Antigravity conversation through `ConversationService/CreateConversation`
/// and returns its conversation ID.
func startGeminiSession(
    _ request: SessionRequest,
    daemonFolder: URL = antigravityDaemonFolder,
    databaseURL: URL = antigravityDatabaseURL,
    isProcessAlive: (pid_t) -> Bool = isProcessAlive,
    session: URLSession = .shared
) async throws -> String {
    let hubs = runningAntigravityHubs(in: daemonFolder, isProcessAlive: isProcessAlive)
    guard !hubs.isEmpty else {
        throw GeminiSessionError.notRunning
    }
    let projectID = resolveAntigravityProjectID(for: request.folder, databaseURL: databaseURL)
    let payload = CreateConversationRequest(
        title: request.target,
        projectId: projectID,
        prompt: [CreateConversationRequest.PromptPart(text: request.prompt)])
    let body = try JSONEncoder().encode(payload)

    var lastTransportError: Error?
    for hub in hubs {
        guard let url = URL(string: "http://127.0.0.1:\(hub.httpPort)/product.v1.ConversationService/CreateConversation") else {
            throw GeminiSessionError.failed("invalid Antigravity port \(hub.httpPort)")
        }
        var urlRequest = URLRequest(url: url)
        urlRequest.httpMethod = "POST"
        urlRequest.setValue("application/json", forHTTPHeaderField: "Content-Type")
        urlRequest.setValue("1", forHTTPHeaderField: "Connect-Protocol-Version")
        urlRequest.setValue(hub.csrfToken, forHTTPHeaderField: "x-antigravity-csrf-token")
        urlRequest.httpBody = body

        let data: Data
        let response: URLResponse
        do {
            (data, response) = try await session.data(for: urlRequest)
        } catch {
            // Try the next live hub if this port is unreachable or shutting down.
            lastTransportError = error
            continue
        }
        guard let http = response as? HTTPURLResponse else {
            throw GeminiSessionError.failed("CreateConversation returned an unexpected response")
        }
        guard (200..<300).contains(http.statusCode) else {
            let detail = String(decoding: data, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
            throw GeminiSessionError.failed("CreateConversation failed (\(http.statusCode))"
                + (detail.isEmpty ? "" : ": \(detail)"))
        }
        let decoded: CreateConversationResponse
        do {
            decoded = try JSONDecoder().decode(CreateConversationResponse.self, from: data)
        } catch {
            throw GeminiSessionError.failed("CreateConversation returned unreadable JSON: \(error.localizedDescription)")
        }
        guard let id = decoded.conversation?.id ?? decoded.id, !id.isEmpty else {
            throw GeminiSessionError.failed("CreateConversation returned no conversation ID")
        }
        return id
    }
    throw GeminiSessionError.failed(
        "CreateConversation failed: \(lastTransportError?.localizedDescription ?? "unreachable")")
}

/// Brings Antigravity to the front, launching it if it is not running.
func activateAntigravityApp() {
    guard let appURL = NSWorkspace.shared.urlForApplication(withBundleIdentifier: antigravityBundleIdentifier) else {
        log("could not activate Antigravity: application not found")
        return
    }
    NSWorkspace.shared.openApplication(at: appURL, configuration: NSWorkspace.OpenConfiguration()) { _, error in
        if let error {
            log("could not open Antigravity: \(error)")
        }
    }
}
