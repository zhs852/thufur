import AppKit
import SwiftUI
import UniformTypeIdentifiers

struct DiskMenu: View {
  @ObservedObject var model: AppModel
  let machine: Machine
  @Environment(\.openWindow) private var openWindow
  private var canChangeMedia: Bool {
    [.running, .paused].contains(machine.state.status) && !machine.state.vesReady
      && !model.unavailable(id: machine.id)
  }
  private var canEditSharing: Bool {
    [.running, .paused, .stopped].contains(machine.state.status) && !machine.state.vesReady
      && !model.unavailable(id: machine.id)
  }

  var body: some View {
    Menu {
      if let inventory = model.peripherals[machine.id] {
        let disks = inventory.disks
        ForEach(disks.filter { !$0.removable }) { disk in
          Button(disk.name, systemImage: "internaldrive") {}.disabled(true)
        }
        if disks.contains(where: { !$0.removable }) && disks.contains(where: \.removable) {
          Divider()
        }
        ForEach(disks.filter(\.removable)) { disk in
          let floppy = disk.device == "floppy"
          Menu(
            floppy ? L10n.floppyDrive.text : L10n.opticalDrive.text,
            systemImage: floppy ? "externaldrive" : "opticaldisc"
          ) {
            let images = floppy ? inventory.floppies : inventory.images
            ForEach(images, id: \.self) { image in
              Toggle(
                URL(fileURLWithPath: image).lastPathComponent,
                isOn: Binding(
                  get: { disk.image == image },
                  set: { change(disk, image: $0 ? image : nil) })
              ).disabled(!canChangeMedia)
            }
            if !images.isEmpty { Divider() }
            Button((floppy ? L10n.insertFloppy : L10n.insertImage).withEllipsis) {
              insert(disk, floppy: floppy)
            }
            .disabled(!canChangeMedia)
          }
        }
        if !disks.isEmpty { Divider() }
      }
      if model.supportsGuestTools(machine.config) {
        Menu(L10n.fileSharing.text, systemImage: "folder") {
          Toggle(
            L10n.enable.text,
            isOn: Binding(
              get: { machine.config.sharing.enabled },
              set: { enabled in
                if enabled, model.toolsLackFileSharing(machine) { return }
                var config = machine.config.sharing
                config.enabled = enabled
                Task {
                  do { try await model.setSharing(config, id: machine.id) } catch {
                    model.controlErrors[machine.id] = error.localizedDescription
                  }
                }
              }))
          Button(L10n.edit.withEllipsis) {
            if !model.toolsLackFileSharing(machine) {
              openWindow(id: "file-sharing", value: machine.id)
            }
          }
        }.disabled(!canEditSharing)
      }
    } label: {
      Label(L10n.disks.text, systemImage: "externaldrive")
    }.menuIndicator(.hidden).help(L10n.disks.text)
  }

  private func change(_ disk: DiskDevice, image: String?, file: SelectedFile? = nil) {
    model.perform(
      .changeMedia, id: machine.id,
      fields: ChangeMediaRequest(device: disk.device, image: image), file: file)
  }

  private func insert(_ disk: DiskDevice, floppy: Bool) {
    let panel = NSOpenPanel()
    panel.title = floppy ? L10n.insertFloppy.text : L10n.insertImage.text
    panel.canChooseDirectories = false
    panel.allowsMultipleSelection = false
    panel.allowedContentTypes = floppy ? MediaTypes.floppy : MediaTypes.optical
    panel.allowsOtherFileTypes = floppy
    guard panel.runModal() == .OK, let url = panel.url else { return }
    let file = SelectedFile(url: url)
    change(disk, image: file.url.path, file: file)
  }
}
