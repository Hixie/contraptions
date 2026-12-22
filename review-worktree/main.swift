import AppKit

let usageText = """
Usage: review-worktree [--print-command] TARGET ...

Open each TARGET worktree (or top/NNNN topic) in a new iTerm2 window using
hixide (`c --separate`, `c`, or `l`). TARGET may be a worktree identifier
such as CE, ℂW2, ωW3, or INFRA2, or a review-worktree: URL.
"""

func writeStderr(_ line: String) {
    FileHandle.standardError.write(Data((line + "\n").utf8))
}

func runTargets(_ targets: [String], printOnly: Bool) -> Int32 {
    var exitCode: Int32 = 0
    for raw in targets {
        do throws(ReviewProblem) {
            let command = try resolveCommand(raw)
            if printOnly {
                print(command.shellLine)
            } else {
                try openInITerm2(command.shellLine)
            }
        } catch {
            writeStderr("review-worktree: \(error.description)")
            exitCode = max(exitCode, error.exitCode)
        }
    }
    return exitCode
}

final class URLHandlerDelegate: NSObject, NSApplicationDelegate {
    private let workerQueue = DispatchQueue(label: "local.review-worktree.open")
    private var inFlight = 0

    func application(_ application: NSApplication, open urls: [URL]) {
        inFlight += urls.count
        let strings = urls.map(\.absoluteString)
        workerQueue.async { [weak self] in
            for urlString in strings {
                let shellLine = urlShellLine(urlString)
                do throws(ReviewProblem) {
                    try openInITerm2(shellLine)
                } catch {
                    writeStderr("review-worktree: \(error.description)")
                }
            }
            DispatchQueue.main.async {
                guard let self else { return }
                self.inFlight -= strings.count
                if self.inFlight <= 0 {
                    NSApp.terminate(nil)
                }
            }
        }
    }

    func applicationShouldOpenUntitledFile(_ sender: NSApplication) -> Bool {
        if inFlight == 0 {
            NSApp.terminate(nil)
        }
        return false
    }
}

let action: LaunchAction
do throws(ReviewProblem) {
    action = try parseLaunchArguments(CommandLine.arguments)
} catch {
    writeStderr("review-worktree: \(error.description)")
    exit(error.exitCode)
}

switch action {
case .help:
    print(usageText)
    exit(0)
case .run(let targets, let printOnly):
    if !targets.isEmpty {
        exit(runTargets(targets, printOnly: printOnly))
    }
    let launchedFromAppBundle = CommandLine.arguments.first?.hasSuffix(".app/Contents/MacOS/review-worktree") == true
    if printOnly || !launchedFromAppBundle || isatty(STDIN_FILENO) != 0 {
        writeStderr(usageText)
        exit(2)
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.prohibited)
let delegate = URLHandlerDelegate()
app.delegate = delegate
app.run()
