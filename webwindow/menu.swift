import AppKit

@objc private protocol UndoResponder {
    @objc(undo:) func undo(_ sender: NSMenuItem?)
    @objc(redo:) func redo(_ sender: NSMenuItem?)
}

/// Builds the application menu bar.
/// Includes Command-O (`Open URL…`), full screen (`^⌘F`), window closing
/// (`⌘W`), page reload (`⌘R`), page zoom (`⌘+`, `⌘=`, `⌘-`, `⌘0`), and text
/// editing commands for both web pages and the Open URL dialog.
func makeMainMenu(controller: BrowserController) -> NSMenu {
    let main = NSMenu()

    let appMenu = NSMenu()
    appMenu.addItem(withTitle: "About \(applicationName)",
                    action: #selector(NSApplication.orderFrontStandardAboutPanel(_:)),
                    keyEquivalent: "")
    appMenu.addItem(.separator())
    appMenu.addItem(withTitle: "Hide \(applicationName)",
                    action: #selector(NSApplication.hide(_:)),
                    keyEquivalent: "h")
    let hideOthers = appMenu.addItem(withTitle: "Hide Others",
                                     action: #selector(NSApplication.hideOtherApplications(_:)),
                                     keyEquivalent: "h")
    hideOthers.keyEquivalentModifierMask = [.command, .option]
    appMenu.addItem(withTitle: "Show All",
                    action: #selector(NSApplication.unhideAllApplications(_:)),
                    keyEquivalent: "")
    appMenu.addItem(.separator())
    appMenu.addItem(withTitle: "Quit \(applicationName)",
                    action: #selector(NSApplication.terminate(_:)),
                    keyEquivalent: "q")

    let fileMenu = NSMenu(title: "File")
    let openItem = fileMenu.addItem(withTitle: "Open URL…",
                                    action: #selector(BrowserController.showOpenURLDialog),
                                    keyEquivalent: "o")
    openItem.target = controller
    fileMenu.addItem(.separator())
    fileMenu.addItem(withTitle: "Close Window",
                     action: #selector(NSWindow.performClose(_:)),
                     keyEquivalent: "w")

    let editMenu = NSMenu(title: "Edit")
    editMenu.addItem(withTitle: "Undo", action: #selector(UndoResponder.undo(_:)), keyEquivalent: "z")
    editMenu.addItem(withTitle: "Redo", action: #selector(UndoResponder.redo(_:)), keyEquivalent: "Z")
    editMenu.addItem(.separator())
    editMenu.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
    editMenu.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
    editMenu.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
    editMenu.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")

    let viewMenu = NSMenu(title: "View")
    viewMenu.addItem(withTitle: "Reload Page",
                     action: #selector(BrowserWindow.reloadPage(_:)),
                     keyEquivalent: "r")
    viewMenu.addItem(.separator())
    viewMenu.addItem(withTitle: "Actual Size",
                     action: #selector(BrowserWindow.resetPageZoom(_:)),
                     keyEquivalent: "0")
    viewMenu.addItem(withTitle: "Zoom In",
                     action: #selector(BrowserWindow.zoomPageIn(_:)),
                     keyEquivalent: "+")
    let zoomInEquals = viewMenu.addItem(withTitle: "Zoom In",
                                        action: #selector(BrowserWindow.zoomPageIn(_:)),
                                        keyEquivalent: "=")
    zoomInEquals.isHidden = true
    zoomInEquals.allowsKeyEquivalentWhenHidden = true
    viewMenu.addItem(withTitle: "Zoom Out",
                     action: #selector(BrowserWindow.zoomPageOut(_:)),
                     keyEquivalent: "-")
    viewMenu.addItem(.separator())
    let fullScreenItem = viewMenu.addItem(withTitle: "Enter Full Screen",
                                          action: #selector(NSWindow.toggleFullScreen(_:)),
                                          keyEquivalent: "f")
    fullScreenItem.keyEquivalentModifierMask = [.command, .control]

    let windowMenu = NSMenu(title: "Window")
    windowMenu.addItem(withTitle: "Minimize",
                       action: #selector(NSWindow.performMiniaturize(_:)),
                       keyEquivalent: "m")
    windowMenu.addItem(withTitle: "Zoom",
                       action: #selector(NSWindow.performZoom(_:)),
                       keyEquivalent: "")
    windowMenu.addItem(.separator())
    windowMenu.addItem(withTitle: "Bring All to Front",
                       action: #selector(NSApplication.arrangeInFront(_:)),
                       keyEquivalent: "")

    for submenu in [appMenu, fileMenu, editMenu, viewMenu, windowMenu] {
        main.addItem(withTitle: submenu.title, action: nil, keyEquivalent: "").submenu = submenu
    }
    return main
}
