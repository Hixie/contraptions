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
- Starting the application with no initial URLs shows the **Open URL** dialog.
- Closing every window leaves the application running. Pressing **Command-O**
  or clicking the Dock icon opens the dialog again.
- Pressing **Command-O** while viewing a full-screen window shows the dialog on
  that full-screen Space.

You can also pass one or more URLs on the command line or with `open -a`:

```sh
./WebWindow.app/Contents/MacOS/webwindow https://example.com
open -a ./WebWindow.app https://example.com
```

## Keyboard shortcuts

- `⌘O`: open the **Open URL** dialog.
- `^⌘F`: enter or exit full screen on the active window.
- `⌘R`: reload the active window's page, or retry a failed load.
- `⌘W`: close the active window.
- `⌘Q`: quit WebWindow.

Standard editing shortcuts (`⌘Z`, `⇧⌘Z`, `⌘X`, `⌘C`, `⌘V`, `⌘A`) work in both
web-page form fields and the **Open URL** dialog.

## Building and testing

Building requires the Xcode command line tools (`swiftc` and `codesign`). There
is no Xcode project. Running `make` compiles the Swift files directly into
`WebWindow.app`.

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
