import Foundation
import Network
import OpenBoardCore

nonisolated struct PairedDevice: Identifiable, Codable, Sendable {
    let id: String
    var name: String
    var address: String?
    var lastSync: Date?
    var lastError: String?
}

nonisolated struct PeerStatus: Sendable {
    var address: String?
    var code: String?
    var error: String?
    var devices: [PairedDevice] = []
}

actor PeerService {
    static let port = NWEndpoint.Port(rawValue: 47821)!
    private let store: ProjectStore
    private let id: String
    private let settings: UserDefaults
    private let keys: PeerKeys
    private let test: Bool
    private var testKeys: [String: Data] = [:]
    private var devices: [PairedDevice]
    private var lookupID: UUID?
    private var listener: NWListener?
    private var sockets: [UUID: NWConnection] = [:]
    private var subscriptions: [String: UUID] = [:]
    private var wake: UInt64 = 0
    private var listenWhenEnabled = true
    private var syncing = Set<String>()
    private var offer: (code: String, expires: Date)?
    private var enabled = false
    private var name = ""
    private var address: String?
    private var problem: String?
    private var lastRevision: Int64 = -1
    private var pendingSince: Date?
    private var lastRun = Date.distantPast
    private let loopback: Bool

    init(path: String, test: Bool = false, loopback: Bool = false) throws {
        store = try ProjectStore.open(path: path)
        id = try store.peerDeviceId()
        #if TEST_TOOLS
        self.test = test
        self.loopback = test && loopback && (path.hasPrefix("/tmp/") || path.hasPrefix("/private/tmp/"))
        #else
        self.test = false
        self.loopback = false
        #endif
        settings = .standard
        keys = PeerKeys(local: id)
        devices = self.test ? [] : settings.data(forKey: "pairedDevices." + id).flatMap {
            try? JSONDecoder().decode([PairedDevice].self, from: $0)
        } ?? []
    }

    private func persist() throws {
        guard !test else { return }
        settings.set(try JSONEncoder().encode(devices), forKey: "pairedDevices." + id)
    }

    func status() -> PeerStatus {
        PeerStatus(address: address, code: offer.flatMap { $0.expires > Date() ? $0.code : nil },
                   error: problem, devices: devices)
    }

    func configure(enabled: Bool, name: String, listen: Bool = true) async {
        self.name = name.isEmpty ? "OpenBoard" : String(name.prefix(100))
        self.enabled = enabled
        listenWhenEnabled = listen
        if !enabled || !listen { lookupID = nil }
        if !enabled {
            listener?.cancel()
            listener = nil
            address = nil
            offer = nil
            for connection in sockets.values { connection.cancel() }
            sockets.removeAll()
            subscriptions.removeAll()
            problem = nil
            return
        }
        guard listen, listener == nil, lookupID == nil else { return }
        let ticket = UUID()
        lookupID = ticket
        defer { if lookupID == ticket { lookupID = nil } }
        do {
            let host = loopback ? "127.0.0.1" : try await PeerAddress.local()
            guard lookupID == ticket else { return }
            let params = NWParameters.tcp
            params.requiredLocalEndpoint = .hostPort(host: .init(host), port: Self.port)
            let server = try NWListener(using: params)
            listener = server
            server.newConnectionHandler = { [weak self] connection in
                Task { await self?.incoming(connection) }
            }
            server.stateUpdateHandler = { [weak self, weak server] state in
                guard let server else { return }
                Task { await self?.updateListener(server, state: state, host: host) }
            }
            server.start(queue: .global(qos: .utility))
        } catch { if lookupID == ticket { problem = error.localizedDescription } }
    }

    private func updateListener(_ server: NWListener, state: NWListener.State, host: String) {
        guard listener === server else { return }
        switch state {
        case .ready: address = host; problem = nil
        case .failed(let error): problem = error.localizedDescription; address = nil; server.cancel(); listener = nil
        case .waiting(let error): problem = error.localizedDescription; address = nil
        default: break
        }
    }

    func pairingCode() throws -> String {
        guard enabled, address != nil else { throw PeerFailure.message("The listener must be ready to pair.") }
        let code = PeerCrypto.code()
        offer = (code, Date().addingTimeInterval(300))
        return code
    }

    func remove(_ peer: String) throws {
        if test { testKeys.removeValue(forKey: peer) } else { try keys.remove(peer) }
        if let ticket = subscriptions.removeValue(forKey: peer) { sockets[ticket]?.cancel() }
        devices.removeAll { $0.id == peer }
        try persist()
    }

    private func key(_ peer: String) throws -> Data {
        guard devices.contains(where: { $0.id == peer }) else { throw PeerFailure.message("This device is not paired.") }
        if test {
            guard let key = testKeys[peer] else { throw PeerFailure.message("Missing test key.") }
            return key
        }
        return try keys.get(peer)
    }

    private func remember(_ hello: PeerHello, key: Data, endpoint: String?) throws {
        if test { testKeys[hello.device] = key } else { try keys.put(key, id: hello.device) }
        devices.removeAll { $0.id == hello.device }
        devices.append(PairedDevice(id: hello.device, name: hello.name, address: endpoint))
        try persist()
    }

    private func result(_ peer: String, error: Error? = nil, name: String? = nil) {
        guard let i = devices.firstIndex(where: { $0.id == peer }) else { return }
        devices[i].lastError = error?.localizedDescription
        if error == nil { devices[i].lastSync = Date() }
        if let name { devices[i].name = name }
        try? persist()
    }

    private func valid(_ host: String) -> Bool { PeerAddress.allowed(host) || (loopback && host == "127.0.0.1") }

    private func hello(pairing: Bool) throws -> Data {
        try JSONEncoder().encode(PeerHello(device: id, name: name, nonce: UUID(), pairing: pairing))
    }

    private func decode(_ data: Data) throws -> PeerHello {
        let hello = try JSONDecoder().decode(PeerHello.self, from: data)
        guard UUID(uuidString: hello.device) != nil, hello.device != id, hello.name.count <= 100 else {
            throw PeerFailure.message("Invalid device identity.")
        }
        return hello
    }

    private func begin(_ connection: NWConnection) -> UUID {
        let ticket = UUID()
        sockets[ticket] = connection
        connection.start(queue: .global(qos: .utility))
        return ticket
    }

    private func finish(_ ticket: UUID) {
        sockets.removeValue(forKey: ticket)?.cancel()
    }

    private func incoming(_ connection: NWConnection) async {
        guard enabled, sockets.count < 12, case .hostPort(let host, _) = connection.endpoint,
              case .ipv4(let ip) = host, valid(ip.debugDescription.split(separator: "%").first.map(String.init) ?? "") else {
            connection.cancel(); return
        }
        let ticket = begin(connection)
        defer { finish(ticket) }
        let wire = PeerWire(connection: connection)
        var verified: String?
        do {
            let first = try await wire.read(limit: 4096)
            let client = try decode(first)
            let candidate = offer
            let shared: Data
            if client.pairing {
                guard let candidate, candidate.expires > Date() else { throw PeerFailure.message("Pairing code expired.") }
                shared = try PeerCrypto.key(from: candidate.code, client: client.device, server: id)
            } else { shared = try key(client.device) }
            let second = try hello(pairing: client.pairing)
            let session = PeerCrypto.session(key: shared, client: first, server: second)
            let proof = try PeerCrypto.seal(store.peerCursor(source: client.device), role: "challenge", key: session)
            try await wire.send(JSONEncoder().encode(PeerChallenge(hello: second, proof: proof)))
            let request = try await wire.readMessage(PeerRequest.self, role: "request", key: session)
            guard enabled, sockets[ticket] != nil else { return }
            if client.pairing {
                guard let offer, offer.code == candidate?.code, offer.expires > Date() else { return }
                try remember(client, key: shared, endpoint: nil)
                self.offer = nil
            } else { guard try key(client.device) == shared else { return } }
            verified = client.device
            _ = try store.peerApply(source: client.device, batch: request.batch)
            let revision = try store.peerRevision()
            let generation = wake
            let batch = try store.peerChangesSince(cursor: request.cursor)
            try await wire.sendMessage(batch, role: "response", key: session)
            result(client.device, name: client.name)
            // A phone can keep its outbound socket open while foregrounded. Wake it
            // after a Mac edit or a manual sync without opening a listener on iOS.
            if request.subscribe {
                for _ in 0..<40 {
                    guard enabled, sockets[ticket] != nil, devices.contains(where: { $0.id == client.device }) else { return }
                    if generation != wake || (try? store.peerRevision()) != revision { break }
                    try await Task.sleep(for: .seconds(1))
                }
                try await wire.send(PeerCrypto.seal(true, role: "wake", key: session))
            }
        } catch { if let verified { result(verified, error: error) } }
    }

    func connect(host: String, peer: String?, code: String?) async throws {
        guard enabled, valid(host) else { throw PeerFailure.message("Enter the other device’s Tailscale IPv4 address.") }
        guard syncing.insert(host).inserted else {
            if code != nil { throw PeerFailure.message("A connection to this device is already in progress.") }
            return
        }
        defer { syncing.remove(host) }
        let wire = PeerWire(connection: NWConnection(host: .init(host), port: Self.port, using: .tcp))
        let ticket = begin(wire.connection)
        var keepSocket = false
        defer { if !keepSocket { finish(ticket) } }
        do {
            let first = try hello(pairing: code != nil)
            try await wire.send(first)
            let challenge = try JSONDecoder().decode(PeerChallenge.self, from: try await wire.read(limit: 8192))
            let server = try decode(challenge.hello)
            guard server.pairing == (code != nil), peer == nil || peer == server.device else {
                throw PeerFailure.message("The peer identity has changed.")
            }
            let shared = try code.map { try PeerCrypto.key(from: $0, client: id, server: server.device) } ?? key(server.device)
            let session = PeerCrypto.session(key: shared, client: first, server: challenge.hello)
            let cursor = try PeerCrypto.open(Int64.self, challenge.proof, role: "challenge", key: session)
            guard enabled else { return }
            if code != nil { try remember(server, key: shared, endpoint: host) }
            let request = try PeerRequest(subscribe: true, batch: store.peerChangesSince(cursor: cursor), cursor: store.peerCursor(source: server.device))
            try await wire.sendMessage(request, role: "request", key: session)
            let batch = try await wire.readMessage(String.self, role: "response", key: session)
            guard enabled, try key(server.device) == shared else { return }
            _ = try store.peerApply(source: server.device, batch: batch)
            result(server.device, name: server.name)
            if request.subscribe {
                if let old = subscriptions.updateValue(ticket, forKey: server.device) { sockets[old]?.cancel() }
                keepSocket = true
                Task {
                    do {
                        _ = try PeerCrypto.open(Bool.self, try await wire.read(limit: 512), role: "wake", key: session)
                        finish(ticket)
                        guard enabled, subscriptions[server.device] == ticket else { return }
                        subscriptions.removeValue(forKey: server.device)
                        try await connect(host: host, peer: server.device, code: nil)
                    } catch {
                        finish(ticket)
                        if subscriptions[server.device] == ticket {
                            subscriptions.removeValue(forKey: server.device)
                            result(server.device, error: error)
                        }
                    }
                }
            }
        } catch {
            if let peer { result(peer, error: error) }
            throw error
        }
    }

    func syncNow(manual: Bool = true) async {
        guard enabled else { return }
        if manual { wake &+= 1 }
        lastRun = Date()
        for device in devices {
            if let address = device.address { try? await connect(host: address, peer: device.id, code: nil) }
        }
    }

    func tick() async {
        guard enabled else { return }
        if listenWhenEnabled && listener == nil { await configure(enabled: true, name: name) }
        let revision = (try? store.peerRevision()) ?? lastRevision
        if lastRevision != revision { pendingSince = Date(); lastRevision = revision }
        if Date().timeIntervalSince(lastRun) >= 180 || pendingSince.map({ Date().timeIntervalSince($0) >= 1 }) == true {
            pendingSince = nil
            await syncNow(manual: false)
        }
    }
}
