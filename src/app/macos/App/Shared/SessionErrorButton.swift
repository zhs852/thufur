import SwiftUI

struct SessionErrorButton: View {
  let message: String
  var retry: (() -> Void)? = nil
  @State private var showing = false
  @MainActor private static var shown: Set<String> = []
  var body: some View {
    Button {
      showing.toggle()
    } label: {
      Label(L10n.errorTitle.text, systemImage: "exclamationmark.triangle")
    }
    .help(L10n.errorTitle.text)
    .accessibilityIdentifier("session-error")
    .popover(isPresented: $showing, arrowEdge: .bottom) {
      PopoverPanel(width: 380) {
        Text(message).textSelection(.enabled)
        if let retry {
          Button(L10n.tryAgain.text) {
            showing = false
            retry()
          }
          .frame(maxWidth: .infinity, alignment: .trailing)
        }
      }
    }
    .onAppear { open(message) }
    .onChange(of: message) { _, message in open(message) }
  }

  private func open(_ message: String) {
    guard Self.shown.insert(message).inserted else { return }
    // After the toolbar has placed the button the popover points to.
    DispatchQueue.main.async { showing = true }
  }
}
