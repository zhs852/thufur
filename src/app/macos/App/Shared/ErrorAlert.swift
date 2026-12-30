import SwiftUI

extension View {
  func errorAlert(_ message: Binding<String?>) -> some View {
    alert(L10n.errorTitle.text, isPresented: message.isPresent()) {
      Button(L10n.ok.text) { message.wrappedValue = nil }
    } message: {
      Text(message.wrappedValue ?? "")
    }
  }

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
  fileprivate func isPresent<Item>() -> Binding<Bool> where Value == Item? {
    Binding<Bool>(get: { wrappedValue != nil }, set: { if !$0 { wrappedValue = nil } })
  }
}
