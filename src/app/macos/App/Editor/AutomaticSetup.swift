import Foundation
import SwiftUI

struct AutomaticSetup: Encodable {
  var enabled = true
  var account = AutomaticSetup.valid(NSUserName()) ? NSUserName() : ""
  var password = ""
  private enum CodingKeys: CodingKey { case account, password }

  /// The longest password Windows takes for a local account.
  static let passwordLimit = 127

  var isValid: Bool { Self.valid(account) && password.count <= Self.passwordLimit }

  static func valid(_ name: String) -> Bool {
    let forbidden = Set("\"/\\[]:;|=,+*?<>@")
    let reserved = ["administrator", "guest", "defaultaccount", "wdagutilityaccount"]
    let refused = name.contains { (character: Character) in
      forbidden.contains(character)
        || character.unicodeScalars.contains { $0.properties.generalCategory == .control }
    }
    return (1...20).contains(name.count) && !name.allSatisfy { $0 == "." || $0 == " " }
      && !refused && !reserved.contains(name.lowercased())
  }
}

/// Only for Windows installing on a new disk; an imported disk's existing OS would never
/// consume or eject the answer disk, leaving the password on disk.
struct AutomaticSetupSection: View {
  @Binding var setup: AutomaticSetup
  let hasNewDisk: Bool

  private var applies: Bool { hasNewDisk && setup.enabled }

  var body: some View {
    Section {
      Toggle(L10n.automaticSetup.text, isOn: hasNewDisk ? $setup.enabled : .constant(false))
        .disabled(!hasNewDisk)
      if applies {
        TextField(L10n.accountName.text, text: $setup.account)
          .help(L10n.accountNameRules.text)
        // Use oneTimeCode to suppress Passwords AutoFill for a new local account password.
        SecureField(L10n.password.text, text: $setup.password, prompt: Text(L10n.optional.text))
          .textContentType(.oneTimeCode)
      }
    } header: {
      Text(Guest.windows.name)
    } footer: {
      if !hasNewDisk {
        Text(L10n.automaticSetupNeedsNewDisk.text)
      } else if applies && !setup.account.isEmpty && !AutomaticSetup.valid(setup.account) {
        Text(L10n.accountNameUnavailable.text).foregroundStyle(.red)
      } else if applies && setup.password.count > AutomaticSetup.passwordLimit {
        Text(L10n.passwordTooLong.text).foregroundStyle(.red)
      } else {
        Text(L10n.automaticSetupDescription.text)
      }
    }
  }
}
