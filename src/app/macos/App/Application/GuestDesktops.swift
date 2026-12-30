import Foundation

/// Kept separate from `AppModel` because guest window moves update frequently.
@MainActor
final class GuestDesktops: ObservableObject {
  @Published private(set) var values: [String: GuestDesktop] = [:]

  subscript(id: String) -> GuestDesktop? { values[id] }

  func set(_ desktop: GuestDesktop?, id: String) {
    if values[id] != desktop { values[id] = desktop }
  }
}
