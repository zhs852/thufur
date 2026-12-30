import Foundation

/// Stored in App Group defaults so the `thufur-mcp` helper can read it.
enum AgentAccess: String, CaseIterable, Identifiable {
  case always, whileOpen, never
  static let group = "Q6778FGCPH.moe.zhs.thufur"
  private static let key = "agentAccess"
  var id: Self { self }
  var label: String {
    switch self {
    case .always: L10n.agentsAlways.text
    case .whileOpen: L10n.agentsWhileOpen.text
    case .never: L10n.agentsNever.text
    }
  }
  static var stored: AgentAccess {
    UserDefaults(suiteName: group)?.string(forKey: key).flatMap(AgentAccess.init) ?? .never
  }
  func store() { UserDefaults(suiteName: Self.group)?.set(rawValue, forKey: Self.key) }

  static let command = Bundle.main.bundleURL.appendingPathComponent(
    "Contents/Helpers/thufur-mcp"
  ).path

  /// In English, since an agent reads it.
  static let prompt =
    "Add Thufur as a local stdio MCP server named thufur, with the command `\(command)`. "
    + "Then reconnect or start a new session so its tools load."
}
