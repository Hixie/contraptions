# WebWindow

A macOS application (`WebWindow.app`) where each window displays a single
WebKit web view. The window has no address bar, no toolbar, no tab bar, and no
back or forward buttons. Every window supports native macOS full-screen mode.

## How navigation works

Opening any link inside a window leaves that window on its current page. The
target URL opens in a new window. This applies to ordinary links, fragment
links (`#section`), links inside `<iframe>` elements, links with
`target="_blank"`, and pages opened with `window.open`. When the window where
the link was activated is in full screen or entering full screen, the new
window also enters full screen in its own macOS Space.

Initial page loads, HTTP redirects, `<iframe>` document loads, `javascript:`
links, and page reloads (`⌘R`) stay in the current window. When a page fails to
load, the window displays the attempted address and the error description.
Pressing `⌘R` retries that address. WebWindow hands non-document links such as
`mailto:` to macOS so their default application opens them. No browser window
opens for those links.

## Opening a URL

Press **Command-O** (`⌘O`) at any time to open the **Open URL** dialog. Type a
URL and press Return to open that URL in a new window. Press Escape to dismiss
the dialog.

- Addresses without a scheme default to `http://` for loopback hosts
  (`localhost`, `127.0.0.1`, `[::1]`) and `https://` for all other hosts.
- Paths starting with `/`, `./`, `../`, or `~` open as `file:` URLs.
- Starting the application with no initial URLs and no saved windows shows the
  **Open URL** dialog.
- Closing every window leaves the application running. Pressing **Command-O**
  or clicking the Dock icon opens the dialog again.
- Pressing **Command-O** while viewing a full-screen window shows the dialog on
  that full-screen Space.

You can also pass one or more URLs on the command line or with `open -a`:

```sh
./WebWindow.app/Contents/MacOS/webwindow https://example.com
open -a ./WebWindow.app https://example.com
```

Running `webwindow` with URLs while WebWindow is already open sends those URLs
to the running application and exits. Running `webwindow` with no arguments
activates the running application.

## Remembering open windows

WebWindow saves its open `http:`, `https:`, `file:`, and `about:` windows to
`~/Library/Application Support/WebWindow/state` whenever windows open, close,
move, resize, change URL, zoom, change stacking order, or enter and exit full
screen. Setting `WEBWINDOW_STATE` in the environment changes the path of that
state file. Processes using different `WEBWINDOW_STATE` paths run independently
of one another. `data:` windows, `blob:` windows, and blank popup windows that
have not navigated to a URL are omitted. Quitting the application (`⌘Q`) flushes pending
writes to disk before exiting. Launching WebWindow again reopens every saved
window at its saved position, size, zoom level, full-screen state, and stacking
order. Each reopened window loads its saved address. URLs passed on the command
line or with `open -a` open in new windows alongside any restored windows. A
restored window whose title bar sits above a display's visible area or overlaps
less than 64 by 20 points of any connected display moves onto the connected
display with the largest overlap. When no connected display overlaps the saved
frame, the window moves onto the primary display.

## Keyboard shortcuts

- `⌘O`: open the **Open URL** dialog.
- `^⌘F`: enter or exit full screen on the active window.
- `⌘+` (or `⌘=`): zoom in on the active window's page.
- `⌘-`: zoom out on the active window's page.
- `⌘0`: reset the active window's page zoom to actual size.
- `⌘R`: reload the active window's page, or retry a failed load.
- `⌘W`: close the active window.
- `⌘Q`: quit WebWindow.

Standard editing shortcuts (`⌘Z`, `⇧⌘Z`, `⌘X`, `⌘C`, `⌘V`, `⌘A`) work in both
web-page form fields and the **Open URL** dialog.

## Building and testing

Building requires the Xcode command line tools (`swiftc`, `iconutil`, and
`codesign`). There is no Xcode project. Running `make` renders `AppIcon.icns`
and compiles the Swift files directly into `WebWindow.app`.

```sh
make            # builds ./WebWindow.app
make test       # builds WebWindow.app and runs tests/main.swift
make run        # builds and runs WebWindow in the foreground
```

The test suite runs a local HTTP server on `127.0.0.1` and loads pages into
real `WKWebView` instances. The test runner stays out of the Dock and menu bar,
and keeps its windows transparent and ignored by the mouse. Full-screen
transitions run in memory.

## Installing

```sh
make install
```

This copies `WebWindow.app` to `~/Applications/WebWindow.app`, signs the
installed bundle, and links `~/.local/bin/webwindow` to the executable inside
the bundle.

```sh
make uninstall
```

This removes `~/Applications/WebWindow.app` and `~/.local/bin/webwindow`.
