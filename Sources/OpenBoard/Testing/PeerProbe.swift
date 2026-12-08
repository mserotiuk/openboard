#if TEST_TOOLS
import Foundation
import CryptoKit
import OpenBoardCore

/// Two OS processes exercise the shipping handshake, framing and merge. Only the
/// loopback bind and secret vault are substituted. The fixture never logs a code.
enum PeerProbe {
    static func run(_ role: String) async throws {
        guard let path = ProcessInfo.processInfo.environment["APP_STORE"] else { throw PeerFailure.message("Missing test store.") }
        let url = URL(filePath: path).resolvingSymlinksInPath()
        guard url.path.hasPrefix("/private/tmp/") || url.path.hasPrefix("/tmp/") else {
            throw PeerFailure.message("Use a temporary store.")
        }
        let dir = url.deletingLastPathComponent()
        let store = try ProjectStore.open(path: path)
        let service = try PeerService(path: path, test: true, loopback: true)
        switch role {
        case "stalled-cli":
            let listener = try PeerService(path: path, test: true)
            let marker = dir.appending(path: "stalled-pid")
            let clock = ContinuousClock()
            for disable in [false, true] {
                let start = clock.now
                let lookup = Task { await listener.configure(enabled: true, name: "Deadline fixture") }
                while !FileManager.default.fileExists(atPath: marker.path) {
                    guard start.duration(to: clock.now) < .seconds(2) else { throw PeerFailure.message("CLI did not start.") }
                    try await Task.sleep(for: .milliseconds(20))
                }
                let requested = clock.now
                _ = await listener.status()
                if disable { await listener.configure(enabled: false, name: "Deadline fixture") }
                guard requested.duration(to: clock.now) < .seconds(1) else {
                    throw PeerFailure.message("Stalled CLI blocked peer status or disable.")
                }
                await lookup.value
                let state = await listener.status()
                guard start.duration(to: clock.now) < .seconds(5), state.address == nil,
                      disable ? state.error == nil : state.error?.contains("timed out") == true else {
                    throw PeerFailure.message("Missing bounded lookup or stale listener status.")
                }
                let pid = Int32(try String(contentsOf: marker, encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines))!
                guard kill(pid, 0) == -1 && errno == ESRCH else { throw PeerFailure.message("Timed-out CLI is still running.") }
                try FileManager.default.removeItem(at: marker)
            }
            print("Stalled CLI timed out and exited; status and disable remained responsive.")
        case "server":
            let project = try store.createProject(name: "Peer fixture")
            let lane = try store.lanes(projectId: project.id)[0]
            var task = try store.createTask(laneId: lane.id, title: "From server", atTop: false)
            task.notes = String(repeating: "abc", count: 420_000)
            _ = try store.updateTask(task: task)
            await service.configure(enabled: true, name: "Fixture Mac")
            for _ in 0..<100 {
                if await service.status().address != nil { break }
                try await Task.sleep(for: .milliseconds(50))
            }
            let code = try await service.pairingCode()
            try Data(code.utf8).write(to: dir.appending(path: "code"), options: .atomic)
            for _ in 0..<300 {
                if try store.tasks(projectId: project.id).contains(where: { $0.title == "From client" }) {
                    if await service.status().devices.first?.lastSync != nil {
                        _ = try store.createTask(laneId: lane.id, title: "Server wake", atTop: false)
                        for _ in 0..<100 {
                            if FileManager.default.fileExists(atPath: dir.appending(path: "received").path) { break }
                            try await Task.sleep(for: .milliseconds(100))
                        }
                        guard FileManager.default.fileExists(atPath: dir.appending(path: "received").path),
                              let peer = await service.status().devices.first else { throw PeerFailure.message("Missing wake acknowledgement.") }
                        try await service.remove(peer.id)
                        try Data().write(to: dir.appending(path: "revoked"))
                        for _ in 0..<100 {
                            if FileManager.default.fileExists(atPath: dir.appending(path: "finished").path) { break }
                            try await Task.sleep(for: .milliseconds(100))
                        }
                        // Allow the response to leave the socket before terminating this test process.
                        try await Task.sleep(for: .milliseconds(500))
                        print("Server received client task and recorded a successful authenticated sync.")
                        return
                    }
                }
                try await Task.sleep(for: .milliseconds(100))
            }
            throw PeerFailure.message("Server did not receive client edit.")
        case "client":
            await service.configure(enabled: true, name: "Fixture phone", listen: false)
            guard !PeerAddress.allowed("127.0.0.1"), !PeerAddress.allowed("192.168.1.1"),
                  PeerAddress.allowed("100.64.0.1"), PeerAddress.allowed("100.127.255.255") else {
                throw PeerFailure.message("Address filter failed.")
            }
            // The test runner supplies a tailscale CLI reporting an address absent from this host.
            if (try? await PeerAddress.local()) != nil {
                throw PeerFailure.message("Listener accepted an address that Tailscale did not report.")
            }
            print("Listener refused a tunnel address that Tailscale did not report.")
            do {
                try await service.connect(host: "127.0.0.1", peer: nil, code: PeerCrypto.code())
                throw PeerFailure.message("Wrong code was accepted.")
            } catch CryptoKitError.authenticationFailure {}
            print("Wrong code rejected before database exchange.")
            let code = try String(contentsOf: dir.appending(path: "code"), encoding: .utf8)
            try await service.connect(host: "127.0.0.1", peer: nil, code: code)
            let project = try store.projects(includeArchived: false)[0]
            guard let task = try store.tasks(projectId: project.id).first, task.title == "From server",
                  task.notes == String(repeating: "abc", count: 420_000) else { throw PeerFailure.message("Incomplete multi-frame server task.") }
            print("Client paired and received server task with 1,260,000 note bytes across authenticated frames.")
            let lane = try store.lanes(projectId: project.id)[0]
            _ = try store.createTask(laneId: lane.id, title: "From client", atTop: false)
            guard let peer = await service.status().devices.first else { throw PeerFailure.message("Missing paired peer.") }
            try await service.connect(host: "127.0.0.1", peer: peer.id, code: nil)
            print("Client reconnected with paired key and sent offline edit.")
            for _ in 0..<100 {
                if try store.tasks(projectId: project.id).contains(where: { $0.title == "Server wake" }) { break }
                try await Task.sleep(for: .milliseconds(100))
            }
            guard try store.tasks(projectId: project.id).contains(where: { $0.title == "Server wake" }) else {
                throw PeerFailure.message("Client did not receive the server edit on its foreground subscription.")
            }
            print("Server edit woke the client over its outbound connection.")
            try Data().write(to: dir.appending(path: "received"))
            for _ in 0..<100 {
                if FileManager.default.fileExists(atPath: dir.appending(path: "revoked").path) { break }
                try await Task.sleep(for: .milliseconds(100))
            }
            var rejected = false
            do { try await service.connect(host: "127.0.0.1", peer: peer.id, code: nil) } catch { rejected = true }
            guard rejected else { throw PeerFailure.message("Removed peer still authenticated.") }
            print("Removed peer rejected on reconnect.")
            try Data().write(to: dir.appending(path: "finished"))
        default: throw PeerFailure.message("Unknown peer probe role.")
        }
    }
}
#endif
