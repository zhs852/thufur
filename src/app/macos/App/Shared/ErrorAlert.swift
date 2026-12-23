import SwiftUI

extension View {
  func errorAlert(_ message: Binding<String?>) -> some View {
    alert(L10n.errorTitle.text, isPresented: message.isPresent()) {
      Button(L10n.ok.text) { message.wrappedValue = nil }
    } message: {
      Text(message.wrappedValue ?? "")
    }
  }

  /// Asks before `perform` loses something of `item`, while that is set.
  func destructiveAlert<Item>(
    _ item: Binding<Item?>, title: (Item) -> L10n, message: L10n, action: L10n,
    perform: @escaping (Item) -> Void
  ) -> some View {
    alert(
      item.wrappedValue.map { title($0).text } ?? "", isPresented: item.isPresent(),
      presenting: item.wrappedValue
    ) { item in
      Button(L10n.cancel.text, role: .cancel) {}
      Button(action.text, role: .destructive) { perform(item) }
    } message: { _ in
      Text(message.text)
    }
  }
}

@MainActor extension Binding {
  /// Whether the value is set; an alert that closes clears it.
  fileprivate func isPresent<Item>() -> Binding<Bool> where Value == Item? {
    Binding<Bool>(get: { wrappedValue != nil }, set: { if !$0 { wrappedValue = nil } })
  }
}
