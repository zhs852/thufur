import AppKit
import SwiftUI

struct CreationChooser: View {
  @ObservedObject var model: AppModel
  @Environment(\.dismiss) private var dismiss
  @State private var window = WindowAnchor()
  @State private var next: LibrarySheet?
  @State private var inspecting: Task<Void, Never>?
  @State private var error: String?

  private static let windowsArm = URL(
    string: "https://www.microsoft.com/software-download/windows11arm64")!

  var body: some View {
    VStack(alignment: .leading, spacing: 0) {
      Text(L10n.createVirtualMachine.text).font(.title2.bold())
        .padding(.horizontal, 24).padding(.top, 20)
      Form {
        Section {
          choice(L10n.quickSetup, L10n.quickSetupDescription, symbol: "sparkles") {
            chooseImage()
          }
          .keyboardShortcut(.defaultAction)
          choice(
            L10n.customSetup, L10n.customSetupDescription, symbol: "slider.horizontal.3"
          ) {
            guard let preset = model.presets[.windows], let config = preset.config else { return }
            next = .editor(MachineDraft(config: config, creating: true, preset: preset))
          }
        }
      }
      .formStyle(.grouped)
      .scrollDisabled(true)
      .disabled(inspecting != nil)
      Divider()
      HStack {
        Spacer()
        if inspecting != nil { ProgressView().controlSize(.small) }
        Button(L10n.cancel.text) { dismiss() }.keyboardShortcut(.cancelAction)
      }.padding(20)
    }
    // As wide as Quick Setup's sheet, which comes over this one.
    .frame(width: 560, height: 270)
    .background(WindowReader(anchor: window))
    .errorAlert($error)
    .sheet(item: $next) { LibrarySheetView(model: model, sheet: $0) }
  }

  private func choice(
    _ title: L10n, _ description: L10n, symbol: String, action: @escaping () -> Void
  ) -> some View {
    Button(action: action) {
      HStack(spacing: 12) {
        Image(systemName: symbol).font(.title).foregroundStyle(.tint).frame(width: 36)
        VStack(alignment: .leading, spacing: 2) {
          Text(title.text).font(.headline)
          Text(description.text).foregroundStyle(.secondary)
        }
        Spacer()
        Image(systemName: "chevron.right").foregroundStyle(.tertiary)
      }
      .padding(.vertical, 6)
      .contentShape(Rectangle())
    }
    .buttonStyle(.plain)
  }

  private func chooseImage() {
    guard let sheet = window.window, inspecting == nil else { return }
    let panel = NSOpenPanel()
    panel.canChooseDirectories = false
    panel.allowedContentTypes = MediaTypes.optical + MediaTypes.disk
    panel.allowsOtherFileTypes = true
    let link = NSHostingView(
      rootView: Link(L10n.downloadWindowsArm.text, destination: Self.windowsArm).padding(12))
    link.frame.size = link.fittingSize
    panel.accessoryView = link
    panel.isAccessoryViewDisclosed = true
    panel.beginSheetModal(for: sheet) { response in
      guard response == .OK, let url = panel.url else { return }
      inspecting = Task {
        defer { inspecting = nil }
        do {
          next = .quickSetup(try await model.inspectImage(url))
        } catch {
          self.error = error.localizedDescription
        }
      }
    }
  }
}

private final class WindowAnchor {
  weak var window: NSWindow?
}

private struct WindowReader: NSViewRepresentable {
  let anchor: WindowAnchor
  func makeNSView(context: Context) -> NSView { Reader(anchor: anchor) }
  func updateNSView(_ view: NSView, context: Context) {}

  private final class Reader: NSView {
    let anchor: WindowAnchor
    init(anchor: WindowAnchor) {
      self.anchor = anchor
      super.init(frame: .zero)
    }
    required init?(coder: NSCoder) { nil }
    override func viewDidMoveToWindow() { anchor.window = window }
  }
}
