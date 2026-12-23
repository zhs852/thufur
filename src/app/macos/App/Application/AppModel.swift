import AppKit
import Combine
import Foundation
import SwiftUI
import UserNotifications

@MainActor
final class AppModel: ObservableObject {
  @Published private(set) var machines: [Machine] = []
  @Published private(set) var unavailableMachines: [UnavailableMachine] = []
  @Published private(set) var presets: [Guest: Preset] = [:]
  @Published private(set) var peripherals: [String: PeripheralState] = [:]
  private var peripheralPending: Set<String> = []
  private(set) var frames: [String: DisplayFrame] = [:]
  private var committingStates: Set<String> = []
  @Published private(set) var savingToQuit = false
  private var machineOrder = UserDefaults.standard.stringArray(forKey: "machineOrder") ?? []
  let displayChanges = PassthroughSubject<String, Never>()
  @Published private(set) var operations: [String: Operation] = [:]
  @Published private(set) var transfers: [String: TransferProgress] = [:]
  /// The machines whose copy or import the user stopped, which then fails without an error.
  private var cancelledTransfers: Set<String> = []
  @Published var controlErrors: [String: String] = [:]
  /// The library's sheet; the chooser stacks Quick Setup or the editor on itself, and clearing
  /// this closes both.
  @Published var sheet: LibrarySheet?
  @Published var sharingDraft: FileSharingDraft?
  @Published private(set) var agents = AgentStatus() {
    didSet { announceAgents() }
  }
  private var announcedStarts: Set<AgentStart> = []
  @Published private(set) var updatingAgents = false
  @Published private(set) var agentAccess = AgentAccess.stored
  @Published var agentError: String?
  var openDisplay: ((String) -> Void)?
  private var displayIDs: Set<String> = []
  @Published private(set) var seamlessIDs: Set<String> = []
  private var seamless: [String: SeamlessController] = [:]
  @Published private(set) var busy = false
  @Published private(set) var closing = false
  @Published var error: String?
  /// A package opened whose identity is a machine's that is not available,
  /// for the user to call a move or a copy.
  @Published var packageConflict: URL?
  private var volumeObservers: [NSObjectProtocol] = []
  private lazy var packageWatcher = PackageWatcher { [weak self] in self?.reload($0) }
  @Published var selectedID: String? {
    didSet {
      guard selectedID != oldValue else { return }
      UserDefaults.standard.set(selectedID, forKey: "selectedMachine")
      if let oldValue { release(id: oldValue) }
      receiveFrames()
      if let selectedID { previews.refresh(id: selectedID) }
    }
  }
  var selected: Machine? { machines.first { $0.id == selectedID } }
  var selectedUnavailable: UnavailableMachine? {
    unavailableMachines.first { $0.id == selectedID }
  }
  var libraryItems: [LibraryItem] {
    let indices = orderIndices
    return (machines.map(LibraryItem.machine) + unavailableMachines.map(LibraryItem.unavailable))
      .sorted {
        let left = indices[$0.id] ?? Int.max
        let right = indices[$1.id] ?? Int.max
        return left == right
          ? $0.name.localizedStandardCompare($1.name) == .orderedAscending : left < right
      }
  }
  private var orderIndices: [String: Int] {
    Dictionary(machineOrder.enumerated().map { ($0.element, $0.offset) }) { first, _ in first }
  }
  func beginCreation() {
    guard presets[.windows]?.config != nil, !busy, !closing else { return }
    sheet = .creation
  }
  func beginQuickSetup(_ url: URL) {
    guard sheet == nil, presets[.windows]?.config != nil, !busy, !closing else { return }
    Task {
      do {
        let image = try await inspectImage(url)
        if sheet == nil { sheet = .quickSetup(image) }
      } catch {
        self.error = error.localizedDescription
      }
    }
  }
  func inspectImage(_ url: URL) async throws -> ChosenImage {
    let file = SelectedFile(url: url)
    let disc = try await selectMedia([file], images: [], floppies: []).images.first
    return ChosenImage(file: file, disc: disc?.name, system: disc?.system)
  }
  func moveMachines(from offsets: IndexSet, to destination: Int) {
    var items = libraryItems
    items.move(fromOffsets: offsets, toOffset: destination)
    machineOrder = items.map(\.id)
    machines = items.compactMap(\.machine)
    UserDefaults.standard.set(machineOrder, forKey: "machineOrder")
  }
  func showDisplay(id: String) {
    if seamless[id] != nil {
      setSeamless(false, id: id)
      return
    }
    openConsole(id: id)
  }

  func openConsole(id: String) {
    guard machine(id: id) != nil else {
      if unavailableMachines.contains(where: { $0.id == id }) { selectedID = id }
      return
    }
    if let window = NSApp.windows.first(where: {
      WindowView.console(in: $0.contentView)?.consoleID == id
    }) {
      window.deminiaturize(nil)
      window.makeKeyAndOrderFront(nil)
    } else {
      openDisplay?(id)
    }
  }
  func failure(id: String) -> String? {
    controlErrors[id] ?? machine(id: id)?.state.error ?? machine(id: id)?.state.displayError
      ?? unavailableMachines.first { $0.id == id }?.message
  }
  func logSessions(id: String? = nil) async throws -> [LogSession] {
    try await send(.logs, id: id, as: [LogSession].self)
  }
  func logText(id: String? = nil, session: String) async throws -> LogText {
    try await send(.readLog, id: id, LogRequest(session: session), as: LogText.self)
  }
  /// The log as the user shares it, without private paths and request arguments.
  func exportLog(id: String? = nil, session: String) async throws -> String {
    try await send(.exportLog, id: id, LogRequest(session: session), as: String.self)
  }
  func clearLogs(id: String? = nil) async throws {
    let _: Empty = try await send(.clearLogs, id: id, as: Empty.self)
  }
  private(set) var manager: ManagerClient?
  private let fileAccess = FileAccess()
  private var opticalFiles: [String: [String: SelectedFile]] = [:]
  private var stateTask: Task<Void, Never>?
  private var statePending = false
  let desktops = GuestDesktops()
  private(set) lazy var previews = MachinePreviews(model: self)
  private(set) lazy var contents = GuestContents(model: self)
  let usb = USBAccessories()
  private var desktopTask: Task<Void, Never>?
  private var desktopPending = false
  private var frameTask: Task<Void, Never>?
  private var framesPending = false
  func machine(id: String) -> Machine? { machines.first { $0.id == id } }
  func frame(id: String) -> DisplayFrame? {
    frames[id].flatMap { $0.heads.isEmpty ? nil : $0 }
  }
  func displayOpened(id: String) {
    displayIDs.insert(id)
    receiveFrames()
  }
  func displayClosed(id: String) {
    release(id: id)
    displayIDs.remove(id)
    setFrame(nil, id: id)
  }
  private func setFrame(_ frame: DisplayFrame?, id: String) {
    let previous = frames[id]
    // SwiftUI needs presence, geometry and heads turning off; Metal reads
    // every new frame directly without invalidating the library and every
    // console's view tree.
    if previous?.width != frame?.width || previous?.height != frame?.height
      || previous?.heads.map(\.off) != frame?.heads.map(\.off)
    {
      objectWillChange.send()
    }
    frames[id] = frame
    displayChanges.send(id)
  }
  private func receiveFrames() {
    framesPending = true
    guard frameTask == nil else { return }
    frameTask = Task { [weak self] in
      guard let self else { return }
      defer { self.frameTask = nil }
      while self.framesPending && !Task.isCancelled {
        self.framesPending = false
        let visible = self.displayIDs.union(self.seamlessIDs)
        let expired = self.frames.keys.filter {
          !visible.contains($0) || self.machine(id: $0)?.state.status.active != true
        }
        for id in expired { self.setFrame(nil, id: id) }
        for id in visible {
          guard let state = self.machine(id: id)?.state,
            state.status.active && state.status != .starting
          else { continue }
          if let frame = await self.manager?.frame(id: id, after: self.frames[id]?.sequence ?? 0),
            self.displayIDs.contains(id) || self.seamlessIDs.contains(id),
            self.machine(id: id)?.state.pid == state.pid
          {
            self.setFrame(frame, id: id)
          }
        }
      }
    }
  }
  func supportsGuestTools(_ config: VMConfig) -> Bool {
    presets[config.guest.kind]?.capabilities.guestToolsArchitectures
      .contains(config.hardware.architecture) == true
  }

  func insertGuestTools(_ machine: Machine) -> (() -> Void)? {
    guard supportsGuestTools(machine.config), machine.state.status == .running,
      !unavailable(id: machine.id),
      let disk = peripherals[machine.id]?.disks.first(where: \.removable),
      let tools = Bundle.main.url(forResource: "Thufur Tools", withExtension: "iso")
    else { return nil }
    return { [self] in
      perform(
        .changeMedia, id: machine.id,
        fields: ChangeMediaRequest(device: disk.device, image: tools.path), file: nil)
    }
  }

  func mediaCommand(_ command: MediaCommand, id: String) {
    input(.media, id: id, fields: MediaRequest(command: command))
  }

  func mediaSeek(to seconds: Double, id: String) {
    mediaCommand(.seek(Int(seconds * 1e6)), id: id)
  }

  func canBeSeamless(_ machine: Machine) -> Bool {
    [.running, .paused].contains(machine.state.status) && machine.state.seamless
      && machine.config.graphics.enabled
  }

  func launch(_ application: UInt32, id: String) {
    input(.launch, id: id, fields: LaunchRequest(application: application))
    seamless[id]?.expectWindow()
  }

  func trayClick(_ icon: UInt32, _ click: TrayClick, at point: NSPoint, id: String) {
    seamless[id]?.trayClick(icon, click, at: point)
  }

  func trayDismiss(id: String) {
    seamless[id]?.dismissTray()
  }

  func trayMenu(id: String) -> (icon: UInt32, window: UInt64?)? {
    seamless[id]?.openTrayMenu
  }

  func bringForward(_ window: UInt64, id: String) {
    seamless[id]?.bringForward(window)
  }

  /// Whether a connected Thufur Tools agent lacks file sharing, which an alert then says; false
  /// with no agent connected.
  func toolsLackFileSharing(_ machine: Machine) -> Bool {
    guard let tools = machine.state.tools, !tools.folders else { return false }
    // A menu that asked finishes closing first.
    DispatchQueue.main.async {
      let alert = NSAlert()
      alert.messageText = L10n.featureUnsupported.text
      if let window = NSApp.keyWindow {
        alert.beginSheetModal(for: window)
      } else {
        alert.runModal()
      }
    }
    return true
  }

  func setSeamless(_ on: Bool, id: String) {
    GuestLauncher.shared.close()
    if on {
      guard seamless[id] == nil, let machine = machine(id: id), canBeSeamless(machine) else {
        return
      }
      let controller = SeamlessController(model: self, id: id)
      seamless[id] = controller
      seamlessIDs.insert(id)
      controller.start()
      receiveFrames()
    } else if let controller = seamless.removeValue(forKey: id) {
      seamlessIDs.remove(id)
      controller.stop()
    }
  }

  /// `config` moved to `architecture`, with UEFI if `uefi`, as the manager's rules move it: onto
  /// a chipset of the guest's for it, booting from UEFI where only UEFI boots, and without the
  /// devices the guest has no drivers for there.
  func select(_ architecture: Architecture, in config: VMConfig, uefi: Bool = false) throws
    -> VMConfig
  {
    try configured(
      config, .select, SelectRequest(config: config, architecture: architecture, uefi: uefi))
  }

  func dropUnrecommended(in config: VMConfig) throws -> VMConfig {
    try configured(config, .dropUnrecommended, ConfigRequest(config: config))
  }

  /// `config` as the manager's rule `operation` leaves it. The rules leave port mappings as they
  /// are, so each keeps the identity its row has.
  private func configured<Fields: Encodable>(
    _ config: VMConfig, _ operation: Operation, _ fields: Fields
  ) throws -> VMConfig {
    guard let manager else { throw ManagerFailure(message: L10n.libraryUnavailable.text) }
    let request = try Codec.encode(ManagerRequest(operation: operation, fields: fields))
    var result = try manager.compute(request, as: VMConfig.self)
    let mappings = config.network.portMappings
    for (index, mapping) in zip(result.network.portMappings.indices, mappings) {
      result.network.portMappings[index].id = mapping.id
    }
    return result
  }

  func unavailable(id: String) -> Bool {
    closing || savingToQuit || operations[id] != nil || machine(id: id) == nil
      || machine(id: id)?.state.status == .saving
  }
  /// A guest that never powers off must not hold the app, even while it quits.
  func canForceStop(id: String) -> Bool {
    !savingToQuit && operations[id] != .forceStop && machine(id: id)?.state.status.active == true
      && machine(id: id)?.state.status != .saving
  }
  /// What covers the machine's display while it is busy. Shutting down covers nothing: Shut Down,
  /// at quit too, only presses the power button, and the guest shows what it does until it powers
  /// off, as a forced stop ends the display at once.
  func activity(id: String) -> String? {
    switch machine(id: id)?.state.status {
    case .starting: return L10n.startingProgress.text
    case .saving: return L10n.savingStateProgress.text
    default:
      switch operations[id] {
      case .start: return L10n.startingProgress.text
      case .pause: return L10n.pausingProgress.text
      case .resume: return L10n.resumingProgress.text
      case .delete: return L10n.deletingProgress.text
      case .duplicate: return L10n.copyingProgress.text
      case .move: return L10n.movingProgress.text
      default: return nil
      }
    }
  }
  func open(libraryPath: String? = nil) {
    guard manager == nil, !busy else { return }
    busy = true
    // The packages opened elsewhere need their access before the library
    // reads them.
    let packages = fileAccess.resolvePackages()
    Task { [self] in
      defer { busy = false }
      do {
        manager = try ManagerClient(
          libraryPath: libraryPath,
          frameChanged: { [weak self] in self?.receiveFrames() },
          stateChanged: { [weak self] in self?.receiveState() },
          desktopChanged: { [weak self] in self?.receiveDesktops() })
        for guest in Guest.allCases {
          presets[guest] = try await send(.preset, PresetRequest(guest: guest), as: Preset.self)
        }
        await relink(packages)
        observeVolumes()
        try await refresh()
        if agentAccess != .never { setAgentAccess(agentAccess) }
      } catch {
        self.error = error.localizedDescription
        manager = nil
      }
    }
  }

  func send<T: Decodable>(
    _ operation: Operation, id: String? = nil, _ fields: some Encodable = NoFields(), as: T.Type
  ) async throws -> T {
    guard let manager else { throw ManagerFailure(message: L10n.libraryUnavailable.text) }
    let data = try Codec.encode(ManagerRequest(operation: operation, id: id, fields: fields))
    return try Codec.decode(T.self, from: await manager.request(data))
  }

  private func receiveState() {
    guard !closing else { return }
    statePending = true
    guard stateTask == nil else { return }
    stateTask = Task { [weak self] in
      guard let self else { return }
      defer { self.stateTask = nil }
      while self.statePending && !Task.isCancelled {
        self.statePending = false
        do { try await self.refresh() } catch { self.error = error.localizedDescription }
      }
    }
  }

  /// Follows what seamless mode shows of each running guest's desktop, apart
  /// from the library, which it would otherwise refresh whole each time a
  /// guest window moved.
  private func receiveDesktops() {
    guard !closing else { return }
    desktopPending = true
    guard desktopTask == nil else { return }
    desktopTask = Task { [weak self] in
      guard let self else { return }
      defer { self.desktopTask = nil }
      while self.desktopPending && !Task.isCancelled {
        self.desktopPending = false
        for machine in self.machines where machine.state.tools != nil {
          await self.refreshDesktop(id: machine.id)
        }
      }
    }
  }

  private func refreshDesktop(id: String) async {
    let desktop = try? await send(.desktop, id: id, as: GuestDesktop.self)
    desktops.set(desktop, id: id)
    if let desktop { seamless[id]?.update(desktop) }
  }

  private func refresh() async throws {
    let library = try await send(.list, as: Library.self)
    let previous = Dictionary(uniqueKeysWithValues: machines.map { ($0.id, $0.state) })
    // A hold that ended takes up the guest pointer's last place, which the
    // console needs before it lets go.
    for machine in library.machines
    where previous[machine.id]?.pointerHeld != nil && machine.state.pointerHeld == nil {
      await refreshDesktop(id: machine.id)
    }
    let indices = orderIndices
    machines = library.machines.sorted {
      (indices[$0.id] ?? Int.max) < (indices[$1.id] ?? Int.max)
    }
    usb.machinesChanged(machines)
    for machine in machines {
      let old = previous[machine.id]
      if old?.pid != machine.state.pid {
        peripherals[machine.id] = nil
        opticalFiles[machine.id] = nil
      }
      if machine.state.status == .stopped {
        fileAccess.prune(id: machine.id, paths: Set(machine.config.sharing.entries.map(\.path)))
      }
      if machine.state.status.active, old?.pid != machine.state.pid {
        setFrame(nil, id: machine.id)
      }
      previews.update(machine, from: old)
      if machine.state.tools == nil { desktops.set(nil, id: machine.id) }
      if old?.tools == nil && machine.state.tools != nil { receiveDesktops() }
      if machine.state.saveReady { commitSavedState(machine) }
    }
    for machine in machines { contents.update(machine, from: previous[machine.id]) }
    for (id, controller) in seamless {
      if let machine = machine(id: id), canBeSeamless(machine) {
        controller.update(machine)
      } else {
        setSeamless(false, id: id)
      }
    }
    unavailableMachines = library.unavailable
    if transfers != library.transfers { transfers = library.transfers }
    packageWatcher.watch(
      library.unavailable.map(\.path).filter { FileManager.default.fileExists(atPath: $0) })
    if let selectedID, !libraryItems.contains(where: { $0.id == selectedID }) {
      self.selectedID = nil
    }
    if selectedID == nil {
      let previous = UserDefaults.standard.string(forKey: "selectedMachine")
      selectedID = libraryItems.first { $0.id == previous }?.id ?? libraryItems.first?.id
    }
    receiveFrames()
    previews.refreshMissing()
    agents = try await send(.agentStatus, as: AgentStatus.self)
  }

  /// Serves the running machines to agents through the App Group container,
  /// where the `thufur-mcp` helper and `thufur mcp` find the socket, unless
  /// `access` is never, and keeps the choice where the helper reads it.
  func setAgentAccess(_ access: AgentAccess) {
    guard !updatingAgents else { return }
    guard
      let group = FileManager.default.containerURL(
        forSecurityApplicationGroupIdentifier: AgentAccess.group)
    else { return }
    updatingAgents = true
    let socket = group.appendingPathComponent("agents.sock").path
    let allowed = access != .never
    Task {
      defer { updatingAgents = false }
      if allowed {
        _ = try? await UNUserNotificationCenter.current().requestAuthorization(options: [.alert])
      }
      do {
        agents = try await send(
          .agents, AgentsRequest(socket: allowed ? socket : nil), as: AgentStatus.self)
      } catch { agentError = error.localizedDescription }
      agentAccess = agents.enabled ? access : .never
      agentAccess.store()
    }
  }

  /// Announces a run an agent started: opens its window when the agent asked, or otherwise
  /// notifies the user, since a run in the background shows nowhere they are looking. Only
  /// starts are announced, once each; an agent that uses a running machine shows in its row,
  /// subtitle and console.
  private func announceAgents() {
    for start in agents.started where !announcedStarts.contains(start) {
      guard let machine = machine(id: start.machine) else { continue }
      announcedStarts.insert(start)
      if start.show {
        showDisplay(id: machine.id)
        continue
      }
      let content = UNMutableNotificationContent()
      content.title = machine.config.name
      content.body = L10n.agentStartedMachine(start.quotedName).text
      content.userInfo = ["machine": machine.id]
      UNUserNotificationCenter.current().add(
        UNNotificationRequest(
          identifier: "agent/\(machine.id)/\(start.pid)", content: content, trigger: nil))
    }
    announcedStarts.formIntersection(agents.started)
  }

  func disconnectAgent(_ id: UUID, onError: ((String) -> Void)? = nil) {
    guard !updatingAgents else { return }
    updatingAgents = true
    Task {
      defer { updatingAgents = false }
      do {
        agents = try await send(.disconnectAgent, id: id.uuidString, as: AgentStatus.self)
      } catch {
        if let onError {
          onError(error.localizedDescription)
        } else {
          agentError = error.localizedDescription
        }
      }
    }
  }

  func refreshPeripherals(id: String) async {
    guard let machine = machine(id: id), [.running, .paused].contains(machine.state.status),
      !unavailable(id: id), !peripheralPending.contains(id)
    else { return }
    peripheralPending.insert(id)
    defer { peripheralPending.remove(id) }
    do {
      let inventory = try await send(.peripherals, id: id, as: PeripheralState.self)
      guard self.machine(id: id)?.state.pid == machine.state.pid else { return }
      if peripherals[id] != inventory { peripherals[id] = inventory }
    } catch {
      if !unavailable(id: id), self.machine(id: id)?.state.status == .running {
        controlErrors[id] = error.localizedDescription
      }
    }
  }

  func perform(
    _ operation: Operation, id: String, fields: some Encodable & Sendable = NoFields(),
    file: SelectedFile? = nil
  ) {
    Task {
      guard operation == .forceStop ? canForceStop(id: id) : !unavailable(id: id) else { return }
      // The console takes back a guest asked to shut down while its agent
      // can still give it the console's size.
      if operation == .stop || operation == .restart { setSeamless(false, id: id) }
      operations[id] = operation
      controlErrors[id] = nil
      defer {
        operations[id] = nil
        withExtendedLifetime(file) {}
      }
      do {
        if operation == .changeMedia {
          peripherals[id] = try await send(operation, id: id, fields, as: PeripheralState.self)
          if let file { opticalFiles[id, default: [:]][file.path] = file }
          if let machine = machine(id: id) {
            let paths = Set(machine.config.sharing.entries.map(\.path))
              .union(peripherals[id]?.disks.compactMap(\.image) ?? [])
            fileAccess.prune(id: id, paths: paths)
          }
        } else {
          let _: Empty = try await send(operation, id: id, fields, as: Empty.self)
        }
        if operation == .delete {
          fileAccess.forget(id: id)
          opticalFiles[id] = nil
          previews.forget(id: id)
          peripherals[id] = nil
        }
        try await refresh()
        if operation == .start || operation == .restore,
          machine(id: id)?.config.graphics.enabled == true
        {
          showDisplay(id: id)
        }
      } catch { self.controlErrors[id] = error.localizedDescription }
    }
  }

  func usb(_ operation: Operation, id: String? = nil, fields: some Encodable) async throws {
    let _: Empty = try await send(operation, id: id, fields, as: Empty.self)
    if id != nil { try await refresh() }
  }

  func setSharing(_ config: SharingConfig, id: String, files: [SelectedFile] = []) async throws {
    guard !unavailable(id: id) else { throw ManagerFailure(message: L10n.operationFailed.text) }
    operations[id] = .sharing
    defer { operations[id] = nil }
    do {
      let grants = try fileAccess.prepare(files, paths: Set(config.entries.map(\.path)))
      let _: Empty = try await send(
        .sharing, id: id, SharingRequest(config: config), as: Empty.self)
      fileAccess.retain(grants, id: id)
      try await refresh()
      controlErrors[id] = nil
    } catch {
      try? await refresh()
      throw error
    }
  }

  func snapshots(id: String) async throws -> [Snapshot] {
    try await send(.snapshots, id: id, as: [Snapshot].self)
  }

  func changeSnapshots(_ operation: Operation, id: String, _ fields: SnapshotRequest) async throws {
    guard !unavailable(id: id) else { throw ManagerFailure(message: L10n.operationFailed.text) }
    operations[id] = operation
    defer { operations[id] = nil }
    let _: Empty = try await send(operation, id: id, fields, as: Empty.self)
    try await refresh()
  }

  private func commitSavedState(_ machine: Machine) {
    guard !committingStates.contains(machine.id) else { return }
    committingStates.insert(machine.id)
    Task {
      defer {
        committingStates.remove(machine.id)
        if let state = self.machine(id: machine.id)?.state,
          state.saveReady && state.saveGeneration != machine.state.saveGeneration
        {
          receiveState()
        }
      }
      var submitted = false
      do {
        // Saved execution state needs access to its mounted temporary disc on restore.
        // This stores only the grant; startup media still comes from the VM configuration.
        let mounted = Set(peripherals[machine.id]?.disks.compactMap(\.image) ?? [])
        let files = Array(opticalFiles[machine.id, default: [:]].values)
        fileAccess.retain(try fileAccess.prepare(files, paths: mounted), id: machine.id)
        let _: Empty = try await send(
          .commitState, id: machine.id,
          SavedStateRequest(generation: machine.state.saveGeneration), as: Empty.self)
        submitted = true
        try await manager?.waitSaved(ids: [machine.id])
      } catch {
        let message = error.localizedDescription
        guard !submitted, let state = self.machine(id: machine.id)?.state,
          state.saveReady && state.saveGeneration == machine.state.saveGeneration
        else {
          controlErrors[machine.id] = message
          return
        }
        do {
          let _: Empty = try await send(
            .cancelState, id: machine.id,
            SavedStateRequest(generation: machine.state.saveGeneration, error: message),
            as: Empty.self)
          controlErrors[machine.id] = message
        } catch {
          controlErrors[machine.id] = "\(message)\n\(error.localizedDescription)"
        }
      }
    }
  }

  func saveAndQuit(completion: @escaping @MainActor (Bool) -> Void) {
    guard !savingToQuit, !closing else {
      completion(false)
      return
    }
    savingToQuit = true
    Task {
      do {
        let ids = machines.filter { $0.state.status.active }.map(\.id)
        for id in ids {
          if let status = machine(id: id)?.state.status,
            status == .starting || status == .running || status == .paused
          {
            controlErrors[id] = nil
            let _: Empty = try await send(.saveState, id: id, as: Empty.self)
          }
        }
        guard let manager else { throw ManagerFailure(message: L10n.libraryUnavailable.text) }
        try await manager.waitSaved(ids: ids)
        try await refresh()
        savingToQuit = false
        shutdown { completion(true) }
      } catch {
        savingToQuit = false
        self.error = error.localizedDescription
        completion(false)
      }
    }
  }

  func diskInfo(id: String, disk: String) async throws -> DiskInfo {
    try await send(.diskInfo, id: id, DiskInfoRequest(disk: disk), as: DiskInfo.self)
  }

  /// Saves `draft`, or creates it, with Automatic Setup's account if it takes one, and selects
  /// the new machine, whose identity it returns.
  @discardableResult
  func save(_ draft: MachineDraft, sharingFiles: [SelectedFile] = []) async throws -> String? {
    busy = true
    defer { busy = false }
    let config = draft.saved
    let storage = draft.storage
    let paths = Set(config.sharing.entries.map(\.path))
    let grants = try fileAccess.prepare(sharingFiles, paths: paths)
    let fields = SaveRequest(
      config: config, images: storage.imageRequests, floppies: storage.floppyRequests,
      disks: storage.diskRequests, setup: draft.usesAutomaticSetup ? draft.setup : nil)
    var created: String?
    if draft.creating {
      let identity = try await transferring(id: config.id) {
        try await send(.create, fields, as: Identity.self)
      }
      fileAccess.retain(grants, id: identity.id)
      selectedID = identity.id
      created = identity.id
    } else {
      let _: Empty = try await transferring(id: config.id) {
        try await send(.update, fields, as: Empty.self)
      }
      fileAccess.retain(grants, id: config.id)
      fileAccess.prune(id: config.id, paths: paths)
    }
    try await refresh()
    return created
  }

  /// Opens the package at `url` where it is. `resolution` says whether one
  /// whose identity is a machine's that is not available was moved from it
  /// or copied.
  func openPackage(_ url: URL, resolution: PackageResolution? = nil) {
    let file = SelectedFile(url: url)
    Task {
      defer { withExtendedLifetime(file) {} }
      // Finder may deliver the document URL while the library is opening.
      for await busy in $busy.values {
        if !busy || closing { break }
      }
      guard !closing else { return }
      busy = true
      defer { busy = false }
      do {
        let opened = try await send(
          .open, OpenRequest(path: file.path, resolution: resolution), as: OpenedPackage.self)
        guard let id = opened.id else {
          packageConflict = url
          return
        }
        if opened.linked == true { try fileAccess.link(url, id: id) }
        try await refresh()
        selectedID = id
      } catch { self.error = error.localizedDescription }
    }
  }

  /// Follows the packages opened elsewhere to where their bookmarks found
  /// them; the library shows those it cannot reach as unavailable.
  private func relink(_ packages: [String: String]) async {
    for (id, path) in packages {
      let _: Empty? = try? await send(.relink, id: id, PathRequest(path: path), as: Empty.self)
    }
  }

  /// A disk connected, disconnected or renamed may hold packages opened
  /// from it.
  private func observeVolumes() {
    guard volumeObservers.isEmpty else { return }
    let center = NSWorkspace.shared.notificationCenter
    volumeObservers = [
      NSWorkspace.didMountNotification, NSWorkspace.didUnmountNotification,
      NSWorkspace.didRenameVolumeNotification,
    ].map { name in
      center.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
        MainActor.assumeIsolated { self?.volumesChanged() }
      }
    }
  }

  func reload(_ paths: [String]) {
    guard manager != nil, !closing else { return }
    Task {
      for path in paths {
        do {
          let _: Empty = try await send(.reload, PathRequest(path: path), as: Empty.self)
        } catch { self.error = error.localizedDescription }
      }
      receiveState()
    }
  }

  private func volumesChanged() {
    guard manager != nil, !closing else { return }
    Task {
      await relink(fileAccess.resolvePackages())
      do { try await refresh() } catch { self.error = error.localizedDescription }
    }
  }

  func duplicate(id: String) {
    guard let machine = machine(id: id) else { return }
    let name = L10n.copyName(machine.config.name).text
    run(.duplicate, id: id) { [self] in
      let copy = try await transferring(id: id) {
        try await send(.duplicate, id: id, DuplicateRequest(name: name), as: Identity.self)
      }
      try await refresh()
      selectedID = copy.id
    }
  }

  /// Moves the machine's package into the library, or, after asking where,
  /// into a folder, from which the library opens it.
  func move(id: String, toLibrary: Bool) {
    var destination: SelectedFile?
    if !toLibrary {
      let panel = NSOpenPanel()
      panel.canChooseDirectories = true
      panel.canChooseFiles = false
      panel.canCreateDirectories = true
      panel.prompt = L10n.moveAction.text
      guard panel.runModal() == .OK, let url = panel.url else { return }
      destination = SelectedFile(url: url)
    }
    run(.move, id: id) { [self] in
      let moved = try await transferring(id: id) {
        try await send(
          .move, id: id, MoveRequest(destination: destination?.path), as: MovedPackage.self)
      }
      if moved.linked {
        try fileAccess.link(URL(fileURLWithPath: moved.path), id: id)
      } else {
        fileAccess.unlink(id: id)
      }
      withExtendedLifetime(destination) {}
      try await refresh()
    }
  }

  func removeFromLibrary(id: String) {
    Task {
      do {
        let _: Empty = try await send(.unlink, id: id, as: Empty.self)
        fileAccess.unlink(id: id)
        try await refresh()
      } catch { self.error = error.localizedDescription }
    }
  }

  /// Runs a library operation on a stopped machine, which shows as its
  /// activity meanwhile.
  private func run(_ operation: Operation, id: String, _ body: @escaping () async throws -> Void) {
    guard !unavailable(id: id) else { return }
    operations[id] = operation
    Task {
      defer { operations[id] = nil }
      do { try await body() } catch is CancellationError {
      } catch { self.error = error.localizedDescription }
    }
  }

  /// Runs `body`, the copy or import that makes or changes machine `id`. Stopped by the user,
  /// it throws `CancellationError` whatever it failed with.
  private func transferring<T>(id: String, _ body: () async throws -> T) async throws -> T {
    defer { cancelledTransfers.remove(id) }
    do { return try await body() } catch {
      throw cancelledTransfers.contains(id) ? CancellationError() : error
    }
  }

  /// Whether machine `id` is being copied or imported and has not been told to stop.
  func canCancelTransfer(id: String) -> Bool {
    transfers[id] != nil && !cancelledTransfers.contains(id)
  }

  func cancelTransfer(id: String) {
    guard canCancelTransfer(id: id) else { return }
    cancelledTransfers.insert(id)
    objectWillChange.send()
    Task { let _: Empty? = try? await send(.cancel, id: id, as: Empty.self) }
  }

  /// What the library shows over a machine whose package is being copied or moved.
  func transferActivity(id: String) -> String? {
    switch operations[id] {
    case .duplicate: L10n.copyingProgress.text
    case .move: L10n.movingProgress.text
    default: nil
    }
  }

  func choosePackage() {
    guard !busy, !closing else { return }
    let panel = NSOpenPanel()
    panel.title = L10n.open.text
    panel.canChooseDirectories = true
    panel.canChooseFiles = true
    panel.treatsFilePackagesAsDirectories = false
    panel.allowedContentTypes = [.init(exportedAs: "moe.zhs.thufur.vm", conformingTo: .package)]
    if panel.runModal() == .OK, let url = panel.url { openPackage(url) }
  }

  /// Has the console's pictures leave the guest's pointer out, or show it
  /// again. The manager keeps it for the machine's run, so it goes in any
  /// state of the run, where the console would otherwise believe a choice
  /// that never arrived.
  func hostPointer(_ on: Bool, id: String) {
    guard !closing, machine(id: id)?.state.status.active == true else { return }
    queue(.hostPointer, id: id, SwitchRequest(on: on))
  }

  func input(_ operation: Operation, id: String, fields: some Encodable & Sendable = NoFields()) {
    guard !closing, manager != nil, !unavailable(id: id),
      let status = machine(id: id)?.state.status, status == .running || status == .paused
    else { return }
    if operation == .ves {
      Task {
        do { let _: Empty = try await send(operation, id: id, fields, as: Empty.self) } catch {
          controlErrors[id] = error.localizedDescription
        }
      }
    } else {
      queue(operation, id: id, fields)
    }
  }

  func release(id: String) {
    guard !closing, manager != nil, machine(id: id) != nil else { return }
    queue(.release, id: id)
  }

  /// Puts an input request in machine `id`'s queue, which takes it without waiting.
  private func queue(_ operation: Operation, id: String, _ fields: some Encodable = NoFields()) {
    do {
      try manager?.input(
        Codec.encode(ManagerRequest(operation: operation, id: id, fields: fields)))
    } catch {
      controlErrors[id] = error.localizedDescription
    }
  }

  func selectMedia(_ files: [SelectedFile], images: [String], floppies: [String]) async throws
    -> MediaSelection
  {
    try await send(
      .inspectMedia,
      InspectMediaRequest(paths: files.map { $0.url.path }, images: images, floppies: floppies),
      as: MediaSelection.self)
  }

  func shutdown(completion: @escaping @MainActor () -> Void) {
    guard !closing else { return }
    // A guest's windows stop following it once the app stops reading state,
    // so its consoles show what it asks while it shuts down.
    for id in Array(seamless.keys) { setSeamless(false, id: id) }
    closing = true
    stateTask?.cancel()
    statePending = false
    previews.stop()
    Task {
      // The display stays live while the guests shut down, so that a guest
      // that takes its time or asks for something shows it.
      let _: Empty? = try? await send(.shutdown, as: Empty.self)
      frameTask?.cancel()
      framesPending = false
      manager = nil
      completion()
    }
  }
}
