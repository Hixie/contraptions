import Darwin
import Foundation

// Tests for review-worktree URL parsing, resolver output decoding, terminal
// quoting, AppleScript invocation, target batching, and the CLI executable.
// Run with `make test`.

var failures = 0

func expect(_ condition: Bool, _ message: String, line: Int = #line) {
    if !condition {
        print("FAIL (line \(line)): \(message)")
        failures += 1
    }
}

func expectEqual<T: Equatable>(_ actual: T, _ expected: T, _ label: String, line: Int = #line) {
    if actual != expected {
        print("FAIL (line \(line)): \(label): got \(actual), expected \(expected)")
        failures += 1
    }
}

func expectThrows<T>(_ expectedExitCode: Int32, _ expectedSubstring: String, _ label: String, _ expression: @autoclosure () throws(ReviewProblem) -> T, line: Int = #line) {
    do throws(ReviewProblem) {
        let value = try expression()
        print("FAIL (line \(line)): \(label): unexpectedly succeeded with \(value)")
        failures += 1
    } catch {
        expectEqual(error.exitCode, expectedExitCode, "\(label) exit code", line: line)
        expect(
            error.description.contains(expectedSubstring),
            "\(label) message \(error.description) missing \(expectedSubstring)",
            line: line
        )
    }
}

func makeDirectory(_ path: String) {
    try! FileManager.default.createDirectory(atPath: path, withIntermediateDirectories: true)
}

func writeExecutable(_ path: String, _ contents: String) {
    try! contents.write(toFile: path, atomically: true, encoding: .utf8)
    try! FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: path)
}

func nulFields(_ mode: String, _ directory: String, _ command: String) -> Data {
    var data = Data(mode.utf8)
    data.append(0)
    data.append(Data(directory.utf8))
    data.append(0)
    data.append(Data(command.utf8))
    return data
}

func openFileDescriptorCount() -> Int {
    (0..<256).filter { fcntl($0, F_GETFD) != -1 }.count
}

func testShellWord() {
    expectEqual(shellWord("/tmp/plain-dir_1.2/a"), "/tmp/plain-dir_1.2/a", "plain ASCII path")
    expectEqual(shellWord("/tmp/with space/a"), "'/tmp/with space/a'", "path with space")
    expectEqual(shellWord("/tmp/it's/a"), "'/tmp/it'\\''s/a'", "path with single quote")
    expectEqual(shellWord("/tmp/unicode-ℂ/a"), "'/tmp/unicode-ℂ/a'", "non-ASCII path single-quoted")
    expectEqual(
        shellWord("/tmp/x'\u{0301};touch /tmp/pwn;#"),
        "'/tmp/x'\\''\u{0301};touch /tmp/pwn;#'",
        "single quote followed by combining mark is escaped"
    )
    expectEqual(shellWord(""), "''", "empty string")
    expectEqual(shellWord("a\\b"), "'a\\b'", "backslash without control chars uses single quotes")
    expectEqual(shellWord("line1\nline2\rline3\t'\\x"), "$'line1\\nline2\\rline3\\t\\'\\\\x'", "newlines cr tabs quotes backslashes")

    let withControls = "bad\u{03}ctrl\u{15}clear\u{7f}del\u{85}nel"
    let quoted = shellWord(withControls)
    expectEqual(quoted, "$'bad\\x03ctrl\\x15clear\\x7fdel\\xc2\\x85nel'", "control scalars hex-escaped")
    expect(
        !quoted.unicodeScalars.contains(where: { $0.value < 0x20 || $0.value == 0x7F || ($0.value >= 0x80 && $0.value <= 0x9F) }),
        "quoted output contains zero raw control scalars"
    )

    // Round-trip adversarial strings through `/bin/zsh -f` to verify exact byte recovery.
    for sample in [
        "/tmp/x'\u{0301};echo nope;#",
        withControls,
        "hex\u{1b}FFafter",
        "line1\nline2\r\t'\"\\",
    ] {
        let out = try! runProcess("/bin/zsh", ["-f", "-c", "printf '%s' \(shellWord(sample))"]).checked("zsh")
        expectEqual(out, Data(sample.utf8), "zsh round-trip for \(sanitizeForDisplay(sample))")
    }
}

func testParseTarget() {
    expectEqual(try? parseTarget("alpha"), "alpha", "bare target")
    expectEqual(try? parseTarget("  ℂW2 \n"), "ℂW2", "trimmed bare Unicode target")
    expectEqual(try? parseTarget("review-worktree:alpha"), "alpha", "scheme without slashes")
    expectEqual(try? parseTarget("REVIEW-WORKTREE:BETA-2"), "BETA-2", "uppercase scheme")
    expectEqual(try? parseTarget("review-worktree:///alpha/"), "alpha", "three-slash empty authority")
    expectEqual(try? parseTarget("review-worktree:/alpha"), "alpha", "single leading slash")
    expectEqual(try? parseTarget("review-worktree:%E2%84%82W2"), "ℂW2", "percent-encoded Unicode")
    expectEqual(try? parseTarget("review-worktree:%CF%89W3?cid=123#footer"), "ωW3", "query and fragment stripped")
    expectEqual(try? parseTarget("review-worktree:alpha?\u{0301}query"), "alpha", "combining mark after ? still strips query")
    expectEqual(try? parseTarget("review-worktree:alpha#\u{0301}frag"), "alpha", "combining mark after # still strips fragment")
    expectEqual(try? parseTarget("review-worktree:group/item/42"), "group/item/42", "multi-segment target")
    expectEqual(try? parseTarget("review-worktree:///top%2F4577/"), "top/4577", "three-slash encoded slash target")

    for empty in ["", "   "] {
        expectThrows(2, "Empty target", "reject empty", try parseTarget(empty))
    }
    for badScheme in ["https://example.com/repo", "mailto:test@example.com", "https:\u{0301}evil"] {
        expectThrows(2, "Unsupported URL scheme", "reject \(badScheme)", try parseTarget(badScheme))
    }
    for badAuth in ["review-worktree://", "review-worktree://authority", "review-worktree://\u{0301}authority"] {
        expectThrows(2, "Unsupported URL authority", "reject \(badAuth)", try parseTarget(badAuth))
    }
    expectThrows(2, "Malformed percent-encoding", "reject %ZZ", try parseTarget("review-worktree:%ZZ"))

    for invalid in [
        "\u{feff}alpha",
        ".",
        "..",
        "../alpha",
        "alpha/..",
        "alpha/../beta",
        "./alpha",
        "alpha/./beta",
        "/leading",
        "/\u{0301}leading",
        "trailing/",
        "double//slash",
        "alpha//\u{0301}beta",
        "review-worktree:",
        "review-worktree:///",
        "review-worktree:///?cid=1",
        "review-worktree:////extra",
        "review-worktree:.",
        "review-worktree:..",
        "review-worktree:%2e%2e/alpha",
        "review-worktree:alpha/..%2fbeta",
        "review-worktree:%2f",
        "review-worktree:%2f%2falpha",
        "review-worktree:alpha%2f",
        "review-worktree:alpha//beta",
        "review-worktree:alpha?\u{feff}",
        "review-worktree:a%00b",
        "review-worktree:a%20b",
        "review-worktree:a b",
        "review-worktree:abc%03def",
        "review-worktree:abc%15def",
    ] {
        expectThrows(2, "Invalid target", "reject \(invalid)", try parseTarget(invalid))
    }

    // Control scalars in rejected inputs are hex-escaped in ReviewProblem.description.
    do throws(ReviewProblem) {
        _ = try parseTarget("bad\u{1b}[31m")
        failures += 1
    } catch {
        expect(!error.description.unicodeScalars.contains("\u{1b}"), "ESC sanitized in ReviewProblem")
        expect(error.description.contains("\\x1b"), "ESC rendered as \\x1b")
    }
}

func testParseLaunchArguments() {
    expectEqual(try? parseLaunchArguments(["review-worktree", "--help"]), .help, "--help")
    expectEqual(try? parseLaunchArguments(["review-worktree", "-h"]), .help, "-h")
    expectEqual(
        try? parseLaunchArguments([
            "review-worktree", "-psn_0_42", "-AppleLanguages", "(en)",
            "-NSQuitAlwaysKeepsWindows=YES", "--print-command",
            "--resolver", "/custom/resolve", "one", "review-worktree:two",
        ]),
        .run(targets: ["one", "review-worktree:two"], printOnly: true, resolver: "/custom/resolve"),
        "LaunchServices flags and --resolver PATH"
    )
    expectEqual(
        try? parseLaunchArguments(["review-worktree", "--resolver=/alt/resolve", "one"]),
        .run(targets: ["one"], printOnly: false, resolver: "/alt/resolve"),
        "--resolver=PATH"
    )
    expectEqual(
        try? parseLaunchArguments(["review-worktree", "--", "-h"]),
        .run(targets: ["-h"], printOnly: false, resolver: nil),
        "double-dash treats remaining arguments literally"
    )
    expectThrows(2, "Missing path", "missing --resolver argument", try parseLaunchArguments(["review-worktree", "--resolver"]))
    expectThrows(2, "Empty --resolver", "empty --resolver argument", try parseLaunchArguments(["review-worktree", "--resolver", ""]))
    expectThrows(2, "Empty --resolver", "empty --resolver= argument", try parseLaunchArguments(["review-worktree", "--resolver="]))
    expectThrows(2, "Unknown option", "unknown option rejected", try parseLaunchArguments(["review-worktree", "--unknown"]))
}

func testResolverPathAndOutputParsing() {
    expectEqual(
        resolveExecutablePath(explicit: "/flag/resolve", environment: ["HOME": "/Users/alice", "REVIEW_WORKTREE_RESOLVER": "/env/resolve"]),
        "/flag/resolve",
        "explicit --resolver overrides environment and default"
    )
    expectEqual(
        resolveExecutablePath(explicit: "", environment: ["HOME": "/Users/alice", "REVIEW_WORKTREE_RESOLVER": "/env/resolve"]),
        "/env/resolve",
        "empty explicit falls back to REVIEW_WORKTREE_RESOLVER"
    )
    expectEqual(
        resolveExecutablePath(explicit: nil, environment: ["HOME": "/Users/alice", "REVIEW_WORKTREE_RESOLVER": ""]),
        "/Users/alice/.config/review-worktree/resolve",
        "empty REVIEW_WORKTREE_RESOLVER falls back to HOME/.config/review-worktree/resolve"
    )

    let keepCmd = try? parseResolverOutput(nulFields("keep", "/tmp/my repo", "git status"))
    expectEqual(
        keepCmd,
        TerminalCommand(directory: "/tmp/my repo", command: "git status", closesOnSuccess: false),
        "keep with directory"
    )
    expectEqual(keepCmd?.shellLine, "cd -- '/tmp/my repo' && git status", "keep shellLine")

    let closeWithDir = try? parseResolverOutput(nulFields("close", "/tmp/repo", "custom-viewer --flag"))
    expectEqual(
        closeWithDir?.shellLine,
        "unset HISTFILE && cd -- /tmp/repo && custom-viewer --flag && exit",
        "close shellLine with directory"
    )

    // Non-simple commands (compound operators, reserved keywords, quotes, backslashes, `!`)
    // are wrapped in `eval -- ...`.
    for complex in [
        "cmd1; cmd2 # trailing comment",
        "repeat 2 echo hi",
        "echo trailing\\",
        "echo 'hello!world'",
    ] {
        let parsed = try? parseResolverOutput(nulFields("close", "/tmp/repo", complex))
        expectEqual(
            parsed?.shellLine,
            "unset HISTFILE && cd -- /tmp/repo && eval -- \(shellWord(complex)) && exit",
            "complex command wrapped in eval: \(complex)"
        )
    }

    let closeNoDir = try? parseResolverOutput(nulFields("close", "", "browse-item 42"))
    expectEqual(
        closeNoDir,
        TerminalCommand(directory: nil, command: "browse-item 42", closesOnSuccess: true),
        "close without directory"
    )
    expectEqual(closeNoDir?.shellLine, "unset HISTFILE && browse-item 42 && exit", "close shellLine without directory")

    let newlineDir = try? parseResolverOutput(nulFields("keep", "/tmp/line1\nline2", "pwd"))
    expectEqual(newlineDir?.shellLine, "cd -- $'/tmp/line1\\nline2' && pwd", "newline in directory is hex-escaped")

    expectThrows(1, "empty output", "0-byte output", try parseResolverOutput(Data()))
    expectThrows(1, "3 NUL-separated", "too few fields", try parseResolverOutput(Data("keep\0/tmp".utf8)))
    expectThrows(1, "3 NUL-separated", "too many fields", try parseResolverOutput(Data("keep\0/tmp\0ls\0".utf8)))
    expectThrows(1, "invalid resolver mode", "unknown mode", try parseResolverOutput(nulFields("stay", "/tmp", "ls")))
    expectThrows(1, "absolute path", "relative directory rejected", try parseResolverOutput(nulFields("keep", "relative/dir", "ls")))
    expectThrows(1, "absolute path", "dash directory rejected", try parseResolverOutput(nulFields("keep", "-", "ls")))
    expectThrows(1, "absolute path", "dirstack +1 rejected", try parseResolverOutput(nulFields("keep", "+1", "ls")))
    expectThrows(1, "invalid resolver command", "empty command", try parseResolverOutput(nulFields("keep", "/tmp", "")))
    expectThrows(1, "invalid resolver command", "spaces-only command", try parseResolverOutput(nulFields("keep", "/tmp", "   ")))
    expectThrows(1, "invalid resolver command", "trailing newline in command rejected", try parseResolverOutput(nulFields("keep", "/tmp", "ls\n")))
    expectThrows(1, "invalid resolver command", "control char in command rejected", try parseResolverOutput(nulFields("keep", "/tmp", "ls\u{03}")))
    expectThrows(1, "not valid UTF-8", "invalid UTF-8 rejected", try parseResolverOutput(Data([0x6B, 0x65, 0x65, 0x70, 0x00, 0xFF, 0x00, 0x6C, 0x73])))
}

func testResolveCommandOpenRunTargetsAndCLI() {
    let tempHome = "\(NSTemporaryDirectory())review-worktree-tests-\(ProcessInfo.processInfo.processIdentifier)"
    defer { try? FileManager.default.removeItem(atPath: tempHome) }

    // Verify runProcess closes pipe descriptors on both success and launch failure.
    let fdsBefore = openFileDescriptorCount()
    for _ in 0..<25 {
        _ = try? runProcess("/usr/bin/true", [])
        _ = try? runProcess("\(tempHome)/missing-executable", [])
    }
    expectEqual(openFileDescriptorCount(), fdsBefore, "runProcess leaks zero file descriptors")

    let configDir = "\(tempHome)/.config/review-worktree"
    makeDirectory(configDir)
    let defaultResolver = "\(configDir)/resolve"
    writeExecutable(
        defaultResolver,
        """
        #!/bin/sh
        case "$1" in
          keep-target)
            printf 'keep\\0%s/work/alpha\\0%s' "$HOME" 'show-summary'
            ;;
          close-target)
            printf 'close\\0%s/work/beta space\\0%s' "$HOME" 'show-diff --all'
            ;;
          nodir/42)
            printf 'close\\0\\0%s' 'open-ticket 42'
            ;;
          bad-output)
            printf 'wrong-format'
            ;;
          signal-kill)
            kill -KILL "$$"
            ;;
          exit-42)
            printf 'custom failure\\n' >&2
            exit 42
            ;;
          bad-utf8-err)
            printf '\\377\\376' >&2
            exit 1
            ;;
          missing-target)
            printf '%s: directory missing\\n' "$1" >&2
            exit 1
            ;;
          *)
            printf 'unknown target: %s\\n' "$1" >&2
            exit 2
            ;;
        esac
        """
    )

    let env = ["HOME": tempHome]
    expectEqual(
        try? resolveCommand("review-worktree:keep-target", environment: env),
        TerminalCommand(directory: "\(tempHome)/work/alpha", command: "show-summary", closesOnSuccess: false),
        "default resolver keep-target"
    )
    expectEqual(
        urlShellLine("review-worktree:///nodir%2F42/", environment: env),
        "unset HISTFILE && open-ticket 42 && exit",
        "urlShellLine valid target without directory"
    )
    expectThrows(
        1,
        "bad-output: resolver output must contain 3 NUL-separated fields",
        "resolveCommand attaches target name to parseResolverOutput error",
        try resolveCommand("bad-output", environment: env)
    )
    expectThrows(
        1,
        "terminated by signal 9",
        "real SIGKILL subprocess reported as signal termination",
        try resolveCommand("signal-kill", environment: env)
    )
    expectThrows(
        42,
        "custom failure",
        "exit status > 2 propagated from resolver",
        try resolveCommand("exit-42", environment: env)
    )
    expectThrows(
        1,
        "standard error was not valid UTF-8",
        "non-UTF-8 stderr fails loudly",
        try resolveCommand("bad-utf8-err", environment: env)
    )

    // urlShellLine sanitizes control bytes into visible \xHH text (not raw ESC)
    // and escapes apostrophes followed by combining marks.
    let escapedFailure = urlShellLine(
        "review-worktree:bad",
        resolver: "/fake/resolve",
        environment: env,
        runner: { _, _, _ throws(ReviewProblem) in
            throw ReviewProblem("resolver failed:\u{1b}[31m\n{touch,/tmp/pwn}")
        }
    )
    expect(escapedFailure.hasPrefix("printf '%s\\n' '"), "urlShellLine prints single-quoted sanitized message")
    expect(escapedFailure.contains("\\x1b"), "urlShellLine renders ESC as visible \\x1b")
    expect(
        !escapedFailure.unicodeScalars.contains(where: { $0.value < 0x20 || $0.value == 0x7F }),
        "urlShellLine contains zero raw control characters"
    )

    let combiningFailure = urlShellLine("review-worktree:x'%CC%81;{touch,/tmp/pwn};'", environment: env)
    expect(
        combiningFailure.contains("'\\''\u{0301}"),
        "urlShellLine escapes single quote before combining mark"
    )

    // openInITerm2 positive and negative tests.
    var capturedExec = ""
    var capturedArgs: [String] = []
    try! openInITerm2("unset HISTFILE && open-ticket 42 && exit") { exec, args, _ throws(ReviewProblem) in
        capturedExec = exec
        capturedArgs = args
        return ProcessResult(status: 0, uncaughtSignal: false, stdout: Data(), stderr: "")
    }
    expectEqual(capturedExec, "/usr/bin/osascript", "openInITerm2 executable")
    expectEqual(capturedArgs.count, 4, "openInITerm2 passes [-e, script, --, shellLine]")
    expectEqual(capturedArgs[2], "--", "openInITerm2 includes -- before shellLine")
    expectEqual(capturedArgs.last, "unset HISTFILE && open-ticket 42 && exit", "openInITerm2 shellLine argument")
    expectThrows(
        1,
        "osascript failed",
        "openInITerm2 surfaces non-zero osascript failure",
        try openInITerm2("ls") { _, _, _ throws(ReviewProblem) in
            ProcessResult(status: 1, uncaughtSignal: false, stdout: Data(), stderr: "osascript failed")
        }
    )

    // runTargets unit test covering default opener forwarding `runner`, opener errors, and continuation.
    var runnerExecs: [String] = []
    let defaultOpenerStatus = runTargets(
        ["nodir/42"],
        printOnly: false,
        resolver: "/mock/resolve",
        environment: env,
        runner: { exec, _, _ throws(ReviewProblem) in
            runnerExecs.append(exec)
            if exec == "/mock/resolve" {
                return ProcessResult(status: 0, uncaughtSignal: false, stdout: nulFields("close", "", "open-ticket 42"), stderr: "")
            }
            return ProcessResult(status: 1, uncaughtSignal: false, stdout: Data(), stderr: "iTerm2 unavailable")
        },
        stderrWriter: { _ in }
    )
    expectEqual(defaultOpenerStatus, 1, "runTargets default opener surfaces osascript failure via injected runner")
    expectEqual(runnerExecs, ["/mock/resolve", "/usr/bin/osascript"], "runTargets default opener forwards runner")

    var openedLines: [String] = []
    var errLines: [String] = []
    let batchStatus = runTargets(
        ["keep-target", "missing-target", "review-worktree://bad-authority", "nodir/42"],
        printOnly: false,
        resolver: nil,
        environment: env,
        opener: { openedLines.append($0) },
        stderrWriter: { errLines.append($0) }
    )
    expectEqual(batchStatus, 2, "runTargets returns max exit code across targets")
    expectEqual(
        openedLines,
        ["cd -- \(shellWord("\(tempHome)/work/alpha")) && show-summary", "unset HISTFILE && open-ticket 42 && exit"],
        "runTargets continues opening valid targets after errors"
    )
    expectEqual(errLines.count, 2, "runTargets reports each failed target")

    let altResolver = "\(tempHome)/alt-resolve"
    writeExecutable(
        altResolver,
        """
        #!/bin/sh
        printf 'close\\0/alt/%s\\0%s' "$1" 'custom-cmd'
        """
    )

    let binary = "./review-worktree"
    func runCLI(_ args: [String], extraEnv: [String: String] = [:]) -> ProcessResult {
        var childEnv = ProcessInfo.processInfo.environment
        childEnv["HOME"] = tempHome
        childEnv.removeValue(forKey: "REVIEW_WORKTREE_RESOLVER")
        for (k, v) in extraEnv {
            childEnv[k] = v
        }
        return try! runProcess(binary, args, environment: childEnv)
    }

    let helpRun = runCLI(["--help"])
    expectEqual(helpRun.status, 0, "CLI --help exits 0")
    expect((String(data: helpRun.stdout, encoding: .utf8) ?? "").contains("Usage: review-worktree"), "CLI --help prints usage")

    let unknownFlagRun = runCLI(["--unknown"])
    expectEqual(unknownFlagRun.status, 2, "CLI --unknown exits 2")
    expect(unknownFlagRun.stderr.contains("Unknown option: --unknown"), "CLI --unknown reports option")

    let printRun = runCLI(["--print-command", "review-worktree:///close-target/"])
    expectEqual(printRun.status, 0, "CLI --print-command exits 0")
    expectEqual(
        (String(data: printRun.stdout, encoding: .utf8) ?? "").trimmingCharacters(in: .newlines),
        "unset HISTFILE && cd -- \(shellWord("\(tempHome)/work/beta space")) && show-diff --all && exit",
        "CLI --print-command output from default resolver"
    )

    let envResolverRun = runCLI(["--print-command", "item1"], extraEnv: ["REVIEW_WORKTREE_RESOLVER": altResolver])
    expectEqual(envResolverRun.status, 0, "CLI REVIEW_WORKTREE_RESOLVER exits 0")
    expectEqual(
        (String(data: envResolverRun.stdout, encoding: .utf8) ?? "").trimmingCharacters(in: .newlines),
        "unset HISTFILE && cd -- /alt/item1 && custom-cmd && exit",
        "CLI REVIEW_WORKTREE_RESOLVER output"
    )

    let flagResolverRun = runCLI(["--print-command", "--resolver", altResolver, "item2"])
    expectEqual(flagResolverRun.status, 0, "CLI --resolver exits 0")
    expectEqual(
        (String(data: flagResolverRun.stdout, encoding: .utf8) ?? "").trimmingCharacters(in: .newlines),
        "unset HISTFILE && cd -- /alt/item2 && custom-cmd && exit",
        "CLI --resolver output"
    )

    let mixedRun = runCLI(["--print-command", "review-worktree:missing-target", "review-worktree://bad-authority"])
    expectEqual(mixedRun.status, 2, "CLI mixed runtime and parseTarget errors exits 2")
    expect(mixedRun.stderr.contains("missing-target: directory missing"), "CLI mixed stderr includes missing folder")
    expect(mixedRun.stderr.contains("Unsupported URL authority"), "CLI mixed stderr includes URL authority failure")

    let missingOnlyRun = runCLI(["--print-command", "review-worktree:missing-target"])
    expectEqual(missingOnlyRun.status, 1, "CLI runtime failure exits 1")

    let missingBinaryRun = runCLI(["--print-command", "--resolver", "\(tempHome)/no-such-resolver", "keep-target"])
    expectEqual(missingBinaryRun.status, 1, "CLI missing resolver binary exits 1")

    let emptyCLIRun = runCLI([])
    expectEqual(emptyCLIRun.status, 2, "CLI with zero arguments exits 2")
    expect(emptyCLIRun.stderr.contains("Usage: review-worktree"), "CLI with zero arguments prints usage")
    let emptyPrintRun = runCLI(["--print-command"])
    expectEqual(emptyPrintRun.status, 2, "CLI --print-command with zero targets exits 2")
}

testShellWord()
testParseTarget()
testParseLaunchArguments()
testResolverPathAndOutputParsing()
testResolveCommandOpenRunTargetsAndCLI()

if failures > 0 {
    print("\(failures) test failure(s).")
    exit(1)
}
print("All review-worktree tests passed.")
