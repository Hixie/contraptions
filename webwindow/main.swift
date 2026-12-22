import AppKit

let launchURLs: [URL]
switch parseLaunchArguments(CommandLine.arguments) {
case .success(.help):
    print("Usage: webwindow [URL ...]")
    exit(0)
case .success(.open(let urls)):
    launchURLs = urls
case .failure(let problem):
    writeDiagnostic(problem.description)
    exit(2)
}

let stateURL = defaultSessionStateURL
let instanceGuard: SingleInstanceGuard
switch SingleInstanceGuard.acquireOrForward(stateURL: stateURL, urls: launchURLs) {
case .forwarded:
    exit(0)
case .failed(let problem):
    writeDiagnostic(problem)
    exit(1)
case .primary(let acquired):
    instanceGuard = acquired
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let controller = BrowserController(sessionStore: SessionStore(url: stateURL))
let mainMenu = makeMainMenu(controller: controller)
app.mainMenu = mainMenu
app.windowsMenu = mainMenu.item(withTitle: "Window")?.submenu
let delegate = AppDelegate(controller: controller, initialURLs: launchURLs, instanceGuard: instanceGuard)
app.delegate = delegate
app.run()
