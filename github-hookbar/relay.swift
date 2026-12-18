import Foundation
import Network

/// GitHub caps webhook payloads at 25 MB, and the request around one adds a
/// few kilobytes of headers.
let maximumRequestLength = 32 * 1024 * 1024

// MARK: - The relay connection

/// One connection to the relay, over TLS 1.3, which sends each delivery as a
/// frame and nothing in between. A frame is the length of an HTTP request,
/// as a 32-bit big-endian integer, followed by the request exactly as the
/// relay received it. It reports when the connection is up, each delivery,
/// and once that the connection has ended; a frame that the end of the
/// connection cuts short is not a delivery. All methods and callbacks run on
/// the main thread.
final class RelayConnection: Connection {
    var onReady: (() -> Void)?
    var onDelivery: ((Delivery) -> Void)?
    var onEnded: ((String) -> Void)?
    private let connection: NWConnection
    private var buffer = Data()
    private var ended = false

    /// The relay's certificate must name the configured host and come from
    /// one of `authorities`, or, when there are none, from an authority the
    /// system trusts.
    init(_ configuration: Configuration, authorities: [SecCertificate] = []) {
        // The relay sends nothing while no deliveries arrive, so keepalive
        // probes are what notice a connection that died silently, for
        // example while the computer slept.
        let tcp = NWProtocolTCP.Options()
        tcp.enableKeepalive = true
        tcp.keepaliveIdle = 60
        tcp.keepaliveInterval = 10
        tcp.keepaliveCount = 3
        let tls = NWProtocolTLS.Options()
        sec_protocol_options_set_min_tls_protocol_version(tls.securityProtocolOptions, .TLSv13)
        if !authorities.isEmpty {
            sec_protocol_options_set_verify_block(tls.securityProtocolOptions, { _, trust, complete in
                let trust = sec_trust_copy_ref(trust).takeRetainedValue()
                SecTrustSetAnchorCertificates(trust, authorities as CFArray)
                complete(SecTrustEvaluateWithError(trust, nil))
            }, .main)
        }
        connection = NWConnection(host: NWEndpoint.Host(configuration.host),
                                  port: NWEndpoint.Port(integerLiteral: configuration.port),
                                  using: NWParameters(tls: tls, tcp: tcp))
    }

    func start() {
        connection.stateUpdateHandler = { [weak self] state in
            switch state {
            case .ready:
                if self?.ended == false {
                    self?.onReady?()
                }
            case .waiting(let error), .failed(let error):
                self?.end(describe(error))
            default:
                break
            }
        }
        connection.start(queue: .main)
        receive()
    }

    func cancel() {
        ended = true
        connection.cancel()
    }

    private func end(_ reason: String) {
        guard !ended else { return }
        cancel()
        onEnded?(reason)
    }

    private func receive() {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 1 << 20) {
            [weak self] data, _, isComplete, error in
            guard let self, !ended else { return }
            if let data {
                buffer.append(data)
                readFrames()
            }
            if ended {
                return
            } else if let error {
                end(describe(error))
            } else if isComplete {
                end("the relay closed the connection")
            } else {
                receive()
            }
        }
    }
}

extension RelayConnection {
    /// Takes every complete frame out of the buffer. Consumed bytes are
    /// removed rather than sliced off, so that their storage is freed.
    private func readFrames() {
        while !ended, buffer.count >= 4 {
            let length = buffer.prefix(4).reduce(0) { $0 << 8 | Int($1) }
            guard length <= maximumRequestLength else {
                end("the relay sent a frame of \(length) bytes")
                return
            }
            let frameEnd = buffer.startIndex + 4 + length
            guard buffer.endIndex >= frameEnd else { return }
            let request = buffer[(buffer.startIndex + 4)..<frameEnd]
            if let delivery = Delivery(request) {
                onDelivery?(delivery)
            } else {
                log("ignoring a frame from the relay that is not an HTTP request")
            }
            buffer.removeSubrange(..<frameEnd)
        }
    }
}

func describe(_ error: NWError) -> String {
    switch error {
    case .posix(let code):
        return String(cString: strerror(code.rawValue))
    case .dns(let code):
        return "could not look up the relay's address (\(code))"
    case .tls(let code):
        return "TLS with the relay failed (\(SecCopyErrorMessageString(code, nil) as String? ?? "\(code)"))"
    default:
        return error.localizedDescription
    }
}

// MARK: - Deliveries

/// One delivery: the headers of the HTTP request that carried it, and its
/// body, exactly as GitHub sent it.
struct Delivery {
    /// The header values, by header name in lowercase. Proxies on the way
    /// can change the case of header names.
    let headers: [String: String]
    let body: Data

    /// Splits an HTTP request into its headers and body.
    init?(_ request: Data) {
        guard let blank = request.range(of: Data("\r\n\r\n".utf8)) else { return nil }
        var headers: [String: String] = [:]
        // The first line is the request line, not a header. The values are
        // bytes, read as Latin-1, which every byte is.
        for line in request[..<blank.lowerBound].split(separator: UInt8(ascii: "\n")).dropFirst() {
            let text = String(String.UnicodeScalarView(
                (line.last == UInt8(ascii: "\r") ? line.dropLast() : line).map { Unicode.Scalar($0) }))
            let parts = text.split(separator: ":", maxSplits: 1, omittingEmptySubsequences: false)
            if parts.count == 2 {
                headers[parts[0].lowercased()] = parts[1].trimmingCharacters(in: .whitespaces)
            }
        }
        self.headers = headers
        body = Data(request[blank.upperBound...])
    }
}
