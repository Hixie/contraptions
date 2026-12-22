import AppKit

let usageText = """
Usage: review-worktree [--print-command] [--resolver PATH] TARGET ...

Open each TARGET (or review-worktree:TARGET URL) in a new iTerm2 window by
running ~/.config/review-worktree/resolve (or PATH) to choose the working
directory, shell command, and window-close behavior.
"""

final class URLHandlerDelegate: NSObject, NSApplicationDelegate {
    private let resolver: String?
    private let workerQueue = DispatchQueue(label: "local.review-worktree.open")
    private var inFlight = 0

    init(resolver: String?) {
        self.resolver = resolver
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        inFlight += urls.count
        let strings = urls.map(\.absoluteString)
        workerQueue.async {
            for urlString in strings {
                let shellLine = urlShellLine(urlString, resolver: self.resolver)
                do throws(ReviewProblem) {
                    try openInITerm2(shellLine)
                } catch {
                    writeStderr("review-worktree: \(error.description)")
                }
            }
            DispatchQueue.main.async {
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

let configuredResolver: String?
switch action {
case .help:
    print(usageText)
    exit(0)
case .run(let targets, let printOnly, let resolver):
    if !targets.isEmpty {
        exit(runTargets(targets, printOnly: printOnly, resolver: resolver))
    }
    let launchedFromAppBundle = CommandLine.arguments.first?.hasSuffix(".app/Contents/MacOS/review-worktree") == true
    let launchedByLaunchServices = ProcessInfo.processInfo.environment["XPC_SERVICE_NAME"]?.hasPrefix("application.") == true
    if printOnly || !launchedFromAppBundle || !launchedByLaunchServices || isatty(STDIN_FILENO) != 0 {
        writeStderr(usageText)
        exit(2)
    }
    configuredResolver = resolver
}

let app = NSApplication.shared
app.setActivationPolicy(.prohibited)
let delegate = URLHandlerDelegate(resolver: configuredResolver)
app.delegate = delegate
app.run()
