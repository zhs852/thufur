import AppKit
import SwiftUI

struct FileSharingSettings: View {
  @Binding var config: SharingConfig
  @Binding var files: [SelectedFile]
  @State private var selected: String?

  var body: some View {
    VStack(spacing: 0) {
      Table($config.entries, selection: $selected) {
        TableColumn(L10n.name.text) { $entry in
          HStack {
            Image(nsImage: NSWorkspace.shared.icon(forFile: entry.path))
              .resizable().frame(width: 16, height: 16)
            Text(entry.name).lineLimit(1).truncationMode(.middle)
          }.opacity(entry.isAvailable ? 1 : 0.5).help(entry.path)
        }
        TableColumn(L10n.writable.text) { $entry in
          Toggle(L10n.writable.text, isOn: $entry.writable).toggleStyle(.checkbox).labelsHidden()
            .disabled(!entry.isAvailable)
        }.width(70)
      }.tableStyle(.inset)
      Divider()
      HStack {
        AddRemoveButtons(canRemove: selected != nil, add: add) {
          config.entries.removeAll { $0.id == selected }
          selected = nil
        }
        Spacer()
      }.padding(12)
    }
  }
  private func add() {
    let panel = NSOpenPanel()
    panel.title = L10n.add.text
    panel.canChooseFiles = true
    panel.canChooseDirectories = true
    panel.allowsMultipleSelection = true
    guard panel.runModal() == .OK else { return }
    let chosen = panel.urls.map(SelectedFile.init(url:))
    for file in chosen {
      files.removeAll { $0.path == file.path }
      files.append(file)
    }
    config.add(chosen.map(\.path))
    selected = chosen.last?.path
  }
}

private struct FileSharingContent: View {
  @Binding var config: SharingConfig
  @Binding var files: [SelectedFile]
  let name: String
  var editable = true
  var saving = false
  var changed = true
  let cancel: () -> Void
  let save: () -> Void

  var body: some View {
    VStack(spacing: 0) {
      FileSharingSettings(config: $config, files: $files).disabled(!editable)
      Divider()
      HStack {
        Button(L10n.cancel.text, action: cancel)
          .keyboardShortcut(.cancelAction).disabled(saving)
        Spacer()
        if saving { ProgressView().controlSize(.small) }
        Button(L10n.save.text, action: save).keyboardShortcut(.defaultAction)
          .disabled(!editable || !changed)
      }.padding(12)
    }
    .navigationTitle(L10n.fileSharing.text)
    .navigationSubtitle(name)
    .background(WindowBehavior(excludeFromWindowMenu: true, stacksTitle: true))
  }
}

struct FileSharingEditor: View {
  @ObservedObject var model: AppModel
  let id: String
  @Environment(\.dismissWindow) private var dismissWindow
  @State private var config: SharingConfig
  @State private var files: [SelectedFile] = []
  @State private var saving = false
  @State private var error: String?

  init(model: AppModel, machine: Machine) {
    self.model = model
    id = machine.id
    _config = State(initialValue: machine.config.sharing)
  }

  private var machine: Machine? { model.machine(id: id) }
  private var editable: Bool {
    guard let machine else { return false }
    return [.running, .paused, .stopped].contains(machine.state.status)
      && !model.unavailable(id: id) && !saving
  }
  var body: some View {
    FileSharingContent(
      config: $config, files: $files,
      name: machine?.config.name ?? "",
      editable: editable, saving: saving,
      changed: config != machine?.config.sharing || !files.isEmpty,
      cancel: { dismissWindow(id: "file-sharing", value: id) }, save: save
    )
    .errorAlert($error)
  }
  private func save() {
    saving = true
    Task {
      defer { saving = false }
      do {
        try await model.setSharing(config, id: id, files: files)
        dismissWindow(id: "file-sharing", value: id)
      } catch { self.error = error.localizedDescription }
    }
  }
}

struct FileSharingDraft {
  let id: String
  let name: String
  let config: Binding<SharingConfig>
  let files: Binding<[SelectedFile]>
}

struct FileSharingDraftEditor: View {
  let draft: FileSharingDraft
  @Environment(\.dismissWindow) private var dismissWindow
  @State private var config: SharingConfig
  @State private var files: [SelectedFile]

  init(draft: FileSharingDraft) {
    self.draft = draft
    _config = State(initialValue: draft.config.wrappedValue)
    _files = State(initialValue: draft.files.wrappedValue)
  }
  var body: some View {
    FileSharingContent(
      config: $config, files: $files, name: draft.name,
      cancel: { dismissWindow(id: "file-sharing", value: draft.id) },
      save: {
        draft.config.wrappedValue = config
        draft.files.wrappedValue = files
        dismissWindow(id: "file-sharing", value: draft.id)
      })
  }
}
