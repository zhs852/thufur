import AppKit
import SwiftUI

struct VMControls: View {
  @ObservedObject var model: AppModel
  let machine: Machine
  var menu = false
  var confirmation: Binding<Operation?>?
  @FocusedValue(\.vmConfirmation) private var focusedConfirmation

  private var canStop: Bool { machine.state.status.active && machine.state.status != .saving }
  private var canPause: Bool { [.running, .paused].contains(machine.state.status) }
  private var unavailable: Bool { model.unavailable(id: machine.id) }

  var body: some View {
    Group {
      if menu {
        startActions
        if canPause { pauseActions }
        if canPause && canStop { Divider() }
        if canStop { stopActions }
      } else {
        if canStop {
          Menu {
            stopActions
          } label: {
            Label(L10n.stop.text, systemImage: "stop.fill")
          }
          .menuIndicator(.hidden).accessibilityIdentifier("vm-stop-menu")
        }
        if canPause {
          Menu {
            pauseActions
          } label: {
            Label(
              machine.state.status == .paused ? L10n.resume.text : L10n.pause.text,
              systemImage: machine.state.status == .paused ? "play.fill" : "pause.fill")
          }.menuIndicator(.hidden).accessibilityIdentifier("vm-pause-menu")
            .disabled(unavailable)
        }
        startActions
      }
    }.saturation(machine.state.status == .paused && !menu ? 0 : 1)
  }

  private var stopActions: some View {
    Group {
      Button(L10n.shutDown.text, systemImage: "power") { model.perform(.stop, id: machine.id) }
        .disabled(unavailable || machine.state.status == .stopping)
      Button(L10n.forceStop.withEllipsis, systemImage: "stop.fill") { confirm(.forceStop) }
        .disabled(!model.canForceStop(id: machine.id))
      Divider()
      Button(L10n.resetVM.withEllipsis, systemImage: "arrow.clockwise") { confirm(.restart) }
        .disabled(unavailable || !canPause)
    }
  }

  private var pauseActions: some View {
    Group {
      if machine.state.status == .paused {
        Button(L10n.resume.text, systemImage: "play.fill") {
          model.perform(.resume, id: machine.id)
        }
      } else {
        Button(L10n.pause.text, systemImage: "pause.fill") { model.perform(.pause, id: machine.id) }
      }
      Button(L10n.saveState.text, systemImage: "square.and.arrow.down") {
        model.perform(.saveState, id: machine.id)
      }
    }.disabled(unavailable)
  }

  @ViewBuilder private var startActions: some View {
    switch machine.state.status {
    case .stopped:
      Button(L10n.start.text, systemImage: "play.fill") { model.perform(.start, id: machine.id) }
        .disabled(unavailable)
    case .saved:
      Button(L10n.restore.text, systemImage: "play.fill") {
        model.perform(.restore, id: machine.id)
      }.disabled(unavailable)
      Button(L10n.discardState.text, systemImage: "trash") { confirm(.discardState) }
        .disabled(unavailable)
    default: EmptyView()
    }
  }

  private func confirm(_ operation: Operation) {
    (confirmation ?? focusedConfirmation)?.wrappedValue = operation
  }
}

struct VMConfirmation: ViewModifier {
  @ObservedObject var model: AppModel
  let id: String?
  @Binding var operation: Operation?

  func body(content: Content) -> some View {
    content
      .focusedSceneValue(\.vmConfirmation, $operation)
      .onChange(of: operation) { _, asked in
        guard let asked else { return }
        operation = nil
        if let id { Self.confirm(asked, model: model, id: id) }
      }
  }

  private static func text(_ operation: Operation, name: String) -> (
    title: L10n, action: L10n, warning: L10n
  ) {
    switch operation {
    case .restart: return (.resetVMTitle(name), .resetVM, .forceStopWarning)
    case .discardState: return (.discardStateTitle(name), .discard, .discardStateWarning)
    default: return (.forceStopTitle(name), .forceStop, .forceStopWarning)
    }
  }

  /// Confirms an operation in an alert of its own, for a menu with no window
  /// in front to show it, as in seamless mode.
  @MainActor static func alert(model: AppModel, id: String) -> Binding<Operation?> {
    Binding(
      get: { nil },
      set: { operation in
        if let operation { confirm(operation, model: model, id: id) }
      })
  }

  @MainActor private static func confirm(_ operation: Operation, model: AppModel, id: String) {
    // The menu that asked finishes closing first.
    DispatchQueue.main.async {
      NSApp.activate(ignoringOtherApps: true)
      let text = text(operation, name: model.machine(id: id)?.config.name ?? "")
      let alert = NSAlert()
      alert.messageText = text.title.text
      alert.informativeText = text.warning.text
      alert.alertStyle = .warning
      alert.icon = NSImage(named: NSImage.cautionName)
      alert.addButton(withTitle: text.action.text).hasDestructiveAction = true
      alert.addButton(withTitle: L10n.cancel.text).keyEquivalent = "\u{1b}"
      if alert.runModal() == .alertFirstButtonReturn { model.perform(operation, id: id) }
    }
  }
}

private struct VMConfirmationKey: FocusedValueKey { typealias Value = Binding<Operation?> }

extension FocusedValues {
  var vmConfirmation: Binding<Operation?>? {
    get { self[VMConfirmationKey.self] }
    set { self[VMConfirmationKey.self] = newValue }
  }
}
