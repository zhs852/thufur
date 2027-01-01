import AppKit
import SwiftUI

struct StorageEditor: View {
  @ObservedObject var model: AppModel
  @Binding var storage: StorageEdit
  @Binding var error: String?
  let id: String?
  let creating: Bool
  let diskRange: ClosedRange<Int>
  let diskLimit: Int
  let floppies: Bool
  @State private var sizing: Sizing?
  @State private var removing: Set<StorageDevice> = []

  enum Sizing: Identifiable {
    case newDisk
    case disk(String)
    var id: String {
      switch self {
      case .newDisk: "new"
      case .disk(let entry): "disk \(entry)"
      }
    }
  }

  private var selectedImage: EditorImage? {
    guard storage.selection.count == 1 else { return nil }
    return storage.images.first { storage.selection.contains($0.device) }
  }
  private var canEdit: Bool {
    selectedImage.map { $0.device.isDisk && $0.mode != .import } == true
  }

  /// The form handles scrolling, so the table must fit all rows.
  private var listHeight: CGFloat {
    CGFloat(28 + 24 * max(storage.images.count, 3))
  }

  var body: some View {
    Section {
      VStack(spacing: 0) {
        Table(of: EditorImage.self, selection: $storage.selection) {
          TableColumn("") { row in
            Image(systemName: row.device.symbol).foregroundStyle(.secondary)
          }
          .width(20)
          TableColumn(L10n.name.text) { row in
            Text(row.device.name).lineLimit(1).truncationMode(.middle)
              .help(row.device.externalImage ?? row.device.name)
          }
          TableColumn(L10n.typeLabel.text) { row in
            Text(row.device.title).foregroundStyle(.secondary)
          }
          .width(90)
        } rows: {
          ForEach(storage.images) { row in TableRow(row).draggable(row.device.entry) }
            .dropDestination(for: String.self) { index, entries in
              storage.move(entries, to: index)
            }
        }
        .tableStyle(.inset)
        .onDeleteCommand(perform: remove)
        .scrollDisabled(true)
        .frame(height: listHeight)
        .accessibilityIdentifier("storage-list")
        Divider()
        HStack(spacing: 12) {
          ControlGroup {
            Menu {
              Button(L10n.newDiskMenu.text) { sizing = .newDisk }
                .disabled(storage.disks.count >= diskLimit)
              Button(L10n.importAction.withEllipsis, action: importMedia)
            } label: {
              Image(systemName: "plus")
            }
            .menuIndicator(.hidden).help(L10n.add.text)
            Button(action: remove) { Image(systemName: "minus") }
              .help(L10n.remove.text)
              .disabled(storage.selection.isEmpty)
          }.controlSize(.small)
          Spacer()
          Button(L10n.edit.withEllipsis) {
            if case .disk(let entry) = selectedImage?.device { sizing = .disk(entry) }
          }
          .controlSize(.small)
          .disabled(!canEdit)
        }.padding(8)
      }
    } footer: {
      Text(L10n.bootOrderHint.text)
    }
    .sheet(item: $sizing) { sizing in sizeSheet(sizing) }
    .alert(
      removing.count == 1
        ? L10n.removeStorageTitle(removing.first?.name ?? "").text
        : L10n.removeStorageItemsTitle(removing.count).text,
      isPresented: Binding(get: { !removing.isEmpty }, set: { if !$0 { removing = [] } })
    ) {
      Button(L10n.cancel.text, role: .cancel) { removing = [] }
      Button(L10n.remove.text, role: .destructive) {
        storage.remove(removing)
        removing = []
      }
    } message: {
      Text(
        removing.count == 1 ? L10n.removeStorageMessage.text : L10n.removeStorageItemsMessage.text)
    }
  }

  private func sizeSheet(_ sizing: Sizing) -> some View {
    let image = storage.images.first {
      if case .disk(let entry) = sizing { $0.device == .disk(entry) } else { false }
    }
    let existing: String? =
      switch sizing {
      case .disk(let entry) where image?.mode == .keep || image?.mode == .resize: entry
      default: nil
      }
    return DiskEditor(
      model: model, id: existing.flatMap { _ in id }, disk: existing, size: image?.size,
      range: diskRange
    ) { size in
      switch sizing {
      case .newDisk:
        storage.addDisk(file: nil, size: size)
      case .disk(let entry):
        guard let index = storage.images.firstIndex(where: { $0.device == .disk(entry) })
        else { return }
        storage.images[index].size = size
        if storage.images[index].mode == .keep { storage.images[index].mode = .resize }
      }
    }
  }

  private func remove() {
    let selection = storage.selection
    let saved = storage.images.contains { image in
      selection.contains(image.device) && storage.saved.contains(image.device.entry)
        && image.file == nil
        && ![.new, .import].contains(image.mode)
    }
    if saved {
      removing = selection
    } else {
      storage.remove(selection)
    }
  }

  private func importMedia() {
    let panel = NSOpenPanel()
    panel.title = L10n.importAction.text
    panel.canChooseDirectories = false
    panel.canChooseFiles = true
    panel.allowsMultipleSelection = true
    panel.allowedContentTypes = MediaTypes.disk + MediaTypes.optical + MediaTypes.floppy
    panel.allowsOtherFileTypes = true
    // Capture the sheet parent before the panel becomes the key window.
    let window = NSApp.keyWindow
    guard panel.runModal() == .OK else { return }
    let urls = panel.urls
    Task {
      do {
        let files = urls.map { SelectedFile(url: $0) }
        let selection = try await model.selectMedia(
          files, images: storage.opticalImages.map(\.device.entry),
          floppies: storage.floppyImages.map(\.device.name))
        var disks = selection.disks
        var chosen: [MediaSelection.Image] = []
        for candidate in selection.floppies {
          guard floppies else {
            disks.append(candidate.index)
            continue
          }
          switch await askFloppy(name: files[candidate.index].url.lastPathComponent, in: window) {
          case .alertFirstButtonReturn: chosen.append(candidate)
          case .alertSecondButtonReturn: disks.append(candidate.index)
          default: break
          }
        }
        error =
          storage.add(
            files, disks: disks.sorted(), images: selection.images, floppies: chosen,
            limit: diskLimit) ? nil : L10n.diskLimit(diskLimit).text
      } catch { self.error = error.localizedDescription }
    }
  }

  private func askFloppy(name: String, in window: NSWindow?) async -> NSApplication.ModalResponse {
    let alert = NSAlert()
    alert.messageText = L10n.importFloppyTitle(name).text
    alert.informativeText = L10n.importFloppyMessage.text
    alert.addButton(withTitle: L10n.floppyDisk.text)
    alert.addButton(withTitle: L10n.disk.text)
    alert.addButton(withTitle: L10n.cancel.text).keyEquivalent = "\u{1b}"
    guard let window else { return alert.runModal() }
    return await alert.beginSheetModal(for: window)
  }
}
