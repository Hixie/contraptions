import Darwin
import Foundation

let urlScheme = "review-worktree"

/// A human-readable failure raised while parsing, resolving, or inspecting a
/// target worktree or topic, paired with its command-line exit status.
struct ReviewProblem: Error, Equatable, CustomStringConvertible {
    let description: String
    let exitCode: Int32

    init(_ description: String, exitCode: Int32 = 1) {
        self.description = description
        self.exitCode = exitCode
    }

    static func usage(_ description: String) -> ReviewProblem {
        ReviewProblem(description, exitCode: 2)
    }
}

/// What the command-line arguments ask the program to do.
enum LaunchAction: Equatable {
    case help
    case run(targets: [String], printOnly: Bool)
}

/// A target extracted from a `review-worktree:` URL or command-line argument.
enum ResolvedTarget: Equatable {
    case worktree(id: String, path: String)
    case topic(String)
}

/// A command to type into a new iTerm2 window.
struct TerminalCommand: Equatable {
    let command: String
    let closesOnSuccess: Bool

    var shellLine: String {
        closesOnSuccess ? "unset HISTFILE && \(command) && exit" : command
    }
}

/// An open pull request row from `~/.cache/github-prs.tsv`.
struct PullRequest: Equatable {
    let repo: String
    let branch: String
}

/// Output and exit status of a child process.
struct CommandOutput: Equatable {
    let status: Int32
    let stdout: String
    let stderr: String

    func checked(_ label: String) throws(ReviewProblem) -> String {
        guard status == 0 else {
            throw ReviewProblem(stderr.isEmpty ? "\(label) exited with status \(status)" : stderr)
        }
        return stdout
    }
}

typealias ProcessRunner = (String, [String], [String: String]?) throws(ReviewProblem) -> CommandOutput

private let singleCopyRelativePaths: [String: String] = [
    "contraptions": "dev/contraptions",
    "settings": "dev/settings",
    "usable-git": "dev/usable-git",
    "dogfood": "dev/commonfabric/dogfood",
    "fishfood": "dev/commonfabric/fishfood",
]

private let prefixedRepositories: [(prefix: String, relativeParent: String)] = [
    ("ℂ", "dev/commonfabric/cfs"),
    ("ω", "dev/commonfabric/weaver"),
    ("INFRA", "dev/commonfabric/infra"),
    ("deno", "dev/denoland"),
    ("cliffy", "dev/cliffy"),
]

private let repositoryAliases: [String: String] = [
    "c": "cfs",
    "w": "weaver",
    "commonfabric-weaver": "weaver",
    "web": "web-weaver",
]

private let scrubbedGitVariables = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
]

private func isControlScalar(_ scalar: Unicode.Scalar) -> Bool {
    scalar.value < 0x20 || scalar.value == 0x7F || (scalar.value >= 0x80 && scalar.value <= 0x9F)
}

/// Quotes `text` as a single printable shell word for an interactive zsh line.
/// Strings containing control characters use `$'...'` escaping so terminal
/// control bytes are never sent raw to the pseudo-terminal.
func shellWord(_ text: String) -> String {
    if !text.isEmpty && text.unicodeScalars.allSatisfy({ scalar in
        CharacterSet.alphanumerics.contains(scalar)
            || scalar == "_" || scalar == "." || scalar == "/" || scalar == "-"
    }) {
        return text
    }
    if text.unicodeScalars.contains(where: isControlScalar) {
        var escaped = "$'"
        for scalar in text.unicodeScalars {
            switch scalar {
            case "\\": escaped += "\\\\"
            case "'": escaped += "\\'"
            case "\n": escaped += "\\n"
            case "\r": escaped += "\\r"
            case "\t": escaped += "\\t"
            default:
                if isControlScalar(scalar) {
                    for byte in String(scalar).utf8 {
                        escaped += String(format: "\\x%02x", byte)
                    }
                } else {
                    escaped.unicodeScalars.append(scalar)
                }
            }
        }
        escaped += "'"
        return escaped
    }
    return "'" + text.replacingOccurrences(of: "'", with: "'\\''") + "'"
}

/// Extracts a worktree or topic identifier from a `review-worktree:` URL or a
/// bare command-line identifier.
func parseTarget(_ raw: String) throws(ReviewProblem) -> String {
    let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !trimmed.isEmpty else {
        throw .usage("Empty worktree target.")
    }

    var body = trimmed
    let head = trimmed.prefix { $0 != "/" && $0 != "?" && $0 != "#" }
    if let colon = head.firstIndex(of: ":") {
        let scheme = String(head[..<colon]).lowercased()
        guard scheme == urlScheme else {
            throw .usage("Unsupported URL scheme: \(scheme)")
        }
        let afterScheme = trimmed[trimmed.index(after: colon)...].prefix { $0 != "?" && $0 != "#" }
        if afterScheme.hasPrefix("//") && !afterScheme.hasPrefix("///") && afterScheme.count > 2 {
            throw .usage("Unsupported URL authority; write \(urlScheme):TARGET.")
        }
        guard let decoded = String(afterScheme).removingPercentEncoding else {
            throw .usage("Malformed percent-encoding in URL.")
        }
        body = decoded
        while body.hasPrefix("/") {
            body.removeFirst()
        }
        while body.hasSuffix("/") {
            body.removeLast()
        }
    }

    guard !body.isEmpty,
          !body.contains(where: \.isWhitespace),
          !body.unicodeScalars.contains(where: isControlScalar) else {
        throw .usage("Invalid worktree identifier.")
    }
    return body
}

/// Parses command-line arguments after index 0 into a startup action.
func parseLaunchArguments(_ arguments: [String]) throws(ReviewProblem) -> LaunchAction {
    var targets: [String] = []
    var printOnly = false
    var literal = false
    var index = 1
    while index < arguments.count {
        let arg = arguments[index]
        index += 1
        if !literal {
            switch arg {
            case "--":
                literal = true
                continue
            case "-h", "--help":
                return .help
            case "--print-command":
                printOnly = true
                continue
            default:
                if arg.hasPrefix("-psn_") {
                    continue
                }
                if arg.hasPrefix("-NS") || arg.hasPrefix("-Apple") {
                    if !arg.contains("=") && index < arguments.count {
                        index += 1
                    }
                    continue
                }
                if arg.hasPrefix("-") {
                    throw .usage("Unknown option: \(arg)")
                }
            }
        }
        targets.append(arg)
    }
    return .run(targets: targets, printOnly: printOnly)
}

private func isDirectory(_ path: String) -> Bool {
    var isDir: ObjCBool = false
    return FileManager.default.fileExists(atPath: path, isDirectory: &isDir) && isDir.boolValue
}

private func exactSubdirectories(_ directory: String) -> Set<String> {
    guard let entries = try? FileManager.default.contentsOfDirectory(atPath: directory) else {
        return []
    }
    var result = Set<String>()
    for entry in entries where entry != "." && entry != ".." && isDirectory("\(directory)/\(entry)") {
        result.insert(entry)
    }
    return result
}

private func isBase36Code(_ text: some StringProtocol) -> Bool {
    (text.count == 1 || text.count == 2)
        && text.allSatisfy { $0.isASCII && ($0.isNumber || $0.isLetter) }
}

private func isDigitsOnly(_ text: some StringProtocol) -> Bool {
    !text.isEmpty && text.allSatisfy { $0.isASCII && $0.isNumber }
}

/// The user's home directory, preferring `HOME` from the environment when set.
func defaultHomeDirectory() -> String {
    if let envHome = ProcessInfo.processInfo.environment["HOME"], !envHome.isEmpty {
        return envHome
    }
    return NSHomeDirectory()
}

/// Resolves an identifier or `review-worktree:` URL into a topic or a worktree
/// directory path.
func resolveTarget(_ raw: String, homeDirectory: String = defaultHomeDirectory()) throws(ReviewProblem) -> ResolvedTarget {
    let id = try parseTarget(raw)

    if id.hasPrefix("top/") {
        let number = id.dropFirst(4)
        guard isDigitsOnly(number) else {
            throw .usage("Invalid topic identifier: \(id)")
        }
        return .topic(id)
    }

    guard !id.contains("/") else {
        throw .usage("Invalid worktree identifier: \(id)")
    }

    if let relative = singleCopyRelativePaths[id] {
        return .worktree(id: id, path: "\(homeDirectory)/\(relative)")
    }

    let root: String
    let code: Substring?
    if let matched = prefixedRepositories.first(where: { id.hasPrefix($0.prefix) }) {
        root = "\(homeDirectory)/\(matched.relativeParent)"
        let rest = id.dropFirst(matched.prefix.count)
        if rest.isEmpty {
            code = nil
        } else if rest.hasPrefix("-") {
            code = rest.dropFirst()
        } else {
            code = rest
        }
    } else {
        let commonfabric = "\(homeDirectory)/dev/commonfabric"
        let repositories = exactSubdirectories(commonfabric)
        let repo: String
        if let alias = repositoryAliases[id] {
            (repo, code) = (alias, nil)
        } else if repositories.contains(id) {
            (repo, code) = (id, nil)
        } else if let hyphen = id.lastIndex(of: "-") {
            let prefix = String(id[..<hyphen])
            let resolvedRepo = repositoryAliases[prefix] ?? prefix
            guard repositoryAliases[prefix] != nil || prefix == "labs" || repositories.contains(resolvedRepo) else {
                throw .usage("Invalid worktree identifier: \(id)")
            }
            (repo, code) = (resolvedRepo, id[id.index(after: hyphen)...])
        } else if id.hasPrefix("c") || id.hasPrefix("w"),
                  let alias = repositoryAliases[String(id.prefix(1))] {
            (repo, code) = (alias, id.dropFirst())
        } else {
            (repo, code) = ("labs", id[...])
        }
        root = "\(commonfabric)/\(repo)"
    }

    guard let code else {
        return .worktree(id: id, path: "\(root)/root")
    }
    guard isBase36Code(code) else {
        throw .usage("Invalid worktree identifier: \(id)")
    }
    return .worktree(id: id, path: "\(root)/\(code.uppercased())")
}

/// Runs `executable` with `arguments` directly with `/` as its current
/// directory and `/dev/null` as standard input.
func runProcess(
    _ executable: String,
    _ arguments: [String],
    environment: [String: String]? = nil
) throws(ReviewProblem) -> CommandOutput {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: executable)
    process.arguments = arguments
    process.currentDirectoryURL = URL(fileURLWithPath: "/")
    process.standardInput = FileHandle.nullDevice
    if let environment {
        process.environment = environment
    }

    let outPipe = Pipe()
    let errPipe = Pipe()
    process.standardOutput = outPipe
    process.standardError = errPipe

    do {
        try process.run()
    } catch {
        throw ReviewProblem("\(executable): \(error.localizedDescription)")
    }

    var stderrData = Data()
    let group = DispatchGroup()
    group.enter()
    DispatchQueue.global().async {
        stderrData = errPipe.fileHandleForReading.readDataToEndOfFile()
        group.leave()
    }
    let stdoutData = outPipe.fileHandleForReading.readDataToEndOfFile()
    group.wait()
    process.waitUntilExit()

    guard let stdoutText = String(data: stdoutData, encoding: .utf8),
          let stderrText = String(data: stderrData, encoding: .utf8) else {
        throw ReviewProblem("\(executable): output was not valid UTF-8")
    }
    return CommandOutput(
        status: process.terminationStatus,
        stdout: stdoutText.trimmingCharacters(in: CharacterSet(charactersIn: "\r\n")),
        stderr: stderrText.trimmingCharacters(in: CharacterSet(charactersIn: "\r\n"))
    )
}

private func gitEnvironment() -> [String: String] {
    var env = ProcessInfo.processInfo.environment
    for key in scrubbedGitVariables {
        env.removeValue(forKey: key)
    }
    env["GIT_TERMINAL_PROMPT"] = "0"
    return env
}

/// Parses the tab-separated pull-request rows maintained by `github-hookbar`.
func parsePullRequests(_ text: String) -> [PullRequest] {
    text.split(whereSeparator: \.isNewline).compactMap { line in
        let fields = line.split(separator: "\t", omittingEmptySubsequences: false)
        guard fields.count == 3,
              !fields[0].isEmpty,
              !fields[1].isEmpty,
              isDigitsOnly(fields[2]),
              let number = Int(fields[2]),
              number > 0 else {
            return nil
        }
        return PullRequest(repo: String(fields[0]), branch: String(fields[1]))
    }
}

/// Reads `~/.cache/github-prs.tsv` under a shared `flock(2)` lock matching
/// `github-hookbar`'s exclusive write lock.
func readPullRequests(homeDirectory: String) throws(ReviewProblem) -> [PullRequest] {
    let path = "\(homeDirectory)/.cache/github-prs.tsv"
    var fd: Int32 = -1
    repeat {
        fd = Darwin.open(path, O_RDONLY | O_SHLOCK | O_CLOEXEC)
    } while fd < 0 && errno == EINTR
    if fd < 0 {
        if errno == ENOENT {
            return []
        }
        throw ReviewProblem("\(path): \(String(cString: strerror(errno)))")
    }
    let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
    defer { try? handle.close() }
    let data: Data
    do {
        data = try handle.readToEnd() ?? Data()
    } catch {
        throw ReviewProblem("\(path): \(error.localizedDescription)")
    }
    guard let text = String(data: data, encoding: .utf8) else {
        throw ReviewProblem("\(path): contents are not valid UTF-8")
    }
    return parsePullRequests(text)
}

/// Extracts `owner/name` in lowercase from an HTTPS, SSH, or SCP GitHub remote URL.
func githubRepositorySlug(_ remoteURL: String) -> String? {
    var trimmed = remoteURL.trimmingCharacters(in: .whitespacesAndNewlines)
    while trimmed.hasSuffix("/") {
        trimmed.removeLast()
    }
    if trimmed.hasSuffix(".git") {
        trimmed.removeLast(4)
    }

    let rawPath: Substring
    if trimmed.contains("://") {
        guard let parsed = URL(string: trimmed),
              parsed.host?.lowercased() == "github.com" else {
            return nil
        }
        rawPath = parsed.path.drop(while: { $0 == "/" })
    } else if let colon = trimmed.firstIndex(of: ":") {
        let hostPart = trimmed[..<colon]
        guard !hostPart.contains("/") else {
            return nil
        }
        let host = hostPart.firstIndex(of: "@").map { hostPart[hostPart.index(after: $0)...] } ?? hostPart
        guard host.lowercased() == "github.com" else {
            return nil
        }
        rawPath = trimmed[trimmed.index(after: colon)...].drop(while: { $0 == "/" })
    } else {
        return nil
    }

    let parts = rawPath.split(separator: "/", omittingEmptySubsequences: false)
    guard parts.count == 2, !parts[0].isEmpty, !parts[1].isEmpty else {
        return nil
    }
    return "\(parts[0])/\(parts[1])".lowercased()
}

private func defaultMainBranch() -> String {
    if let main = ProcessInfo.processInfo.environment["MAIN"], !main.isEmpty {
        return main
    }
    return "main"
}

/// Resolves a raw target string or `review-worktree:` URL into the terminal
/// command to run in iTerm2.
func resolveCommand(
    _ raw: String,
    homeDirectory: String = defaultHomeDirectory(),
    mainBranch: String = defaultMainBranch(),
    pullRequestsLoader: (String) throws(ReviewProblem) -> [PullRequest] = readPullRequests,
    runner: ProcessRunner = runProcess
) throws(ReviewProblem) -> TerminalCommand {
    switch try resolveTarget(raw, homeDirectory: homeDirectory) {
    case .topic(let topic):
        return TerminalCommand(command: "l \(topic)", closesOnSuccess: true)

    case .worktree(let id, let path):
        do throws(ReviewProblem) {
            guard isDirectory(path) else {
                throw ReviewProblem("folder does not exist (\(path))")
            }
            let quotedPath = shellWord(path)
            let openWorktree = TerminalCommand(command: "cd -- \(quotedPath) && l", closesOnSuccess: false)
            guard FileManager.default.fileExists(atPath: "\(path)/.git") else {
                return openWorktree
            }

            let env = gitEnvironment()
            let headCheck = try runner(
                "/usr/bin/git",
                ["--no-optional-locks", "-C", path, "rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
                env
            )
            if headCheck.status != 0 {
                return openWorktree
            }

            let upstreamOut = try runner(
                "/usr/bin/git",
                ["--no-optional-locks", "-C", path, "remote", "get-url", "upstream"],
                env
            )
            let remote: String
            let remoteURL: String?
            if upstreamOut.status == 0 {
                remote = "upstream"
                remoteURL = upstreamOut.stdout
            } else {
                remote = "origin"
                let originOut = try runner(
                    "/usr/bin/git",
                    ["--no-optional-locks", "-C", path, "remote", "get-url", "origin"],
                    env
                )
                remoteURL = originOut.status == 0 ? originOut.stdout : nil
            }

            let comparison = "refs/remotes/\(remote)/\(mainBranch)"
            let countText = try runner(
                "/usr/bin/git",
                ["--no-optional-locks", "-C", path, "rev-list", "--count", "--end-of-options", "\(comparison)..HEAD"],
                env
            ).checked("git rev-list")
            guard let commitCount = Int(countText) else {
                throw ReviewProblem("unexpected git rev-list count: \(countText)")
            }

            if commitCount == 0 {
                return openWorktree
            }
            if commitCount >= 2 {
                return TerminalCommand(command: "cd -- \(quotedPath) && c --separate", closesOnSuccess: true)
            }

            let branchOut = try runner(
                "/usr/bin/git",
                ["--no-optional-locks", "-C", path, "symbolic-ref", "--quiet", "--short", "HEAD"],
                env
            )
            let branch = (branchOut.status == 0 && !branchOut.stdout.isEmpty) ? branchOut.stdout : nil
            let hasPR: Bool
            if let branch, let repoSlug = remoteURL.flatMap(githubRepositorySlug) {
                hasPR = try pullRequestsLoader(homeDirectory).contains {
                    $0.branch == branch && $0.repo.lowercased() == repoSlug
                }
            } else {
                hasPR = false
            }

            let reviewCommand = hasPR ? "c" : "c --separate"
            return TerminalCommand(command: "cd -- \(quotedPath) && \(reviewCommand)", closesOnSuccess: true)
        } catch {
            throw ReviewProblem("\(id): \(error.description)", exitCode: error.exitCode)
        }
    }
}

/// Builds the shell command typed into iTerm2 when a `review-worktree:` URL is
/// opened, formatting a printable diagnostic command when resolution fails.
func urlShellLine(
    _ urlString: String,
    homeDirectory: String = defaultHomeDirectory(),
    mainBranch: String = defaultMainBranch(),
    pullRequestsLoader: (String) throws(ReviewProblem) -> [PullRequest] = readPullRequests,
    runner: ProcessRunner = runProcess
) -> String {
    do throws(ReviewProblem) {
        return try resolveCommand(
            urlString,
            homeDirectory: homeDirectory,
            mainBranch: mainBranch,
            pullRequestsLoader: pullRequestsLoader,
            runner: runner
        ).shellLine
    } catch {
        return "unset HISTFILE && printf '%s\\n' \(shellWord("review-worktree: \(error.description)")) >&2"
    }
}

private let newITermWindowScript = """
on run argv
  tell application "iTerm2"
    set wanted to missing value
    if (count of windows) > 0 then set wanted to bounds of window 1
    set made to create window with default profile
    if wanted is not missing value then set bounds of made to wanted
    tell current session of made to write text ((character id 21) & (item 1 of argv))
    activate
  end tell
end run
"""

/// Opens a new iTerm2 window matching the frontmost iTerm2 window's bounds and
/// types `shellLine` after a Ctrl-U line clear.
func openInITerm2(_ shellLine: String, runner: ProcessRunner = runProcess) throws(ReviewProblem) {
    _ = try runner("/usr/bin/osascript", ["-e", newITermWindowScript, "--", shellLine], nil).checked("osascript")
}
