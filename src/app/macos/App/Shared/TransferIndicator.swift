import SwiftUI

struct TransferIndicator: View {
  let progress: TransferProgress?
  var body: some View {
    ProgressView(value: progress?.fraction)
      .progressViewStyle(.linear)
      .controlSize(.small)
      .frame(width: 140)
  }
}

/// What covers a machine's preview while its package is copied or moved, with the way to stop
/// it. A copy the volume clones is over before the card would show.
struct TransferNotice: View {
  @ObservedObject var model: AppModel
  let id: String
  @State private var shown = false

  var body: some View {
    if let activity = model.transferActivity(id: id) {
      VStack(spacing: 12) {
        Text(activity)
        TransferIndicator(progress: model.transfers[id])
        Button(L10n.cancel.text) { model.cancelTransfer(id: id) }
          .disabled(!model.canCancelTransfer(id: id))
      }
      .padding(24)
      .glassBackground(in: .rect(cornerRadius: 16))
      .opacity(shown ? 1 : 0)
      .task {
        try? await Task.sleep(for: .milliseconds(300))
        shown = true
      }
      .onDisappear { shown = false }
      .accessibilityIdentifier("transfer-progress")
    }
  }
}
