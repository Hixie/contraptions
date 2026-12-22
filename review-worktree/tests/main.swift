import Darwin
import Foundation

// Tests for review-worktree URL parsing, worktree path resolution, git and
// pull-request inspection, terminal quoting, and the command-line executable.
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

func expectThrows<T>(_ expectedExitCode: Int32, _ label: String, _ expression: @autoclosure () throws(ReviewProblem) -> T, line: Int = #line) {
    do throws(ReviewProblem) {
        let value = try expression()
        print("FAIL (line \(line)): \(label): unexpectedly succeeded with \(value)")
        failures += 1
    } catch {
        expectEqual(error.exitCode, expectedExitCode, "\(label) exit code", line: line)
    }
}

func makeDirectory(_ path: String) {
    try! FileManager.default.createDirectory(atPath: path, withIntermediateDirectories: true)
}

@discardableResult
func mustGit(_ repo: String, _ args: [String]) -> String {
    do throws(ReviewProblem) {
        return try runProcess("/usr/bin/git", ["-C", repo] + args).checked("git")
    } catch {
        fatalError("git \(args) failed: \(error)")
    }
}

func testShellWord() {
    expectEqual(shellWord("/Users/ianh/dev/commonfabric/labs/CE"), "/Users/ianh/dev/commonfabric/labs/CE", "plain path")
    expectEqual(shellWord("/tmp/with space/a"), "'/tmp/with space/a'", "path with space")
    expectEqual(shellWord("/tmp/it's/a"), "'/tmp/it'\\''s/a'", "path with single quote")
    expectEqual(shellWord(""), "''", "empty string")
    expectEqual(shellWord("a\\b"), "'a\\b'", "backslash without control chars uses single quotes")
    expectEqual(shellWord("line1\nline2\t'\\x"), "$'line1\\nline2\\t\\'\\\\x'", "newlines tabs quotes backslashes")

    let withControls = "bad\u{03}ctrl\u{15}clear\u{7f}del\u{85}nel"
    let quoted = shellWord(withControls)
    expectEqual(quoted, "$'bad\\x03ctrl\\x15clear\\x7fdel\\xc2\\x85nel'", "control scalars hex-escaped")
    expect(
        !quoted.unicodeScalars.contains(where: { $0.value < 0x20 || $0.value == 0x7F || ($0.value >= 0x80 && $0.value <= 0x9F) }),
        "quoted output contains zero raw control scalars"
    )
}

func testParseTarget() {
    expectEqual(try? parseTarget("CE"), "CE", "bare labs code")
    expectEqual(try? parseTarget("  ℂW2 \n"), "ℂW2", "trimmed bare cfs code")
    expectEqual(try? parseTarget("review-worktree:CE"), "CE", "scheme without slashes")
    expectEqual(try? parseTarget("REVIEW-WORKTREE:INFRA2"), "INFRA2", "uppercase scheme")
    expectEqual(try? parseTarget("review-worktree:///CE/"), "CE", "three-slash empty authority")
    expectEqual(try? parseTarget("review-worktree:/CE"), "CE", "single leading slash")
    expectEqual(try? parseTarget("review-worktree:CE%2F"), "CE", "percent-encoded trailing slash")
    expectEqual(try? parseTarget("review-worktree:%E2%84%82W2"), "ℂW2", "percent-encoded double-struck C")
    expectEqual(try? parseTarget("review-worktree:%CF%89W3?cid=123#footer"), "ωW3", "percent-encoded omega with query and fragment")
    expectEqual(try? parseTarget("review-worktree:fbrc.social-E0"), "fbrc.social-E0", "repo with dot and hyphen")
    expectEqual(try? parseTarget("review-worktree:top/4577"), "top/4577", "topic URL")
    expectEqual(try? parseTarget("review-worktree:///top%2F4577%2F"), "top/4577", "three-slash encoded topic URL")

    for invalid in [
        "",
        "   ",
        "review-worktree:",
        "review-worktree://",
        "review-worktree:///?cid=1",
        "review-worktree://CE",
        "review-worktree://W0",
        "review-worktree://ℂRM",
        "https://github.com/commonfabric/labs",
        "mailto:test@example.com",
        "review-worktree:CE%20W1",
        "review-worktree:%20CE%0A",
        "review-worktree:abc%03def",
        "review-worktree:abc%15def",
        "review-worktree:%ZZ",
    ] {
        expectThrows(2, "reject \(invalid)", try parseTarget(invalid))
    }
}

func testParseLaunchArguments() {
    expectEqual(try? parseLaunchArguments(["review-worktree", "--help"]), .help, "--help")
    expectEqual(try? parseLaunchArguments(["review-worktree", "-h"]), .help, "-h")
    expectEqual(
        try? parseLaunchArguments([
            "review-worktree", "-psn_0_42", "-AppleLanguages", "(en)",
            "-NSQuitAlwaysKeepsWindows=YES", "--print-command", "CE", "review-worktree:ℂW2",
        ]),
        .run(targets: ["CE", "review-worktree:ℂW2"], printOnly: true),
        "LaunchServices flags skipped"
    )
    expectEqual(
        try? parseLaunchArguments(["review-worktree", "--", "-h"]),
        .run(targets: ["-h"], printOnly: false),
        "double-dash treats remaining arguments literally"
    )
    expectThrows(2, "unknown option rejected", try parseLaunchArguments(["review-worktree", "--unknown"]))
}

func testResolveTarget() {
    let tempRoot = "\(NSTemporaryDirectory())review-worktree-resolve-\(ProcessInfo.processInfo.processIdentifier)"
    defer { try? FileManager.default.removeItem(atPath: tempRoot) }

    for dir in ["labs", "cfs", "weaver", "infra", "web-weaver", "fbrc.social", "crm", "ui"] {
        makeDirectory("\(tempRoot)/dev/commonfabric/\(dir)/root")
    }
    // A regular file inside commonfabric must not be treated as a repository directory.
    try! "not a directory".write(toFile: "\(tempRoot)/dev/commonfabric/c1", atomically: true, encoding: .utf8)
    makeDirectory("\(tempRoot)/dev/denoland/root")
    makeDirectory("\(tempRoot)/dev/cliffy/root")

    let expectedPaths: [(String, String, String)] = [
        ("CE", "CE", "\(tempRoot)/dev/commonfabric/labs/CE"),
        ("UI", "UI", "\(tempRoot)/dev/commonfabric/labs/UI"),
        ("ui", "ui", "\(tempRoot)/dev/commonfabric/ui/root"),
        ("W0", "W0", "\(tempRoot)/dev/commonfabric/labs/W0"),
        ("w0", "w0", "\(tempRoot)/dev/commonfabric/weaver/0"),
        ("C3", "C3", "\(tempRoot)/dev/commonfabric/labs/C3"),
        ("c", "c", "\(tempRoot)/dev/commonfabric/cfs/root"),
        ("w", "w", "\(tempRoot)/dev/commonfabric/weaver/root"),
        ("c-1", "c-1", "\(tempRoot)/dev/commonfabric/cfs/1"),
        ("w-1", "w-1", "\(tempRoot)/dev/commonfabric/weaver/1"),
        ("c3", "c3", "\(tempRoot)/dev/commonfabric/cfs/3"),
        ("c1", "c1", "\(tempRoot)/dev/commonfabric/cfs/1"),
        ("crm", "crm", "\(tempRoot)/dev/commonfabric/crm/root"),
        ("cRM", "cRM", "\(tempRoot)/dev/commonfabric/cfs/RM"),
        ("review-worktree:%E2%84%82w2", "ℂw2", "\(tempRoot)/dev/commonfabric/cfs/W2"),
        ("ℂ", "ℂ", "\(tempRoot)/dev/commonfabric/cfs/root"),
        ("ωW3", "ωW3", "\(tempRoot)/dev/commonfabric/weaver/W3"),
        ("INFRAW1", "INFRAW1", "\(tempRoot)/dev/commonfabric/infra/W1"),
        ("INFRA-2", "INFRA-2", "\(tempRoot)/dev/commonfabric/infra/2"),
        ("deno2", "deno2", "\(tempRoot)/dev/denoland/2"),
        ("deno-2", "deno-2", "\(tempRoot)/dev/denoland/2"),
        ("deno", "deno", "\(tempRoot)/dev/denoland/root"),
        ("cliffy8", "cliffy8", "\(tempRoot)/dev/cliffy/8"),
        ("cliffy-8", "cliffy-8", "\(tempRoot)/dev/cliffy/8"),
        ("web", "web", "\(tempRoot)/dev/commonfabric/web-weaver/root"),
        ("web-weaver", "web-weaver", "\(tempRoot)/dev/commonfabric/web-weaver/root"),
        ("web-A1", "web-A1", "\(tempRoot)/dev/commonfabric/web-weaver/A1"),
        ("commonfabric-weaver", "commonfabric-weaver", "\(tempRoot)/dev/commonfabric/weaver/root"),
        ("commonfabric-weaver-B2", "commonfabric-weaver-B2", "\(tempRoot)/dev/commonfabric/weaver/B2"),
        ("fbrc.social-E0", "fbrc.social-E0", "\(tempRoot)/dev/commonfabric/fbrc.social/E0"),
        ("labs", "labs", "\(tempRoot)/dev/commonfabric/labs/root"),
        ("contraptions", "contraptions", "\(tempRoot)/dev/contraptions"),
        ("settings", "settings", "\(tempRoot)/dev/settings"),
        ("usable-git", "usable-git", "\(tempRoot)/dev/usable-git"),
        ("dogfood", "dogfood", "\(tempRoot)/dev/commonfabric/dogfood"),
        ("fishfood", "fishfood", "\(tempRoot)/dev/commonfabric/fishfood"),
    ]
    for (input, expectedID, expectedPath) in expectedPaths {
        expectEqual(
            try? resolveTarget(input, homeDirectory: tempRoot),
            .worktree(id: expectedID, path: expectedPath),
            "resolve \(input)"
        )
    }

    expectEqual(
        try? resolveTarget("review-worktree:top/4577", homeDirectory: tempRoot),
        .topic("top/4577"),
        "topic target"
    )

    for invalid in [
        "notarepo", "notarepo-A1", "CRM", ".", "..", "..-A1", "-A1", "labs-", "INFRA-",
        "INFRA123", "labs-123", "ℂ123", "ß", "ﬁ", "c-ß", "top/abc", "top/", "labs/CE", "#1234",
    ] {
        expectThrows(2, "reject \(invalid)", try resolveTarget(invalid, homeDirectory: tempRoot))
    }
}

func testGithubSlugAndPullRequests() {
    expectEqual(githubRepositorySlug("git@github.com:Hixie/commontoolsinc.labs.git"), "hixie/commontoolsinc.labs", "SCP git@ URL")
    expectEqual(githubRepositorySlug("github.com:commonfabric/cfs.git"), "commonfabric/cfs", "SCP without user")
    expectEqual(githubRepositorySlug("https://github.com/CommonFabric/labs.git/"), "commonfabric/labs", "HTTPS URL with trailing slash")
    expectEqual(githubRepositorySlug("ssh://git@github.com:22/commonfabric/cfs.git"), "commonfabric/cfs", "SSH URL with explicit port")
    expectEqual(githubRepositorySlug("ssh://git@github.com/commonfabric/cfs"), "commonfabric/cfs", "SSH URL without port")
    expectEqual(githubRepositorySlug("https://notgithub.com/commonfabric/labs.git"), nil, "non-github domain suffix rejected")
    expectEqual(githubRepositorySlug("https://evil.com/github.com/commonfabric/labs.git"), nil, "github.com in path rejected")
    expectEqual(githubRepositorySlug("/tmp/github.com/commonfabric/labs"), nil, "local path rejected")
    expectEqual(githubRepositorySlug("github.com/commonfabric/labs"), nil, "schemeless slash path rejected")
    expectEqual(githubRepositorySlug("https://gitlab.com/commonfabric/labs.git"), nil, "gitlab rejected")
    expectEqual(githubRepositorySlug("https://github.com/onlyowner"), nil, "missing repo name rejected")

    let tsv = """
    commonfabric/labs\tfeat/one\t42
    malformed line
    commonfabric/labs\tfeat/one\t0
    commonfabric/labs\tfeat/one\tnotanumber
    commonfabric/labs\tfeat/one\t99\textra
    commonfabric/labs\tfeat/one\t105
    """
    expectEqual(
        parsePullRequests(tsv),
        [
            PullRequest(repo: "commonfabric/labs", branch: "feat/one"),
            PullRequest(repo: "commonfabric/labs", branch: "feat/one"),
        ],
        "pull request TSV parsing"
    )
}

func testGitWorktreeCommandsOpenAndCLI() {
    let tempHome = "\(NSTemporaryDirectory())review-worktree-git-\(ProcessInfo.processInfo.processIdentifier)"
    defer { try? FileManager.default.removeItem(atPath: tempHome) }

    let dogfoodPath = "\(tempHome)/dev/commonfabric/dogfood"
    makeDirectory(dogfoodPath)
    expectEqual(
        try? resolveCommand("dogfood", homeDirectory: tempHome),
        TerminalCommand(command: "cd -- \(shellWord(dogfoodPath)) && l", closesOnSuccess: false),
        "non-git folder runs persistent l"
    )

    expectThrows(1, "missing folder fails with exit code 1", try resolveCommand("CE", homeDirectory: tempHome))
    expectThrows(1, "missing bare c alias fails with exit code 1", try resolveCommand("c", homeDirectory: tempHome))
    expectEqual(
        try? resolveCommand("review-worktree:top/4577", homeDirectory: tempHome),
        TerminalCommand(command: "l top/4577", closesOnSuccess: true),
        "topic resolves to closing l top/4577"
    )

    // Unborn HEAD repository opens with persistent `l`.
    let unbornPath = "\(tempHome)/dev/commonfabric/labs/W9"
    makeDirectory(unbornPath)
    mustGit(unbornPath, ["init", "-b", "main"])
    expectEqual(
        try? resolveCommand("W9", homeDirectory: tempHome),
        TerminalCommand(command: "cd -- \(shellWord(unbornPath)) && l", closesOnSuccess: false),
        "unborn HEAD opens worktree with l"
    )

    // Repository with both origin (fork) and upstream remotes.
    let cePath = "\(tempHome)/dev/commonfabric/labs/CE"
    makeDirectory(cePath)
    mustGit(cePath, ["init", "-b", "feat/review"])
    mustGit(cePath, ["config", "user.email", "test@example.com"])
    mustGit(cePath, ["config", "user.name", "Test"])
    mustGit(cePath, ["remote", "add", "origin", "git@github.com:Hixie/commontoolsinc.labs.git"])
    mustGit(cePath, ["remote", "add", "upstream", "git@github.com:commonfabric/labs.git"])

    try! "base\n".write(toFile: "\(cePath)/file.txt", atomically: true, encoding: .utf8)
    mustGit(cePath, ["add", "file.txt"])
    mustGit(cePath, ["commit", "-m", "base"])
    let baseSHA = mustGit(cePath, ["rev-parse", "HEAD"])
    mustGit(cePath, ["update-ref", "refs/remotes/upstream/main", baseSHA])
    mustGit(cePath, ["update-ref", "refs/remotes/origin/main", baseSHA])

    let fakePRs = [PullRequest(repo: "commonfabric/labs", branch: "feat/review")]

    // 0 commits ahead opens worktree with l even when a pull request is listed.
    expectEqual(
        try? resolveCommand("CE", homeDirectory: tempHome, pullRequestsLoader: { _ in fakePRs }),
        TerminalCommand(command: "cd -- \(shellWord(cePath)) && l", closesOnSuccess: false),
        "0 commits ahead opens worktree with l"
    )

    // 1 commit ahead without ~/.cache/github-prs.tsv runs c --separate.
    try! "one\n".write(toFile: "\(cePath)/file.txt", atomically: true, encoding: .utf8)
    mustGit(cePath, ["commit", "-am", "first"])

    expectEqual(
        try? resolveCommand("review-worktree:CE", homeDirectory: tempHome),
        TerminalCommand(command: "cd -- \(shellWord(cePath)) && c --separate", closesOnSuccess: true),
        "1 commit without PR runs c --separate"
    )

    // Pull request on fork remote does not match when upstream remote exists.
    let forkOnlyPR = [PullRequest(repo: "Hixie/commontoolsinc.labs", branch: "feat/review")]
    expectEqual(
        try? resolveCommand("CE", homeDirectory: tempHome, pullRequestsLoader: { _ in forkOnlyPR }),
        TerminalCommand(command: "cd -- \(shellWord(cePath)) && c --separate", closesOnSuccess: true),
        "PR on fork ignored when upstream remote exists"
    )

    // 1 commit ahead with matching PR on upstream runs c.
    expectEqual(
        try? resolveCommand("CE", homeDirectory: tempHome, pullRequestsLoader: { _ in fakePRs }),
        TerminalCommand(command: "cd -- \(shellWord(cePath)) && c", closesOnSuccess: true),
        "1 commit with PR runs c"
    )

    // Detached HEAD skips pull-request matching and runs c --separate.
    let headCommit = mustGit(cePath, ["rev-parse", "HEAD"])
    mustGit(cePath, ["checkout", "--detach", headCommit])
    var loaderCalledOnDetached = false
    expectEqual(
        try? resolveCommand("CE", homeDirectory: tempHome, pullRequestsLoader: { _ in
            loaderCalledOnDetached = true
            return fakePRs
        }),
        TerminalCommand(command: "cd -- \(shellWord(cePath)) && c --separate", closesOnSuccess: true),
        "detached HEAD runs c --separate without loading PRs"
    )
    expect(!loaderCalledOnDetached, "detached HEAD skips reading github-prs.tsv")
    mustGit(cePath, ["checkout", "feat/review"])

    // Multiple commits ahead always run c --separate (both with and without a PR)
    // and skip reading github-prs.tsv.
    try! "two\n".write(toFile: "\(cePath)/file.txt", atomically: true, encoding: .utf8)
    mustGit(cePath, ["commit", "-am", "second"])
    var loaderCalledOnMulti = false
    expectEqual(
        try? resolveCommand("CE", homeDirectory: tempHome, pullRequestsLoader: { _ in
            loaderCalledOnMulti = true
            return fakePRs
        }),
        TerminalCommand(command: "cd -- \(shellWord(cePath)) && c --separate", closesOnSuccess: true),
        "2 commits with PR runs c --separate"
    )
    expect(!loaderCalledOnMulti, "multi-commit branch skips reading github-prs.tsv")

    // Origin-only repository with custom MAIN branch and real shared-lock TSV file.
    let cfsW1 = "\(tempHome)/dev/commonfabric/cfs/W1"
    makeDirectory(cfsW1)
    mustGit(cfsW1, ["init", "-b", "w1/fix"])
    mustGit(cfsW1, ["config", "user.email", "test@example.com"])
    mustGit(cfsW1, ["config", "user.name", "Test"])
    mustGit(cfsW1, ["remote", "add", "origin", "ssh://git@github.com:22/commonfabric/cfs.git"])
    try! "a\n".write(toFile: "\(cfsW1)/a.txt", atomically: true, encoding: .utf8)
    mustGit(cfsW1, ["add", "a.txt"])
    mustGit(cfsW1, ["commit", "-m", "base"])
    let cfsBase = mustGit(cfsW1, ["rev-parse", "HEAD"])
    mustGit(cfsW1, ["update-ref", "refs/remotes/origin/trunk", cfsBase])
    try! "b\n".write(toFile: "\(cfsW1)/a.txt", atomically: true, encoding: .utf8)
    mustGit(cfsW1, ["commit", "-am", "one"])

    makeDirectory("\(tempHome)/.cache")
    let tsvPath = "\(tempHome)/.cache/github-prs.tsv"
    try! "commonfabric/cfs\tw1/fix\t88\n".write(toFile: tsvPath, atomically: true, encoding: .utf8)

    // Hold a concurrent shared lock while readPullRequests also acquires O_SHLOCK.
    let readerFD = Darwin.open(tsvPath, O_RDONLY | O_SHLOCK | O_NONBLOCK | O_CLOEXEC)
    expect(readerFD >= 0, "concurrent O_SHLOCK setup")
    defer { Darwin.close(readerFD) }

    expectEqual(
        try? resolveCommand("ℂW1", homeDirectory: tempHome, mainBranch: "trunk"),
        TerminalCommand(command: "cd -- \(shellWord(cfsW1)) && c", closesOnSuccess: true),
        "origin-only repository with custom mainBranch and concurrent LOCK_SH runs c"
    )

    // Missing comparison ref fails git rev-list with exit code 1.
    expectThrows(1, "missing remote ref fails with exit code 1", try resolveCommand("ℂW1", homeDirectory: tempHome, mainBranch: "nonexistent"))

    // Invalid UTF-8 in github-prs.tsv fails loudly.
    let badHome = "\(tempHome)/bad-utf8-home"
    makeDirectory("\(badHome)/.cache")
    try! Data([0xFF, 0xFE]).write(to: URL(fileURLWithPath: "\(badHome)/.cache/github-prs.tsv"))
    expectThrows(1, "invalid UTF-8 in github-prs.tsv fails loudly", try readPullRequests(homeDirectory: badHome))

    // urlShellLine formats valid commands directly and escapes control bytes from runtime errors.
    expectEqual(
        urlShellLine("review-worktree:top/4577", homeDirectory: tempHome),
        "unset HISTFILE && l top/4577 && exit",
        "urlShellLine valid topic URL"
    )
    let escapedFailure = urlShellLine(
        "review-worktree:%E2%84%82W1",
        homeDirectory: tempHome,
        mainBranch: "trunk",
        runner: { _, _, _ throws(ReviewProblem) in
            throw ReviewProblem("git failed:\u{03}\n{touch,/tmp/pwn}")
        }
    )
    expect(escapedFailure.hasPrefix("unset HISTFILE && printf '%s\\n' $'"), "urlShellLine unsets HISTFILE and hex-escapes control errors")
    expect(
        !escapedFailure.unicodeScalars.contains(where: { $0.value < 0x20 || $0.value == 0x7F }),
        "urlShellLine contains zero raw control characters"
    )

    // openInITerm2 passes [-e, script, --, shellLine] to osascript.
    var capturedExec = ""
    var capturedArgs: [String] = []
    try! openInITerm2("unset HISTFILE && l top/4577 && exit") { exec, args, _ throws(ReviewProblem) in
        capturedExec = exec
        capturedArgs = args
        return CommandOutput(status: 0, stdout: "", stderr: "")
    }
    expectEqual(capturedExec, "/usr/bin/osascript", "openInITerm2 executable")
    expectEqual(capturedArgs.count, 4, "openInITerm2 passes [-e, script, --, shellLine]")
    expectEqual(capturedArgs[2], "--", "openInITerm2 includes -- before shellLine")
    expectEqual(capturedArgs.last, "unset HISTFILE && l top/4577 && exit", "openInITerm2 shellLine argument")

    // CLI integration tests against the compiled ./review-worktree binary,
    // including scrubbing inherited GIT_DIR from the caller's environment.
    let binary = "./review-worktree"
    func runCLI(_ args: [String], extraEnv: [String: String] = [:]) -> CommandOutput {
        var env = ProcessInfo.processInfo.environment
        env["HOME"] = tempHome
        env["GIT_DIR"] = "/nonexistent/git/dir"
        env.removeValue(forKey: "MAIN")
        for (k, v) in extraEnv {
            env[k] = v
        }
        return try! runProcess(binary, args, environment: env)
    }

    let helpRun = runCLI(["--help"])
    expectEqual(helpRun.status, 0, "CLI --help exits 0")
    expect(helpRun.stdout.contains("Usage: review-worktree"), "CLI --help prints usage")

    let printRun = runCLI(["--print-command", "review-worktree:///CE/"])
    expectEqual(printRun.status, 0, "CLI --print-command exits 0 despite poisoned GIT_DIR")
    expectEqual(
        printRun.stdout,
        "unset HISTFILE && cd -- \(shellWord(cePath)) && c --separate && exit",
        "CLI --print-command output"
    )

    let customMainRun = runCLI(["--print-command", "review-worktree:%E2%84%82W1"], extraEnv: ["MAIN": "trunk"])
    expectEqual(customMainRun.status, 0, "CLI MAIN=trunk exits 0")
    expectEqual(
        customMainRun.stdout,
        "unset HISTFILE && cd -- \(shellWord(cfsW1)) && c && exit",
        "CLI MAIN=trunk output"
    )

    // Mixed missing folder (exit 1) and invalid identifier (exit 2) returns max exit code 2.
    let mixedRun = runCLI(["--print-command", "review-worktree:%E2%84%82W2", "review-worktree:notarepo"])
    expectEqual(mixedRun.status, 2, "CLI mixed runtime and usage errors exits 2")
    expect(mixedRun.stderr.contains("ℂW2: folder does not exist"), "CLI mixed stderr includes missing folder")
    expect(mixedRun.stderr.contains("Invalid worktree identifier"), "CLI mixed stderr includes invalid identifier")

    let missingOnlyRun = runCLI(["--print-command", "review-worktree:%E2%84%82W2"])
    expectEqual(missingOnlyRun.status, 1, "CLI missing folder exits 1")

    // Zero targets when invoked as CLI exits 2 (both bare and with --print-command).
    let emptyCLIRun = runCLI([])
    expectEqual(emptyCLIRun.status, 2, "CLI with zero arguments exits 2")
    expect(emptyCLIRun.stderr.contains("Usage: review-worktree"), "CLI with zero arguments prints usage")
    let emptyPrintRun = runCLI(["--print-command"])
    expectEqual(emptyPrintRun.status, 2, "CLI --print-command with zero targets exits 2")
}

testShellWord()
testParseTarget()
testParseLaunchArguments()
testResolveTarget()
testGithubSlugAndPullRequests()
testGitWorktreeCommandsOpenAndCLI()

if failures > 0 {
    print("\(failures) test failure(s).")
    exit(1)
}
print("All review-worktree tests passed.")
