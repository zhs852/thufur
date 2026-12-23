import SwiftUI

/// A machine's snapshots, in a window of their own beside its console, as its logs are.
struct SnapshotsView: View {
  @ObservedObject var model: AppModel
  let id: String
  @State private var snapshots: [Snapshot] = []
  @State private var loaded = false
  @State private var selected: String?
  @State private var creating = false
  @State private var name = ""
  @State private var restoring: Snapshot?
  @State private var deleting: Snapshot?
  @State private var renaming: String?
  @State private var working = false
  @State private var error: String?

  private var machine: Machine? { model.machine(id: id) }
  private var status: VMStatus? { machine?.state.status }
  private var available: Bool { !working && !model.unavailable(id: id) }
  private var canCreate: Bool {
    available && [.stopped, .running, .paused, .saved].contains(status)
      && machine?.config.storage.media.contains { $0.hasPrefix("Disks/") } == true
  }

  var body: some View {
    VStack(spacing: 0) {
      list.frame(maxWidth: .infinity, maxHeight: .infinity)
      Divider()
      HStack {
        AddRemoveButtons(
          addHelp: .createSnapshot, canAdd: canCreate, removeHelp: .delete,
          canRemove: chosen != nil && available, add: create, remove: { deleting = chosen })
        Spacer()
        if working { ProgressView().controlSize(.small) }
        Button(L10n.restoreMenu.text) { if let chosen { restore(chosen) } }
          .disabled(chosen == nil || !available)
      }.padding(12)
    }
    .navigationTitle(L10n.snapshots.text)
    .navigationSubtitle(machine?.config.name ?? "")
    .destructiveAlert(
      $restoring, title: { .restoreSnapshotTitle($0.name) }, message: .restoreSnapshotWarning,
      action: .restore, perform: { perform(.restoreSnapshot, SnapshotRequest(snapshot: $0.id)) }
    )
    .alert(L10n.createSnapshot.text, isPresented: $creating) {
      TextField(L10n.name.text, text: $name)
      Button(L10n.create.text) {
        perform(.createSnapshot, SnapshotRequest(name: name))
      }.disabled(name.allSatisfy(\.isWhitespace))
      Button(L10n.cancel.text, role: .cancel) {}
    } message: {
      if status != .stopped { Text(L10n.snapshotOfRunning.text) }
    }
    .destructiveAlert(
      $deleting, title: { .deleteSnapshotTitle($0.name) }, message: .deleteSnapshotWarning,
      action: .delete, perform: { perform(.deleteSnapshot, SnapshotRequest(snapshot: $0.id)) }
    )
    .errorAlert($error)
    .background(WindowBehavior(excludeFromWindowMenu: true, stacksTitle: true))
    .task(id: status) { await load() }
    .onReceive(
      NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)
    ) { _ in Task { await load() } }
  }

  @ViewBuilder private var list: some View {
    if !loaded {
      ProgressView()
    } else if snapshots.isEmpty {
      ContentUnavailableView(L10n.noSnapshots.text, systemImage: "camera")
    } else {
      List(snapshots, selection: $selected) { snapshot in
        SnapshotRow(snapshot: snapshot, renaming: $renaming) { name in
          perform(.renameSnapshot, SnapshotRequest(snapshot: snapshot.id, name: name))
        }
      }
      .contextMenu(forSelectionType: String.self) { ids in
        if let snapshot = snapshots.first(where: { ids.contains($0.id) }) {
          Button(L10n.restoreMenu.text) { restore(snapshot) }.disabled(!available)
          Button(L10n.rename.text) { renaming = snapshot.id }.disabled(!available)
          Divider()
          Button(L10n.deleteSnapshotMenu.text) { deleting = snapshot }.disabled(!available)
        }
      }
      .onDeleteCommand { if available { deleting = chosen } }
      .accessibilityIdentifier("snapshots")
    }
  }

  private var chosen: Snapshot? { snapshots.first { $0.id == selected } }

  private func load() async {
    defer { loaded = true }
    do {
      snapshots = try await model.snapshots(id: id)
    } catch { self.error = error.localizedDescription }
  }

  private func perform(_ operation: Operation, _ fields: SnapshotRequest) {
    working = true
    Task {
      defer { working = false }
      do {
        try await model.changeSnapshots(operation, id: id, fields)
      } catch { self.error = error.localizedDescription }
      await load()
    }
  }

  private func create() {
    if status == .saved {
      error = L10n.snapshotNeedsNoState.text
    } else {
      name = L10n.snapshotName(snapshots.count + 1).text
      creating = true
    }
  }

  private func restore(_ snapshot: Snapshot) {
    switch status {
    case .stopped: restoring = snapshot
    case .saved: error = L10n.snapshotNeedsNoState.text
    default: error = L10n.snapshotNeedsShutDown.text
    }
  }
}

private struct SnapshotRow: View {
  let snapshot: Snapshot
  @Binding var renaming: String?
  let rename: (String) -> Void
  @State private var name = ""
  @State private var image: CGImage?
  @FocusState private var focused: Bool

  var body: some View {
    HStack(spacing: 12) {
      picture
        .frame(width: 80, height: 50)
        .background(.quaternary)
        .clipShape(.rect(cornerRadius: 5))
      VStack(alignment: .leading, spacing: 3) {
        if renaming == snapshot.id {
          TextField(L10n.name.text, text: $name)
            .focused($focused)
            .onAppear {
              name = snapshot.name
              focused = true
            }
            .onSubmit(finish)
            .onExitCommand { renaming = nil }
            .onChange(of: focused) { _, focused in if !focused { finish() } }
        } else {
          Text(snapshot.name).lineLimit(1).truncationMode(.middle).help(snapshot.name)
        }
        Text(snapshot.date.formatted(date: .abbreviated, time: .shortened))
          .font(.caption).foregroundStyle(.secondary)
      }
      Spacer(minLength: 0)
    }
    .padding(.vertical, 4)
    .task(id: snapshot.preview) {
      image = snapshot.preview.flatMap { PreviewImage.load(from: URL(fileURLWithPath: $0))?.image }
    }
    .accessibilityElement(children: renaming == snapshot.id ? .contain : .combine)
  }

  @ViewBuilder private var picture: some View {
    if let image {
      Image(decorative: image, scale: 1).resizable().aspectRatio(contentMode: .fill)
    } else {
      Image(systemName: "power").foregroundStyle(.secondary)
        .accessibilityLabel(L10n.stopped.text)
    }
  }

  /// Ends the edit, once: Return also takes the focus away.
  private func finish() {
    guard renaming == snapshot.id else { return }
    renaming = nil
    let name = name.trimmingCharacters(in: .whitespacesAndNewlines)
    if !name.isEmpty, name != snapshot.name { rename(name) }
  }
}
