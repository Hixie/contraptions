import AppKit

let launchURLs: [URL]
switch parseLaunchArguments(CommandLine.arguments) {
case .success(.help):
    print("Usage: webwindow [URL ...]")
    exit(0)
case .success(.open(let urls)):
    launchURLs = urls
case .failure(let problem):
    FileHandle.standardError.write(Data("webwindow: \(problem)\n".utf8))
    exit(2)
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let controller = BrowserController()
let mainMenu = makeMainMenu(controller: controller)
app.mainMenu = mainMenu
app.windowsMenu = mainMenu.item(withTitle: "Window")?.submenu
let delegate = AppDelegate(controller: controller, initialURLs: launchURLs)
app.delegate = delegate
app.run()
