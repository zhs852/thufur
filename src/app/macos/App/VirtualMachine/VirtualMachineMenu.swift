import AppKit
import SwiftUI

/// What can be done with a machine: the main menu's Virtual Machine menu, and
/// the seamless launcher's More menu.
struct VirtualMachineMenu: View {
  @ObservedObject var model: AppModel
  let id: String
  /// Where the Power menu's confirmations show.
  let confirmation: Binding<Operation?>
  @Environment(\.openWindow) private var openWindow
  var body: some View {
    if let machine = model.machine(id: id) {
      let insertTools = model.insertGuestTools(machine)
      let update = machine.toolsNeedUpdate ? insertTools : nil
      if model.seamlessIDs.contains(id) {
        Button(L10n.exitSeamlessMode.text) { model.setSeamless(false, id: id) }
          .keyboardShortcut("c", modifiers: [.command, .control])
      } else if model.canBeSeamless(machine) {
        Button(L10n.enterSeamlessMode.text) { model.setSeamless(true, id: id) }
          .keyboardShortcut("c", modifiers: [.command, .control])
      }
      if let update { Button(L10n.updateGuestTools.text, action: update) }
      if model.seamlessIDs.contains(id) || model.canBeSeamless(machine) || update != nil {
        Divider()
      }
      if machine.state.canControlVES {
        Menu(L10n.buttons.text) {
          VESButtons(
            model: model, id: id,
            buttons: VESButton.primary(for: machine.config.guest.blackberryDevice))
          Divider()
          VESButtons(
            model: model, id: id,
            buttons: VESButton.secondary(for: machine.config.guest.blackberryDevice))
        }
        Divider()
      }
      DiskMenu(model: model, machine: machine)
      USBMenu(model: model, accessories: model.usb, machine: machine)
      Divider()
      Menu(L10n.power.text) {
        VMControls(model: model, machine: machine, menu: true, confirmation: confirmation)
      }
      Divider()
      Button(L10n.snapshots.text) { openWindow(id: "snapshots", value: id) }
      if machine.state.tools == nil, let insertTools {
        Button(L10n.installGuestTools.text) { Self.install(insertTools) }
      }
    }
  }

  /// Inserts Thufur Tools once the user, told which systems they work in, continues.
  private static func install(_ insert: @escaping () -> Void) {
    // The menu that asked finishes closing first.
    DispatchQueue.main.async {
      let alert = NSAlert()
      alert.messageText = L10n.toolsSystemsTitle.text
      alert.informativeText = L10n.toolsSystemsMessage.text
      alert.addButton(withTitle: L10n.continueAction.text)
      alert.addButton(withTitle: L10n.cancel.text).keyEquivalent = "\u{1b}"
      let answered = { (response: NSApplication.ModalResponse) in
        if response == .alertFirstButtonReturn { insert() }
      }
      if let window = NSApp.keyWindow {
        alert.beginSheetModal(for: window, completionHandler: answered)
      } else {
        answered(alert.runModal())
      }
    }
  }
}
