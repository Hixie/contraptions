import Darwin
import Foundation

let urlScheme = "review-worktree"
let defaultResolverRelativePath = ".config/review-worktree/resolve"

private let shellReservedWords: Set<String> = [
    "!", "if", "then", "else", "elif", "fi", "for", "in", "while", "until",
    "do", "done", "repeat", "case", "esac", "select", "function", "time",
    "coproc", "nocorrect", "noglob", "builtin", "exec",
]

/// A human-readable failure raised while parsing a target, running the
/// resolver, or launching iTerm2, paired with its command-line exit status.
struct ReviewProblem: Error, Equatable, CustomStringConvertible {
    let description: String
    let exitCode: Int32

    init(_ description: String, exitCode: Int32 = 1) {
        self.description = sanitizeForDisplay(description)
        self.exitCode = exitCode
    }

    static func usage(_ description: String) -> ReviewProblem {
        ReviewProblem(description, exitCode: 2)
    }
}

/// What the command-line arguments ask the program to do.
enum LaunchAction: Equatable {
    case help
    case run(targets: [String], printOnly: Bool, resolver: String?)
}

/// A command to type into a new iTerm2 window.
struct TerminalCommand: Equatable {
    let directory: String?
    let command: String
    let closesOnSuccess: Bool

    var shellLine: String {
        let grouped = isSimpleShellCommand(command) ? command : "eval -- \(shellWord(command))"
        let body = directory.map { "cd -- \(shellWord($0)) && \(grouped)" } ?? grouped
        return closesOnSuccess ? "unset HISTFILE && \(body) && exit" : body
    }
}

/// Raw output and termination state of a child process.
struct ProcessResult: Equatable {
    let status: Int32
    let uncaughtSignal: Bool
    let stdout: Data
    let stderr: String

    func checked(_ label: String) throws(ReviewProblem) -> Data {
        guard !uncaughtSignal && status == 0 else {
            let fallback = uncaughtSignal
                ? "\(label) terminated by signal \(status)"
                : "\(label) exited with status \(status)"
            let code: Int32 = (!uncaughtSignal && (1...255).contains(status)) ? status : 1
            throw ReviewProblem(stderr.isEmpty ? fallback : stderr, exitCode: code)
        }
        return stdout
    }
}

typealias ProcessRunner = (String, [String], [String: String]?) throws(ReviewProblem) -> ProcessResult

private func isControlScalar(_ scalar: Unicode.Scalar) -> Bool {
    scalar.value < 0x20 || scalar.value == 0x7F || (scalar.value >= 0x80 && scalar.value <= 0x9F)
}

private func isDisallowedTargetScalar(_ scalar: Unicode.Scalar) -> Bool {
    isControlScalar(scalar) || scalar.value == 0xFEFF
}

private func isSafeBareShellScalar(_ scalar: Unicode.Scalar) -> Bool {
    (scalar >= "a" && scalar <= "z")
        || (scalar >= "A" && scalar <= "Z")
        || (scalar >= "0" && scalar <= "9")
        || scalar == "_" || scalar == "." || scalar == "/" || scalar == "-"
}

private func isSimpleShellCommand(_ command: String) -> Bool {
    let words = command.split(separator: " ", omittingEmptySubsequences: false)
    guard let first = words.first, !shellReservedWords.contains(String(first)) else {
        return false
    }
    return words.allSatisfy { !$0.isEmpty && $0.unicodeScalars.allSatisfy(isSafeBareShellScalar) }
}

/// Replaces terminal control scalars and `U+FEFF` with `\xHH` escapes so
/// diagnostics written to a terminal never emit raw escape sequences.
func sanitizeForDisplay(_ text: String) -> String {
    guard text.unicodeScalars.contains(where: isDisallowedTargetScalar) else {
        return text
    }
    var out = ""
    for scalar in text.unicodeScalars {
        if isDisallowedTargetScalar(scalar) {
            for byte in scalar.utf8 {
                out += String(format: "\\x%02x", byte)
            }
        } else {
            out.unicodeScalars.append(scalar)
        }
    }
    return out
}

/// Quotes `text` as a single printable shell word for an interactive zsh line.
/// Escapes every single-quote scalar at the Unicode-scalar level so combining
/// marks after `'` never bypass quoting, and hex-escapes control characters in
/// `$'...'` form so raw control bytes are never sent to the pseudo-terminal.
func shellWord(_ text: String) -> String {
    if !text.isEmpty && text.unicodeScalars.allSatisfy(isSafeBareShellScalar) {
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
                    for byte in scalar.utf8 {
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
    var quoted = "'"
    for scalar in text.unicodeScalars {
        if scalar == "'" {
            quoted += "'\\''"
        } else {
            quoted.unicodeScalars.append(scalar)
        }
    }
    quoted += "'"
    return quoted
}

/// Extracts a normalized slash-delimited target string from a `review-worktree:`
/// URL or bare command-line argument, rejecting whitespace, control scalars,
/// `U+FEFF`, empty path segments, and `.` or `..` traversal segments.
func parseTarget(_ raw: String) throws(ReviewProblem) -> String {
    let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !trimmed.isEmpty else {
        throw .usage("Empty target.")
    }
    guard !trimmed.contains(where: \.isWhitespace),
          !trimmed.unicodeScalars.contains(where: isDisallowedTargetScalar) else {
        throw .usage("Invalid target: \(trimmed)")
    }

    let scalars = trimmed.unicodeScalars
    let headEnd = scalars.firstIndex { $0 == "/" || $0 == "?" || $0 == "#" } ?? scalars.endIndex
    let body: String
    if let colon = scalars[..<headEnd].firstIndex(of: ":") {
        let scheme = String(scalars[..<colon]).lowercased()
        guard scheme == urlScheme else {
            throw .usage("Unsupported URL scheme in \(trimmed)")
        }
        let afterColon = scalars[scalars.index(after: colon)...]
        let pathEnd = afterColon.firstIndex { $0 == "?" || $0 == "#" } ?? afterColon.endIndex
        var slice = afterColon[..<pathEnd]
        if slice.starts(with: "//".unicodeScalars) && !slice.starts(with: "///".unicodeScalars) {
            throw .usage("Unsupported URL authority in \(trimmed); write \(urlScheme):TARGET.")
        }
        if slice.starts(with: "///".unicodeScalars) {
            slice = slice.dropFirst(3)
        } else if slice.first == "/" {
            slice = slice.dropFirst()
        }
        if slice.last == "/" {
            slice = slice.dropLast()
        }
        guard let decoded = String(slice).removingPercentEncoding else {
            throw .usage("Malformed percent-encoding in \(trimmed)")
        }
        body = decoded
    } else {
        body = trimmed
    }

    let validSegments = !body.isEmpty
        && !body.contains(where: \.isWhitespace)
        && !body.unicodeScalars.contains(where: isDisallowedTargetScalar)
        && body.unicodeScalars.split(separator: "/", omittingEmptySubsequences: false).allSatisfy { segment in
            !segment.isEmpty
                && !segment.elementsEqual(".".unicodeScalars)
                && !segment.elementsEqual("..".unicodeScalars)
        }
    guard validSegments else {
        throw .usage("Invalid target: \(trimmed)")
    }
    return body
}

/// Parses command-line arguments after index 0 into a startup action.
func parseLaunchArguments(_ arguments: [String]) throws(ReviewProblem) -> LaunchAction {
    var targets: [String] = []
    var printOnly = false
    var resolver: String?
    var literal = false
    var index = 1
    while index < arguments.count {
        let arg = arguments[index]
        index += 1
        if literal {
            targets.append(arg)
            continue
        }
        switch arg {
        case "--":
            literal = true
        case "-h", "--help":
            return .help
        case "--print-command":
            printOnly = true
        case "--resolver":
            guard index < arguments.count else {
                throw .usage("Missing path after --resolver.")
            }
            let value = arguments[index]
            index += 1
            guard !value.isEmpty else {
                throw .usage("Empty --resolver path.")
            }
            resolver = value
        case _ where arg.hasPrefix("--resolver="):
            let value = String(arg.dropFirst("--resolver=".count))
            guard !value.isEmpty else {
                throw .usage("Empty --resolver path.")
            }
            resolver = value
        case _ where arg.hasPrefix("-psn_"):
            break
        case _ where arg.hasPrefix("-NS") || arg.hasPrefix("-Apple"):
            if !arg.contains("=") && index < arguments.count {
                index += 1
            }
        case _ where arg.hasPrefix("-"):
            throw .usage("Unknown option: \(arg)")
        default:
            targets.append(arg)
        }
    }
    return .run(targets: targets, printOnly: printOnly, resolver: resolver)
}

/// Selects the resolver executable path from an explicit option,
/// `REVIEW_WORKTREE_RESOLVER`, or `~/.config/review-worktree/resolve`.
func resolveExecutablePath(
    explicit: String? = nil,
    environment: [String: String] = ProcessInfo.processInfo.environment
) -> String {
    if let explicit, !explicit.isEmpty {
        return explicit
    }
    if let envPath = environment["REVIEW_WORKTREE_RESOLVER"], !envPath.isEmpty {
        return envPath
    }
    let home = (environment["HOME"].flatMap { $0.isEmpty ? nil : $0 }) ?? NSHomeDirectory()
    return "\(home)/\(defaultResolverRelativePath)"
}

/// Runs `executable` with `arguments` directly with `/` as its current
/// directory and `/dev/null` as standard input.
func runProcess(
    _ executable: String,
    _ arguments: [String],
    environment: [String: String]? = nil
) throws(ReviewProblem) -> ProcessResult {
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
    let outRead = outPipe.fileHandleForReading
    let errRead = errPipe.fileHandleForReading
    defer {
        try? outRead.close()
        try? errRead.close()
    }
    process.standardOutput = outPipe
    process.standardError = errPipe

    do {
        try process.run()
    } catch {
        try? outPipe.fileHandleForWriting.close()
        try? errPipe.fileHandleForWriting.close()
        throw ReviewProblem("\(executable): \(error.localizedDescription)")
    }
    defer {
        process.waitUntilExit()
    }

    var stderrData = Data()
    var stderrReadError: (any Error)?
    let group = DispatchGroup()
    group.enter()
    DispatchQueue.global().async {
        do {
            stderrData = try errRead.readToEnd() ?? Data()
        } catch {
            stderrReadError = error
        }
        group.leave()
    }
    let stdoutData: Data
    do {
        stdoutData = try outRead.readToEnd() ?? Data()
    } catch {
        group.wait()
        throw ReviewProblem("\(executable): \(error.localizedDescription)")
    }
    group.wait()
    process.waitUntilExit()
    if let stderrReadError {
        throw ReviewProblem("\(executable): \(stderrReadError.localizedDescription)")
    }

    guard let stderrText = String(data: stderrData, encoding: .utf8) else {
        throw ReviewProblem("\(executable): standard error was not valid UTF-8")
    }
    return ProcessResult(
        status: process.terminationStatus,
        uncaughtSignal: process.terminationReason == .uncaughtSignal,
        stdout: stdoutData,
        stderr: stderrText.trimmingCharacters(in: CharacterSet(charactersIn: "\r\n"))
    )
}

/// Parses the resolver's `MODE\0DIRECTORY\0COMMAND` output into a terminal
/// command.
func parseResolverOutput(_ data: Data) throws(ReviewProblem) -> TerminalCommand {
    guard !data.isEmpty else {
        throw ReviewProblem("resolver produced empty output")
    }
    let fields = data.split(separator: 0, omittingEmptySubsequences: false)
    guard fields.count == 3 else {
        throw ReviewProblem("resolver output must contain 3 NUL-separated fields (got \(fields.count))")
    }
    guard let mode = String(bytes: fields[0], encoding: .utf8),
          let dirField = String(bytes: fields[1], encoding: .utf8),
          let cmdField = String(bytes: fields[2], encoding: .utf8) else {
        throw ReviewProblem("resolver output is not valid UTF-8")
    }

    let closesOnSuccess: Bool
    switch mode {
    case "close":
        closesOnSuccess = true
    case "keep":
        closesOnSuccess = false
    default:
        throw ReviewProblem("invalid resolver mode: \(mode)")
    }

    if !dirField.isEmpty && dirField.utf8.first != UInt8(ascii: "/") {
        throw ReviewProblem("resolver directory must be an absolute path: \(dirField)")
    }

    guard cmdField.contains(where: { !$0.isWhitespace }),
          !cmdField.unicodeScalars.contains(where: isControlScalar) else {
        throw ReviewProblem("invalid resolver command")
    }

    return TerminalCommand(
        directory: dirField.isEmpty ? nil : dirField,
        command: cmdField,
        closesOnSuccess: closesOnSuccess
    )
}

/// Resolves a raw target string or `review-worktree:` URL by running the
/// configured resolver executable.
func resolveCommand(
    _ raw: String,
    resolver: String? = nil,
    environment: [String: String] = ProcessInfo.processInfo.environment,
    runner: ProcessRunner = runProcess
) throws(ReviewProblem) -> TerminalCommand {
    let target = try parseTarget(raw)
    let executable = resolveExecutablePath(explicit: resolver, environment: environment)
    let output = try runner(executable, [target], environment).checked(executable)
    do throws(ReviewProblem) {
        return try parseResolverOutput(output)
    } catch {
        throw ReviewProblem("\(target): \(error.description)", exitCode: error.exitCode)
    }
}

/// Builds the shell command typed into iTerm2 when a `review-worktree:` URL is
/// opened, formatting a printable diagnostic command when resolution fails.
func urlShellLine(
    _ urlString: String,
    resolver: String? = nil,
    environment: [String: String] = ProcessInfo.processInfo.environment,
    runner: ProcessRunner = runProcess
) -> String {
    do throws(ReviewProblem) {
        return try resolveCommand(
            urlString,
            resolver: resolver,
            environment: environment,
            runner: runner
        ).shellLine
    } catch {
        return "printf '%s\\n' \(shellWord("review-worktree: \(error.description)")) >&2"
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

/// Writes `line` followed by a newline to standard error, ignoring broken-pipe
/// errors.
func writeStderr(_ line: String) {
    try? FileHandle.standardError.write(contentsOf: Data((line + "\n").utf8))
}

/// Resolves and opens (or prints) each target in order, continuing after errors
/// and returning the highest non-zero exit code encountered.
func runTargets(
    _ targets: [String],
    printOnly: Bool,
    resolver: String?,
    environment: [String: String] = ProcessInfo.processInfo.environment,
    runner: ProcessRunner = runProcess,
    opener: ((String) throws(ReviewProblem) -> Void)? = nil,
    stdoutWriter: (String) -> Void = { print($0) },
    stderrWriter: (String) -> Void = writeStderr
) -> Int32 {
    var exitCode: Int32 = 0
    for raw in targets {
        do throws(ReviewProblem) {
            let command = try resolveCommand(raw, resolver: resolver, environment: environment, runner: runner)
            if printOnly {
                stdoutWriter(command.shellLine)
            } else if let opener {
                try opener(command.shellLine)
            } else {
                try openInITerm2(command.shellLine, runner: runner)
            }
        } catch {
            stderrWriter("review-worktree: \(error.description)")
            exitCode = max(exitCode, error.exitCode)
        }
    }
    return exitCode
}
