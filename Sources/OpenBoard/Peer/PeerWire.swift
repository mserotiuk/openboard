import CryptoKit
import Darwin
import Foundation
import Network
import OpenBoardCore

nonisolated enum PeerFailure: LocalizedError {
    case message(String)
    var errorDescription: String? { if case let .message(text) = self { text } else { nil } }
}

nonisolated enum PeerAddress {
    static func allowed(_ address: String) -> Bool {
        guard let ip = IPv4Address(address) else { return false }
        let bytes = Array(ip.rawValue)
        return bytes[0] == 100 && (64...127).contains(bytes[1])
    }

    static func local() async throws -> String {
        try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .utility).async {
                continuation.resume(with: Result { try findLocalAddress() })
            }
        }
    }

    private static func findLocalAddress() throws -> String {
        #if os(macOS)
        let path = ProcessInfo.processInfo.environment["PATH"] ?? ""
        let candidates = path.split(separator: ":").filter { $0.hasPrefix("/") }.map { "\($0)/tailscale" } +
            ["/Applications/Tailscale.app/Contents/MacOS/Tailscale", "/opt/homebrew/bin/tailscale", "/usr/local/bin/tailscale"]
        guard let executable = candidates.first(where: { FileManager.default.isExecutableFile(atPath: $0) }) else {
            throw PeerFailure.message("Install Tailscale to start the peer listener.")
        }
        let cli = Process()
        cli.executableURL = URL(filePath: executable)
        cli.arguments = ["ip", "-4"]
        let output = Pipe()
        cli.standardOutput = output
        cli.standardError = FileHandle.nullDevice
        let finished = DispatchSemaphore(value: 0)
        cli.terminationHandler = { _ in finished.signal() }
        try cli.run()
        guard finished.wait(timeout: .now() + 3) == .success else {
            if cli.isRunning { _ = kill(cli.processIdentifier, SIGKILL) }
            _ = finished.wait(timeout: .now() + .milliseconds(200))
            throw PeerFailure.message("Tailscale address lookup timed out. OpenBoard will retry.")
        }
        // One IPv4 address fits in 16 bytes. A subprocess inheriting stdout
        // must not hold the reader open after the CLI has exited.
        let reader = output.fileHandleForReading
        guard fcntl(reader.fileDescriptor, F_SETFL, O_NONBLOCK) != -1,
              let data = try? reader.read(upToCount: 64), data.count < 64 else {
            throw PeerFailure.message("Tailscale did not return an IPv4 address.")
        }
        let reported = String(decoding: data, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
        guard cli.terminationStatus == 0, allowed(reported) else {
            throw PeerFailure.message("Connect to Tailscale so it can report this device’s tailnet IPv4 address.")
        }
        var list: UnsafeMutablePointer<ifaddrs>?
        guard getifaddrs(&list) == 0 else { throw PeerFailure.message("Could not read the network interfaces.") }
        defer { freeifaddrs(list) }
        var entry = list
        while let current = entry {
            entry = current.pointee.ifa_next
            guard let addr = current.pointee.ifa_addr, addr.pointee.sa_family == AF_INET,
                  current.pointee.ifa_flags & UInt32(IFF_UP) != 0 else { continue }
            var buffer = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
            guard getnameinfo(addr, socklen_t(addr.pointee.sa_len), &buffer, socklen_t(buffer.count), nil, 0,
                              NI_NUMERICHOST) == 0 else { continue }
            let value = String(decoding: buffer.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self)
            if value == reported { return value }
        }
        throw PeerFailure.message("The address reported by Tailscale is absent from the active interfaces.")
        #else
        throw PeerFailure.message("Use a Mac to listen for peer connections.")
        #endif
    }
}

nonisolated struct PeerHello: Codable {
    let device: String
    let name: String
    let nonce: UUID
    let pairing: Bool
}

nonisolated struct PeerChallenge: Codable {
    let hello: Data
    let proof: Data
}

nonisolated struct PeerRequest: Codable {
    let subscribe: Bool
    let batch: String
    let cursor: Int64
}

nonisolated enum PeerCrypto {
    static func code() -> String {
        let bytes = SymmetricKey(size: .bits128).withUnsafeBytes { Array($0) }
        return stride(from: 0, to: bytes.count, by: 2).map {
            String(format: "%02X%02X", bytes[$0], bytes[$0+1])
        }.joined(separator: "-")
    }

    static func key(from code: String, client: String, server: String) throws -> Data {
        let hex = code.replacingOccurrences(of: "-", with: "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard hex.count == 32, hex.allSatisfy(\.isHexDigit), hex.utf8.count == 32 else {
            throw PeerFailure.message("Enter the full pairing code shown on the other device.")
        }
        let seed = SymmetricKey(data: Data(hex.uppercased().utf8))
        return HKDF<SHA256>.deriveKey(inputKeyMaterial: seed, salt: Data("OpenBoard pair 1".utf8),
                                      info: Data((client + "/" + server).utf8), outputByteCount: 32)
            .withUnsafeBytes { Data($0) }
    }

    static func session(key: Data, client: Data, server: Data) -> SymmetricKey {
        HKDF<SHA256>.deriveKey(inputKeyMaterial: SymmetricKey(data: key),
                               salt: Data(SHA256.hash(data: client)) + Data(SHA256.hash(data: server)),
                               info: Data("OpenBoard session 1".utf8), outputByteCount: 32)
    }

    static func seal<T: Encodable>(_ value: T, role: String, key: SymmetricKey) throws -> Data {
        try ChaChaPoly.seal(JSONEncoder().encode(value), using: key, authenticating: Data(role.utf8)).combined
    }

    static func open<T: Decodable>(_ type: T.Type, _ data: Data, role: String, key: SymmetricKey) throws -> T {
        let clear = try ChaChaPoly.open(ChaChaPoly.SealedBox(combined: data), using: key, authenticating: Data(role.utf8))
        return try JSONDecoder().decode(type, from: clear)
    }
}

/// One request per TCP connection. Each read is exact, with a size bound before allocation.
nonisolated struct PeerWire: Sendable {
    let connection: NWConnection
    static let maximum = 1024 * 1024 + 128

    // Sequence and direction are authenticated. An end flag inside the sealed
    // plaintext prevents truncation from turning a partial delta into a commit.
    func sendMessage<T: Encodable>(_ value: T, role: String, key: SymmetricKey) async throws {
        let data = try JSONEncoder().encode(value)
        var start = 0
        var sequence = 0
        repeat {
            let end = min(start + 1024 * 1024, data.count)
            var part = Data([end == data.count ? 1 : 0])
            part.append(data[start..<end])
            let aad = Data("\(role)/\(sequence)".utf8)
            try await send(ChaChaPoly.seal(part, using: key, authenticating: aad).combined)
            start = end
            sequence += 1
        } while start < data.count
    }

    func readMessage<T: Decodable>(_ type: T.Type, role: String, key: SymmetricKey) async throws -> T {
        var data = Data()
        var sequence = 0
        while true {
            let box = try ChaChaPoly.SealedBox(combined: try await read())
            let part = try ChaChaPoly.open(box, using: key, authenticating: Data("\(role)/\(sequence)".utf8))
            guard let end = part.first, end <= 1 else { throw PeerFailure.message("Invalid peer message.") }
            data.append(part.dropFirst())
            if end == 1 { return try JSONDecoder().decode(type, from: data) }
            sequence += 1
        }
    }

    private func deadline() -> Task<Void, Never> {
        Task {
            do { try await Task.sleep(for: .seconds(60)); connection.cancel() } catch {}
        }
    }

    func send(_ data: Data) async throws {
        guard data.count <= Self.maximum else { throw PeerFailure.message("Peer frame is too large.") }
        let timer = deadline()
        defer { timer.cancel() }
        var length = UInt32(data.count).bigEndian
        let packet = withUnsafeBytes(of: &length) { Data($0) } + data
        try await withCheckedThrowingContinuation { (done: CheckedContinuation<Void, Error>) in
            connection.send(content: packet, completion: .contentProcessed { error in
                if let error { done.resume(throwing: error) } else { done.resume() }
            })
        }
    }

    func read(limit: Int = maximum) async throws -> Data {
        let timer = deadline()
        defer { timer.cancel() }
        let header = try await exact(4)
        let size = header.reduce(0) { $0 * 256 + Int($1) }
        guard size > 0, size <= limit else { throw PeerFailure.message("Invalid peer frame size.") }
        return try await exact(size)
    }

    private func exact(_ size: Int) async throws -> Data {
        var result = Data()
        while result.count < size {
            let remaining = size - result.count
            let part: Data = try await withCheckedThrowingContinuation { done in
                connection.receive(minimumIncompleteLength: 1, maximumLength: min(remaining, 256 * 1024)) { data, _, _, error in
                    if let data, !data.isEmpty { done.resume(returning: data) }
                    else { done.resume(throwing: error.map { $0 as Error } ?? PeerFailure.message("Peer disconnected.")) }
                }
            }
            result.append(part)
        }
        return result
    }
}
