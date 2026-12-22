import Foundation

let applicationName = "WebWindow"

/// Writes a `webwindow:`-prefixed diagnostic line to `handle`.
func writeDiagnostic(_ message: String, to handle: FileHandle = .standardError) {
    try? handle.write(contentsOf: Data("webwindow: \(message)\n".utf8))
}

/// Why a URL string typed into the dialog or passed on the command line cannot
/// be opened in a web view.
struct URLProblem: Error, Equatable, CustomStringConvertible {
    let description: String
}

/// What the command-line arguments ask the program to do at startup.
enum LaunchAction: Equatable {
    case help
    case open([URL])
}

/// Whether `lowerScheme` names a document URL scheme that `WebWindow` loads
/// inside a `WKWebView`.
func isSupportedWebDocumentScheme(_ lowerScheme: String) -> Bool {
    ["http", "https", "file", "about", "data", "blob"].contains(lowerScheme)
}

/// Validates an explicit URL string saved in session state.
func parsePersistedWindowURL(_ text: String) -> URL? {
    guard !text.unicodeScalars.contains(where: { $0.properties.generalCategory == .control }),
          let colon = text.firstIndex(of: ":") else {
        return nil
    }
    let scheme = text[..<colon].lowercased()
    guard ["http", "https", "file", "about"].contains(scheme) else { return nil }
    return try? validateExplicitURL(text, scheme: scheme).get()
}

/// Turns an input string into a URL that `WKWebView` can load.
///
/// Paths starting with `/`, `./`, `../`, or `~` become `file:` URLs. Strings
/// with no URL scheme receive `http://` for loopback hosts (`localhost`,
/// `127.0.0.1`, `[::1]`) and `https://` for other hosts. Schemes outside
/// `isSupportedWebDocumentScheme` are refused.
func parseUserURL(
    _ text: String,
    homeDirectory: String = NSHomeDirectory(),
    currentDirectory: String = FileManager.default.currentDirectoryPath
) -> Result<URL, URLProblem> {
    let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !trimmed.isEmpty else {
        return .failure(URLProblem(description: "Enter a URL."))
    }

    if trimmed.hasPrefix("/") {
        return .success(URL(fileURLWithPath: trimmed))
    }
    if trimmed == "." || trimmed == ".." || trimmed.hasPrefix("./") || trimmed.hasPrefix("../") {
        let base = URL(fileURLWithPath: currentDirectory, isDirectory: true)
        return .success(URL(fileURLWithPath: trimmed, relativeTo: base).standardizedFileURL)
    }
    if trimmed.hasPrefix("~") {
        return expandTildePath(trimmed, homeDirectory: homeDirectory)
    }

    let authorityPrefix = trimmed.prefix { $0 != "/" && $0 != "?" && $0 != "#" }
    if let colon = authorityPrefix.firstIndex(of: ":") {
        let scheme = String(authorityPrefix[..<colon]).lowercased()
        let afterColon = trimmed[trimmed.index(after: colon)...]
        if afterColon.hasPrefix("//") {
            guard isValidSchemeSyntax(scheme) else {
                return .failure(URLProblem(description: "Enter a valid URL."))
            }
            return validateExplicitURL(trimmed, scheme: scheme)
        }
        if isSupportedWebDocumentScheme(scheme)
            || (isValidSchemeSyntax(scheme) && scheme != "localhost" && !scheme.contains(".") && !looksLikePortOrPath(afterColon)) {
            return validateExplicitURL(trimmed, scheme: scheme)
        }
    }

    guard !trimmed.contains(where: \.isWhitespace),
          let httpsURL = URL(string: "https://" + trimmed),
          let host = httpsURL.host(percentEncoded: false),
          isUsableHost(host) else {
        return .failure(URLProblem(description: "Enter a valid URL."))
    }
    if isLoopbackHost(host), let httpURL = URL(string: "http://" + trimmed) {
        return .success(httpURL)
    }
    return .success(httpsURL)
}

/// Parses command-line arguments after index 0 into a startup action.
/// LaunchServices process-serial-number flags and AppKit user-default
/// overrides are skipped.
func parseLaunchArguments(
    _ arguments: [String],
    homeDirectory: String = NSHomeDirectory(),
    currentDirectory: String = FileManager.default.currentDirectoryPath
) -> Result<LaunchAction, URLProblem> {
    var urls: [URL] = []
    var index = 1
    var literal = false
    while index < arguments.count {
        let arg = arguments[index]
        if !literal {
            if arg == "--" {
                literal = true
                index += 1
                continue
            }
            if arg == "-h" || arg == "--help" {
                return .success(.help)
            }
            if arg.hasPrefix("-psn_") {
                index += 1
                continue
            }
            if arg.hasPrefix("-NS") || arg.hasPrefix("-Apple") {
                index += arg.contains("=") ? 1 : 2
                continue
            }
            if arg.hasPrefix("-") {
                return .failure(URLProblem(description: "Unknown option: \(arg)"))
            }
        }
        switch parseUserURL(arg, homeDirectory: homeDirectory, currentDirectory: currentDirectory) {
        case .success(let url):
            urls.append(url)
        case .failure(let problem):
            return .failure(URLProblem(description: "\(arg): \(problem.description)"))
        }
        index += 1
    }
    return .success(.open(urls))
}

private func expandTildePath(_ text: String, homeDirectory: String) -> Result<URL, URLProblem> {
    if text == "~" {
        return .success(URL(fileURLWithPath: homeDirectory))
    }
    if text.hasPrefix("~/") {
        let suffix = String(text.dropFirst(2))
        let joined = homeDirectory.hasSuffix("/") ? homeDirectory + suffix : homeDirectory + "/" + suffix
        return .success(URL(fileURLWithPath: joined))
    }
    let afterTilde = text.dropFirst()
    let slash = afterTilde.firstIndex(of: "/") ?? afterTilde.endIndex
    let username = String(afterTilde[..<slash])
    guard let userHome = NSHomeDirectoryForUser(username) else {
        return .failure(URLProblem(description: "Unknown user directory: ~\(username)"))
    }
    let rest = String(afterTilde[slash...])
    return .success(URL(fileURLWithPath: userHome + rest))
}

private func validateExplicitURL(_ text: String, scheme: String) -> Result<URL, URLProblem> {
    guard isSupportedWebDocumentScheme(scheme) else {
        return .failure(URLProblem(description: "\(applicationName) cannot open '\(scheme):' URLs."))
    }
    if scheme != "data" && text.contains(where: \.isWhitespace) {
        return .failure(URLProblem(description: "Enter a valid URL."))
    }
    guard let url = URL(string: text) else {
        return .failure(URLProblem(description: "Enter a valid URL."))
    }
    if scheme == "http" || scheme == "https" {
        guard let host = url.host(percentEncoded: false), !host.isEmpty else {
            return .failure(URLProblem(description: "The URL has no host."))
        }
        guard isUsableHost(host) else {
            return .failure(URLProblem(description: "Enter a valid URL."))
        }
    } else if scheme == "file" {
        let host = url.host(percentEncoded: false) ?? ""
        guard url.isFileURL,
              host.isEmpty || host.lowercased() == "localhost",
              !url.path.isEmpty else {
            return .failure(URLProblem(description: "Enter a valid URL."))
        }
    }
    return .success(url)
}

private func isValidSchemeSyntax(_ text: String) -> Bool {
    guard let first = text.first, first.isASCII, first.isLetter else { return false }
    return text.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || "+-.".contains($0)) }
}

private func looksLikePortOrPath(_ suffix: Substring) -> Bool {
    guard let first = suffix.first, first.isASCII, first.isNumber else { return false }
    let digits = suffix.prefix { $0.isASCII && $0.isNumber }
    let rest = suffix.dropFirst(digits.count)
    return rest.isEmpty || rest.hasPrefix("/") || rest.hasPrefix("?") || rest.hasPrefix("#")
}

private func isUsableHost(_ host: String) -> Bool {
    if host.isEmpty || host == "." || host == ".." { return false }
    if host.contains(where: \.isWhitespace) { return false }
    if host.contains(":") {
        let stripped = host.hasPrefix("[") && host.hasSuffix("]") ? String(host.dropFirst().dropLast()) : host
        let addressPart: Substring
        if let percent = stripped.firstIndex(of: "%") {
            let zone = stripped[stripped.index(after: percent)...]
            guard !zone.isEmpty, zone.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber || "_-.".contains($0)) }) else {
                return false
            }
            addressPart = stripped[..<percent]
        } else {
            addressPart = stripped[...]
        }
        return !addressPart.isEmpty && addressPart.allSatisfy { $0.isASCII && ($0.isHexDigit || $0 == ":" || $0 == ".") }
    }
    if host.hasPrefix(".") || host.contains("..") { return false }
    guard host.contains(where: { $0.isLetter || $0.isNumber }) else { return false }
    let allowedScalars = CharacterSet.alphanumerics.union(.nonBaseCharacters)
    let labels = host.split(separator: ".", omittingEmptySubsequences: false)
    return labels.allSatisfy { label in
        if label.isEmpty { return true }
        guard label.first != "-", label.last != "-" else { return false }
        return label.allSatisfy { character in
            if character == "-" || character == "_" { return true }
            return character.unicodeScalars.allSatisfy { allowedScalars.contains($0) }
        }
    }
}

private func isLoopbackHost(_ host: String) -> Bool {
    let lower = host.lowercased()
    return lower == "localhost" || lower == "127.0.0.1" || lower == "::1" || lower == "[::1]"
}
