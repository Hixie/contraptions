import Foundation
import os

let logTimeFormatter = ISO8601DateFormatter()

/// The system log keeps every line, however github-hookbar was started;
/// `/usr/bin/log show --predicate 'subsystem == "local.github-hookbar"'`
/// lists them.
let systemLog = Logger(subsystem: "local.github-hookbar", category: "events")

func log(_ message: String) {
    systemLog.notice("\(message, privacy: .public)")
    let stamp = logTimeFormatter.string(from: Date())
    // Once the terminal github-hookbar was started from has gone, writing
    // fails, and the line is dropped.
    fputs("\(stamp) \(message)\n", stderr)
}
