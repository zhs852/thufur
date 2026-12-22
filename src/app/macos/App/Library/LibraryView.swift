import AppKit
import SwiftUI

struct LibraryView: View {
  @ObservedObject var model: AppModel
  @Environment(\.openWindow) private var openWindow
  @State private var search = ""
  @State private var deleting: Machine?
  @State private var confirmation: Operation?

  var body: some View {
    library
      .modifier(VMConfirmation(model: model, id: model.selectedID, operation: $confirmation))
      .background(WindowBehavior(sidebarItem: "create", excludeFromWindowMenu: true))
      .onAppear {
        model.openDisplay = { openWindow(id: "display", value: $0) }
      }
      .sheet(item: $model.sheet) { LibrarySheetView(model: model, sheet: $0) }
      .errorAlert($model.error)
      .alert(
        L10n.packageConflictTitle(
          model.packageConflict?.deletingPathExtension().lastPathComponent ?? ""
        ).text,
        isPresented: Binding(
          get: { model.packageConflict != nil }, set: { if !$0 { model.packageConflict = nil } })
      ) {
        Button(L10n.cancel.text, role: .cancel) { model.packageConflict = nil }
        Button(L10n.keepBoth.text) { resolveConflict(.copy) }
        Button(L10n.replace.text) { resolveConflict(.replace) }
      } message: {
        Text(L10n.packageConflictMessage.text)
      }
      .alert(
        L10n.deleteTitle(deleting?.config.name ?? "").text,
        isPresented: Binding(get: { deleting != nil }, set: { if !$0 { deleting = nil } })
      ) {
        Button(L10n.cancel.text, role: .cancel) { deleting = nil }
        Button(L10n.deleteAction.text, role: .destructive) {
          if let deleting { model.perform(.delete, id: deleting.id) }
          deleting = nil
        }
      } message: {
        Text(L10n.deleteWarning.text)
      }
  }

  private var library: some View {
    NavigationSplitView {
      List(selection: $model.selectedID) {
        ForEach(
          model.libraryItems.filter {
            search.isEmpty || $0.name.localizedStandardContains(search)
          }
        ) { item in
          HStack(spacing: 10) {
            Image(systemName: item.machine?.config.guest.kind.symbol ?? "desktopcomputer").font(
              .title3
            )
            .frame(
              width: 24, alignment: .center)
            VStack(alignment: .leading, spacing: 3) {
              Text(item.name).lineLimit(1)
              Text(item.machine?.config.guest.kind.name ?? L10n.unavailable.text)
                .font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
            Group {
              if model.transferActivity(id: item.id) != nil,
                let progress = model.transfers[item.id], progress.total > 0
              {
                ProgressView(value: progress.fraction).progressViewStyle(.circular)
                  .controlSize(.small)
              } else if let light = statusLight(for: item) {
                Circle().fill(light.color).frame(width: 7, height: 7)
                  .help(light.label)
                  .accessibilityLabel(light.label)
                  .accessibilityIdentifier(light.identifier)
              }
            }.frame(width: 14).padding(.trailing, 4)
          }
          .tag(item.id)
        }
        .onMove(perform: model.moveMachines)
        .moveDisabled(!search.isEmpty)
      }
      .searchable(text: $search, placement: .sidebar)
      .contextMenu(forSelectionType: String.self) { ids in
        if let id = ids.first, let machine = model.machine(id: id) {
          Button(L10n.open.text) { model.showDisplay(id: machine.id) }
          Button(L10n.editMenu.text) {
            let preset = model.presets[machine.config.guest.kind]
            model.sheet = .editor(
              MachineDraft(config: machine.config, creating: false, preset: preset))
          }
          .disabled(
            machine.state.status.active || machine.state.status == .saved
              || model.unavailable(id: machine.id) || model.busy)
          Button(L10n.showLogs.text) { openWindow(id: "machine-logs", value: machine.id) }
          Divider()
          Button(L10n.showInFinder.text) { showInFinder(machine.path) }
          let stopped = !machine.state.status.active && !model.unavailable(id: machine.id)
          Group {
            Button(L10n.duplicateMenu.text) { model.duplicate(id: machine.id) }
            Button(L10n.moveToMenu.text) { model.move(id: machine.id, toLibrary: false) }
            if machine.linked {
              Button(L10n.moveToLibrary.text) { model.move(id: machine.id, toLibrary: true) }
            }
          }.disabled(!stopped)
          Divider()
          if machine.linked {
            Button(L10n.removeFromLibrary.text) { model.removeFromLibrary(id: machine.id) }
              .disabled(!stopped)
          }
          Button(L10n.deleteMenu.text) { deleting = machine }.disabled(!stopped || model.busy)
        } else if let id = ids.first,
          let machine = model.unavailableMachines.first(where: { $0.id == id })
        {
          if FileManager.default.fileExists(atPath: machine.path) {
            Button(L10n.showInFinder.text) { showInFinder(machine.path) }
          }
          if let linked = machine.machine {
            Button(L10n.removeFromLibrary.text) { model.removeFromLibrary(id: linked) }
          }
        } else {
          Button(L10n.createMenu.text, action: create).disabled(model.presets.isEmpty)
          Button(L10n.openPackageMenu.text) { model.choosePackage() }
        }
      } primaryAction: { ids in
        if let id = ids.first { model.showDisplay(id: id) }
      }
      .dropDestination(for: URL.self) { urls, _ in drop(urls) }
      .listStyle(.sidebar)
      .navigationSplitViewColumnWidth(min: 230, ideal: 260, max: 340)
      .accessibilityIdentifier("machine-sidebar")
      .toolbar {
        ToolbarItem(id: "create", placement: .automatic) {
          Menu {
            Button(L10n.createMenu.text, action: create).disabled(model.presets.isEmpty)
            Button(L10n.openPackageMenu.text) { model.choosePackage() }
          } label: {
            Label(L10n.createOrOpen.text, systemImage: "plus")
          }
          .labelStyle(.iconOnly)
          .menuIndicator(.hidden)
          .help(L10n.createOrOpen.text)
          .disabled(model.busy || model.closing)
        }
      }
    } detail: {
      Group {
        if let machine = model.selected {
          VMOverview(model: model, previews: model.previews, machine: machine)
            .id(machine.id)
            .navigationTitle(machine.config.name)
            .navigationSubtitle(subtitle(for: machine))
            .toolbar {
              ToolbarGap(flexible: true)
              if let error = model.failure(id: machine.id) {
                ToolbarItem(placement: .primaryAction) { SessionErrorButton(message: error) }
                ToolbarGap()
              }
              ToolbarItemGroup(placement: .primaryAction) {
                VMControls(model: model, machine: machine, confirmation: $confirmation)
              }
              ToolbarGap()
              ToolbarItem(id: "open-display", placement: .primaryAction) {
                Button {
                  model.showDisplay(id: machine.id)
                } label: {
                  Label(L10n.open.text, systemImage: "arrow.up.right.square")
                }
                .accessibilityIdentifier("open-display")
              }
            }
        } else if let machine = model.selectedUnavailable {
          Image(systemName: "questionmark.folder")
            .font(.system(size: 64)).foregroundStyle(.secondary)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .accessibilityLabel(L10n.unavailable.text)
            .navigationTitle(machine.name)
            .navigationSubtitle(L10n.unavailable.text)
            .toolbar {
              ToolbarGap(flexible: true)
              ToolbarItem(placement: .primaryAction) {
                SessionErrorButton(message: model.failure(id: machine.id) ?? machine.message) {
                  model.reload([machine.path])
                }
              }
            }
        } else {
          ContentUnavailableView(L10n.machines.text, systemImage: "desktopcomputer")
            .navigationTitle("Thufur")
        }
      }
      .dropDestination(for: URL.self) { urls, _ in drop(urls) }
    }
  }

  private func drop(_ urls: [URL]) -> Bool {
    let packages = urls.filter { $0.pathExtension == "thufur" }
    for url in packages { model.openPackage(url) }
    if packages.isEmpty, let image = urls.first(where: MediaTypes.holds) {
      model.beginQuickSetup(image)
      return true
    }
    return !packages.isEmpty
  }

  private func statusLight(for item: LibraryItem) -> (
    color: Color, label: String, identifier: String
  )? {
    // A machine's state comes first; an error, which the console shows
    // anyway, colors the row only when nothing else does.
    if let machine = item.machine {
      let status = machine.state.status
      if status == .paused || status == .saved {
        return (.yellow, status.label, "machine-status")
      }
      if let agent = model.agents.agent(using: machine) {
        return (.blue, agent.usage, "machine-status")
      }
      if status == .running {
        return (.green, L10n.running.text, "machine-status")
      }
    }
    if model.failure(id: item.id) != nil {
      return (.red, L10n.errorTitle.text, "machine-warning")
    }
    return nil
  }

  private func subtitle(for machine: Machine) -> String {
    model.agents.agent(using: machine)?.usage ?? machine.state.status.label
  }

  private func create() {
    model.beginCreation()
  }
  private func resolveConflict(_ resolution: PackageResolution) {
    if let url = model.packageConflict { model.openPackage(url, resolution: resolution) }
    model.packageConflict = nil
  }
  private func showInFinder(_ path: String) {
    NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)])
  }
}

struct LibrarySheetView: View {
  let model: AppModel
  let sheet: LibrarySheet
  var body: some View {
    switch sheet {
    case .creation: CreationChooser(model: model)
    case .quickSetup(let image): QuickSetup(model: model, image: image)
    case .editor(let draft): VMEditor(model: model, draft: draft)
    }
  }
}

enum LibrarySheet: Identifiable {
  case creation
  case quickSetup(ChosenImage)
  case editor(MachineDraft)
  var id: String {
    switch self {
    case .creation: "creation"
    case .quickSetup: "quick-setup"
    case .editor(let draft): draft.config.id
    }
  }
}
