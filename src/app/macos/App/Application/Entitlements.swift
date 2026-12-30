import Security

/// Reads entitlements from the app signature so ungranted features show as unavailable.
enum Entitlements {
  static let bridgedNetworking = granted("com.apple.vm.networking")
  static let usbAccessories = granted("com.apple.developer.accessory-access.usb")

  private static func granted(_ name: String) -> Bool {
    guard let task = SecTaskCreateFromSelf(nil),
      let value = SecTaskCopyValueForEntitlement(task, name as CFString, nil)
    else { return false }
    return value as? Bool == true
  }
}
