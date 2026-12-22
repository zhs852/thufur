import AppKit
import SwiftUI

struct VMOverview: View {
  @ObservedObject var model: AppModel
  @ObservedObject var previews: MachinePreviews
  let machine: Machine

  var body: some View {
    let grayscale =
      [.paused, .saved].contains(machine.state.status)
      || (machine.state.status == .starting && previews[machine.id] != nil)
    GeometryReader { geometry in
      ScrollView {
        VStack(spacing: 0) {
          ZStack {
            Color(nsColor: .controlBackgroundColor)
            if let preview = previews[machine.id] {
              VMPreview(image: preview.image)
                .transition(.identity)
                .allowsHitTesting(false)
            } else {
              VMPlaceholder(machine: machine)
                .transition(.identity)
            }
          }
          .saturation(grayscale ? 0 : 1)
          .animation(.default, value: grayscale)
          .frame(height: max(220, min(420, geometry.size.height * 0.55)))
          .overlay { TransferNotice(model: model, id: machine.id) }
          .background(PreviewVisibility(model: model))
          Divider()
          Form {
            if machine.obstacle != nil {
              Section {
                Label {
                  Text(L10n.noVirtualization.text)
                } icon: {
                  Image(systemName: "exclamationmark.triangle.fill")
                    .symbolRenderingMode(.multicolor)
                }
              }
            }
            guest
            Section(L10n.hardware.text) {
              LabeledContent {
                value(machine.config.guest.kind.name)
              } label: {
                Label(L10n.operatingSystem.text, systemImage: "gearshape")
              }
              LabeledContent {
                value(
                  L10n.cpuValue(
                    machine.config.hardware.cpus.formatted(),
                    machine.config.hardware.architecture.name
                  ).text)
              } label: {
                Label(L10n.cpu.text, systemImage: "cpu")
              }
              LabeledContent {
                value(
                  VMFormat.memory(machine.config.hardware.memory)
                )
              } label: {
                Label(L10n.memory.text, systemImage: "memorychip")
              }
              if machine.config.network.enabled {
                LabeledContent {
                  value(machine.config.network.mode.name.text)
                } label: {
                  Label(L10n.network.text, systemImage: "network")
                }
              }
            }
            Section(L10n.storage.text) {
              if machine.linked {
                LabeledContent {
                  value(
                    FileManager.default.displayName(
                      atPath: URL(fileURLWithPath: machine.path).deletingLastPathComponent().path))
                } label: {
                  Label(L10n.location.text, systemImage: "folder")
                }
                .help(machine.path)
              }
              ForEach(machine.config.storage.media, id: \.self) { entry in
                let device = StorageDevice(entry: entry)
                LabeledContent {
                  value(device.name)
                } label: {
                  Label(device.title, systemImage: device.symbol)
                }
              }
            }
            if !machine.state.usb.isEmpty {
              Section(L10n.usbDevices.text) {
                ForEach(machine.state.usb) { device in
                  Label(device.name, systemImage: "cable.connector")
                }
              }
            }
            if !machine.state.ports.isEmpty {
              Section(L10n.ports.text) {
                ForEach(machine.state.ports.indices, id: \.self) { index in
                  let port = machine.state.ports[index]
                  LabeledContent {
                    value(L10n.guestPortValue(String(port.guestPort)).text)
                  } label: {
                    Text(
                      verbatim:
                        "\(port.protocol.rawValue.uppercased()) 127.0.0.1:\(String(port.hostPort))"
                    )
                  }
                }
              }
            }
          }.formStyle(.grouped).padding(16)
        }
      }.accessibilityIdentifier("machine-overview")
    }
  }
  /// What the guest says of itself while it runs: Thufur Tools first, as
  /// they serve the machine whenever they run, then VMware Tools. The tools
  /// row reads as each set names itself, untranslated, as the system and
  /// host name do.
  @ViewBuilder private var guest: some View {
    let thufur = machine.state.tools
    let vmware = machine.state.vmwareTools
    if thufur != nil || vmware != nil {
      Section(L10n.session.text) {
        row(thufur?.system ?? vmware?.system, L10n.operatingSystem.text, "desktopcomputer")
        row(thufur?.hostName ?? vmware?.hostName, L10n.hostName.text, "tag")
        row(machine.state.guestAddress, L10n.ipAddress.text, "network")
        row(
          thufur.map { "Thufur Tools \($0.version)" } ?? vmware?.description,
          L10n.tools.text, "wrench.and.screwdriver")
      }
    }
  }
  @ViewBuilder private func row(_ text: String?, _ title: String, _ image: String) -> some View {
    if let text {
      LabeledContent {
        value(text)
      } label: {
        Label(title, systemImage: image)
      }
    }
  }
  private func value(_ text: String) -> some View {
    Text(text).lineLimit(1).truncationMode(.tail)
  }
}
