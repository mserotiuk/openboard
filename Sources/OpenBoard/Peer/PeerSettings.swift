import SwiftUI

struct PeerSettings: View {
    let model: AppModel
    @AppStorage(SettingKey.peerEnabled) private var enabled = false
    @AppStorage(SettingKey.peerName) private var name = Host.current().localizedName ?? "Mac"
    @ViewState private var host = ""
    @ViewState private var code = ""
    @ViewState private var joining = false

    var body: some View {
        Form {
            Section {
                Toggle("Sync devices over Tailscale", isOn: $enabled)
                TextField("This device’s name", text: $name)
            }
            if enabled {
                Section("Pair another device") {
                    if let address = model.peerStatus.address {
                        LabeledContent("Tailscale address", value: address).textSelection(.enabled)
                        if let code = model.peerStatus.code {
                            LabeledContent("Pairing code", value: code).textSelection(.enabled).monospacedDigit()
                        }
                        Button("Show New Pairing Code") { Task { await model.makePeerCode() } }
                    } else { Text(model.peerStatus.error ?? "Starting listener…") }
                }
                Section("Connect to a device") {
                    TextField("Tailscale IPv4 address", text: $host)
                    SecureField("Pairing code", text: $code)
                    Button(joining ? "Connecting…" : "Pair and Sync") {
                        joining = true
                        Task {
                            if await model.joinPeer(host: host, code: code) { code = ""; host = "" }
                            joining = false
                        }
                    }.disabled(host.isEmpty || code.isEmpty || joining)
                }
                Section("Paired devices") {
                    if model.peerStatus.devices.isEmpty { Text("No paired devices").foregroundStyle(.secondary) }
                    ForEach(model.peerStatus.devices) { peer in
                        HStack {
                            VStack(alignment: .leading) {
                                Text(peer.name)
                                Text(peer.lastSync.map { "Last sync " + $0.formatted() } ?? "Waiting for first sync")
                                    .font(.caption).foregroundStyle(.secondary)
                                if let error = peer.lastError { Text(error).font(.caption).foregroundStyle(.red) }
                            }
                            Spacer()
                            Button("Remove") { Task { await model.removePeer(peer.id) } }
                        }
                    }
                }
            } else {
                Text("Turn on sync to pair this Mac with another device on your tailnet.")
                    .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .onChange(of: name) { Task { await model.configurePeers() } }
    }
}

struct PeerLifecycle: ViewModifier {
    let model: AppModel
    @AppStorage(SettingKey.peerEnabled) private var enabled = false

    func body(content: Content) -> some View {
        content.task(id: enabled) {
            await model.configurePeers()
            if enabled { await model.watchPeers() }
        }
    }
}

extension AppModel {
    func configurePeers() async {
        let enabled = defaults.bool(forKey: SettingKey.peerEnabled)
        if enabled, peerService == nil {
            let path = storePath
            let test = Launch.isTest
            do { peerService = try await Task.detached { try PeerService(path: path, test: test) }.value }
            catch { errorMessage = error.localizedDescription; return }
        }
        guard let service = peerService else { return }
        await service.configure(enabled: defaults.bool(forKey: SettingKey.peerEnabled),
                                name: defaults.string(forKey: SettingKey.peerName) ?? Host.current().localizedName ?? "Mac")
        peerStatus = await service.status()
    }

    func watchPeers() async {
        while !Task.isCancelled {
            if let service = peerService {
                await service.tick()
                peerStatus = await service.status()
            }
            do { try await Task.sleep(for: .seconds(1)) } catch { return }
        }
    }

    func syncDevices() async {
        guard let peerService else { return }
        await peerService.syncNow()
        peerStatus = await peerService.status()
    }

    func makePeerCode() async {
        guard let peerService else { return }
        do { _ = try await peerService.pairingCode() } catch { errorMessage = error.localizedDescription }
        peerStatus = await peerService.status()
    }

    func removePeer(_ id: String) async {
        guard let peerService else { return }
        do { try await peerService.remove(id) } catch { errorMessage = error.localizedDescription }
        peerStatus = await peerService.status()
    }

    func joinPeer(host: String, code: String) async -> Bool {
        guard let peerService else { return false }
        do {
            try await peerService.connect(host: host, peer: nil, code: code)
            peerStatus = await peerService.status()
            return true
        } catch { errorMessage = error.localizedDescription; return false }
    }
}
