import AppKit
import SwiftUI

struct USBMenu: View {
  @ObservedObject var model: AppModel
  @ObservedObject var accessories: USBAccessories
  let machine: Machine
  private var canChange: Bool {
    [.running, .paused].contains(machine.state.status) && !model.unavailable(id: machine.id)
  }

  var body: some View {
    Menu(L10n.usbDevices.text, systemImage: "cable.connector") {
      if !USBAccessories.available {
        Text(L10n.usbDevicesNeedMacOS27.text)
      } else if !Entitlements.usbAccessories {
        Text(L10n.usbDevicesNotPermitted.text)
      } else if let failure = accessories.failure {
        Text(failure)
      } else {
        ForEach(accessories.accessories) { accessory in
          let holder = accessories.machine(holding: accessory.id)?.id
          Toggle(
            accessory.name,
            isOn: Binding(
              get: { holder == machine.id },
              set: { on in
                if on {
                  accessories.attach(accessory, to: machine.id)
                } else {
                  accessories.detach(accessory.id, from: machine.id)
                }
              })
          ).disabled(!canChange || holder.map { $0 != machine.id } == true)
          if let problem = accessories.problems[accessory.id] {
            Text(problem)
          }
        }
        // A device the machine still holds after the Mac took it back.
        let listed = Set(accessories.accessories.map(\.id))
        ForEach(machine.state.usb.filter { !listed.contains($0.id) }) { device in
          Toggle(
            device.name,
            isOn: Binding(
              get: { true },
              set: { _ in accessories.detach(device.id, from: machine.id) })
          ).disabled(!canChange)
        }
        if !accessories.accessories.isEmpty || !machine.state.usb.isEmpty {
          Divider()
        }
        Button(L10n.connectUSBDevice.text, action: explainConnecting)
      }
    }
  }

  /// Explains how to grant USB devices via the system menu bar, which apps cannot open programmatically.
  private func explainConnecting() {
    // The menu that asked finishes closing first.
    DispatchQueue.main.async {
      NSApp.activate(ignoringOtherApps: true)
      let alert = NSAlert()
      alert.messageText = L10n.connectUSBDeviceTitle.text
      alert.informativeText = L10n.connectUSBDeviceHint.text
      alert.icon = NSImage(
        systemSymbolName: "cable.connector", accessibilityDescription: nil)?
        .withSymbolConfiguration(.init(pointSize: 48, weight: .regular))
      alert.addButton(withTitle: L10n.ok.text)
      alert.runModal()
    }
  }
}
