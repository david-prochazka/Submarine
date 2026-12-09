// The remembered login for macOS (remember_login.rs): a profile's vault key
// kept as a generic password in the user's login keychain, so the profile
// opens without its password on this Mac. Never synced to iCloud, and only
// readable while the Mac is unlocked. Built with TouchID.swift by build.rs.

import Foundation
import Security

private let service = "com.submarine.app.remember-login"

private func item(_ account: UnsafePointer<CChar>) -> [String: Any] {
    [
        kSecClass as String: kSecClassGenericPassword,
        kSecAttrService as String: service,
        kSecAttrAccount as String: String(cString: account),
    ]
}

// Each returns the keychain's own status: 0 is fine, errSecItemNotFound
// (-25300) is nothing kept, errSecUserCanceled (-128) is a prompt closed.

@_cdecl("sm_keychain_put")
public func sm_keychain_put(_ account: UnsafePointer<CChar>, _ data: UnsafePointer<UInt8>, _ len: Int) -> Int32 {
    var query = item(account)
    SecItemDelete(query as CFDictionary)
    query[kSecValueData as String] = Data(bytes: data, count: len)
    query[kSecAttrAccessible as String] = kSecAttrAccessibleWhenUnlockedThisDeviceOnly
    query[kSecAttrSynchronizable as String] = false
    return SecItemAdd(query as CFDictionary, nil)
}

@_cdecl("sm_keychain_get")
public func sm_keychain_get(
    _ account: UnsafePointer<CChar>,
    _ out: UnsafeMutablePointer<UInt8>, _ cap: Int, _ len: UnsafeMutablePointer<Int>
) -> Int32 {
    var query = item(account)
    query[kSecReturnData as String] = true
    query[kSecMatchLimit as String] = kSecMatchLimitOne
    var found: CFTypeRef?
    let status = SecItemCopyMatching(query as CFDictionary, &found)
    guard status == errSecSuccess else { return status }
    guard var data = found as? Data, data.count <= cap else { return errSecItemNotFound }
    defer { data.resetBytes(in: 0..<data.count) }
    data.copyBytes(to: out, count: data.count)
    len.pointee = data.count
    return errSecSuccess
}

@_cdecl("sm_keychain_delete")
public func sm_keychain_delete(_ account: UnsafePointer<CChar>) -> Int32 {
    SecItemDelete(item(account) as CFDictionary)
}
