import Foundation
import Security

nonisolated struct PeerKeys {
    let local: String
    private func query(_ id: String) -> [String: Any] {
        [kSecClass as String: kSecClassGenericPassword, kSecAttrService as String: "OpenBoard.peer.v1." + local,
         kSecAttrAccount as String: id]
    }

    func get(_ id: String) throws -> Data {
        var search = query(id)
        search[kSecReturnData as String] = true
        var item: CFTypeRef?
        let status = SecItemCopyMatching(search as CFDictionary, &item)
        guard status == errSecSuccess, let data = item as? Data else {
            throw PeerFailure.message("Peer key unavailable (Keychain \(status)).")
        }
        return data
    }

    func put(_ key: Data, id: String) throws {
        var attrs = query(id)
        attrs[kSecValueData as String] = key
        attrs[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        var status = SecItemAdd(attrs as CFDictionary, nil)
        if status == errSecDuplicateItem {
            status = SecItemUpdate(query(id) as CFDictionary, [kSecValueData as String: key] as CFDictionary)
        }
        guard status == errSecSuccess else { throw PeerFailure.message("Could not save the peer key (Keychain \(status)).") }
    }

    func remove(_ id: String) throws {
        let status = SecItemDelete(query(id) as CFDictionary)
        guard [errSecSuccess, errSecItemNotFound].contains(status) else {
            throw PeerFailure.message("Could not remove the peer key (Keychain \(status)).")
        }
    }
}
