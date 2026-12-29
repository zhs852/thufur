import SwiftUI
import SystemConfiguration

struct VMEditor: View {
  @ObservedObject var model: AppModel
  @Environment(\.openWindow) private var openWindow
  @Environment(\.dismissWindow) private var dismissWindow
  @State private var config: VMConfig
  @State private var section: EditorSection? = .general
  @State private var storage: StorageEdit
  @State private var sharingID = UUID().uuidString
  @State private var sharingFiles: [SelectedFile] = []
  @State private var saving = false
  @State private var error: String?
  @State private var setup: AutomaticSetup
  let creating: Bool

  init(model: AppModel, draft: MachineDraft) {
    self.model = model
    creating = draft.creating
    _config = State(initialValue: draft.config)
    _storage = State(initialValue: draft.storage)
    _setup = State(initialValue: draft.setup)
  }

  private var preset: Preset? { model.presets[config.guest.kind] }
  private var capabilities: GuestCapabilities? { preset?.capabilities }
  private var board: GuestCapabilities.Board? { capabilities?.board(config.hardware.architecture) }
  private var supportsUEFI: Bool { board?.uefiChipsets.contains(config.hardware.chipset) == true }
  private var sections: [EditorSection] {
    EditorSection.allCases.filter { $0 != .integration || config.supportsIntegration }
  }
  var body: some View {
    VStack(spacing: 0) {
      HStack(spacing: 0) {
        List(sections, selection: $section) { section in
          Label(section.label, systemImage: section.symbol).tag(section)
        }
        .listStyle(.sidebar)
        .frame(width: 170)
        .accessibilityIdentifier("editor-sidebar")
        .disabled(saving)
        Divider()
        VStack(alignment: .leading, spacing: 0) {
          Text((section ?? .general).label).font(.title2.bold())
            .padding(.horizontal, 24).padding(.top, 20)
          if let subtitle = (section ?? .general).subtitle {
            Text(subtitle).font(.subheadline).foregroundStyle(.secondary)
              .padding(.horizontal, 24).padding(.top, 2)
          }
          Form {
            switch section ?? .general {
            case .general: general
            case .hardware: hardware
            case .display: display
            case .audio: audio
            case .storage:
              if let preset {
                StorageEditor(
                  model: model, storage: $storage, error: $error,
                  id: creating ? nil : config.id, creating: creating,
                  diskRange: preset.diskMinMib...preset.diskMaxMib,
                  diskLimit: preset.capabilities.diskLimit(config.hardware.chipset),
                  floppies: config.hardware.architecture != .arm64 && !config.boot.uefi)
              }
            case .network: network
            case .integration: integration
            case .power: power
            }
          }.formStyle(.grouped)
            .contentMargins(.top, 0, for: .scrollContent)
            .disabled(saving)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
      }
      Divider()
      EditorActions(
        model: model, draft: draft, preset: preset, sharingFiles: sharingFiles,
        saving: $saving, error: $error)
    }.frame(width: 760, height: 520)
      .errorAlert($error)
      .interactiveDismissDisabled(saving)
      .disabled(model.sharingDraft?.id == sharingID)
      .onDisappear {
        dismissWindow(id: "file-sharing", value: sharingID)
        if model.sharingDraft?.id == sharingID { model.sharingDraft = nil }
      }
      .onChange(of: supportsUEFI, initial: true) { _, supported in
        if !supported {
          config.boot.uefi = false
          config.boot.secureBoot = false
        }
      }
      .onChange(of: config.boot.uefi) { _, enabled in
        if !enabled { config.boot.secureBoot = false }
      }
      .onChange(of: config.svga3) { fitGraphicsMemory() }
  }

  private var draft: MachineDraft {
    MachineDraft(config: config, storage: storage, setup: setup, creating: creating)
  }
  private var offersAutomaticSetup: Bool { creating && config.guest.kind == .windows }

  private var integration: some View {
    Group {
      // The clipboard comes last, beside the footer that describes it.
      Section {
        if config.graphics.enabled {
          Toggle(L10n.autoResizeDisplay.text, isOn: $config.graphics.autoResize)
        }
        Picker(L10n.clipboard.text, selection: $config.tools.clipboard) {
          ForEach(ClipboardMode.allCases) { Text($0.label).tag($0) }
        }
      } header: {
        Text(L10n.integrationDesktop.text)
      } footer: {
        Text(L10n.clipboardDescription.text)
      }
      // Thufur Tools share the items, so only their machines share.
      if model.supportsGuestTools(config) {
        Section {
          LabeledContent(L10n.fileSharing.text) {
            HStack(spacing: 10) {
              if config.sharing.enabled {
                Button {
                  model.sharingDraft = FileSharingDraft(
                    id: sharingID, name: draft.displayName,
                    config: $config.sharing, files: $sharingFiles)
                  openWindow(id: "file-sharing", value: sharingID)
                } label: {
                  Image(systemName: "folder")
                }
                .buttonStyle(.borderless)
                .foregroundStyle(.secondary)
                .help(L10n.chooseSharedItems.text)
                .accessibilityLabel(L10n.chooseSharedItems.text)
              }
              Toggle(
                L10n.fileSharing.text,
                isOn: Binding(
                  get: { config.sharing.enabled },
                  set: { enabled in
                    let machine = model.machine(id: config.id)
                    if enabled, let machine, model.toolsLackFileSharing(machine) { return }
                    config.sharing.enabled = enabled
                  })
              )
              .labelsHidden()
              .toggleStyle(.switch)
            }
          }
        } footer: {
          Text(L10n.fileSharingDescription.text)
        }
      }
      Section {
        Toggle(L10n.allowCommands.text, isOn: $config.tools.commands)
      } header: {
        Text(L10n.integrationAutomation.text)
      } footer: {
        Text(L10n.allowCommandsDescription.text)
      }
    }
  }

  private var general: some View {
    Group {
      generalSection
      if let capabilities, !capabilities.blackberryDevices.isEmpty {
        Section(Guest.blackberry10.name) {
          Picker(L10n.deviceType.text, selection: $config.guest.blackberryDevice) {
            ForEach(capabilities.blackberryDevices, id: \.self) { device in
              Text(device.label).tag(Optional(device))
            }
          }.accessibilityIdentifier("blackberry-device-type")
        }
      }
      if offersAutomaticSetup {
        AutomaticSetupSection(setup: $setup, hasNewDisk: storage.hasNewDisk)
      }
    }
  }

  private var generalSection: some View {
    Section {
      TextField(L10n.name.text, text: $config.name, prompt: Text(config.guest.kind.name))
      Picker(L10n.operatingSystem.text, selection: $config.guest.kind) {
        ForEach(Guest.allCases, id: \.self) { Text($0.name).tag($0) }
      }
      .onChange(of: config.guest.kind) { _, guest in
        guard let preset = model.presets[guest] else { return }
        let name = config.name
        let id = config.id
        let media = config.storage
        let shared = config.sharing
        let tools = config.tools
        let power = config.power
        let hardware = config.hardware
        let graphics = config.graphics
        if let recommended = preset.config {
          config = recommended
          config.id = id
          config.storage = media
          config.sharing = shared
          config.tools = tools
          config.power = power
        } else {
          config.guest.blackberryDevice = nil
          do {
            config = try model.dropUnrecommended(in: config)
          } catch {
            self.error = error.localizedDescription
          }
        }
        config.hardware.memory = hardware.memory
        config.hardware.cpus = hardware.cpus
        preset.fit(&config.hardware)
        config.name = name
        config.graphics = graphics
        fitGraphicsMemory()
      }
    }
  }

  private var power: some View {
    IdlePauseSection(
      minutes: Binding(
        get: { config.power?.pauseAfterIdleMinutes },
        set: { minutes in
          config.power = minutes.map { PowerConfig(pauseAfterIdleMinutes: $0) }
        }),
      defaultMinutes: model.agents.enabled ? 0 : IdlePauseSection.unsetMinutes)
  }

  private var hardware: some View {
    Group {
      Section {
        if let preset { ProcessorsAndMemory(hardware: $config.hardware, preset: preset) }
      }
      if let capabilities,
        capabilities.architectures.count > 1 || capabilities.chipsets.count > 1
      {
        Section {
          Picker(
            L10n.architecture.text,
            selection: Binding(
              get: { config.hardware.architecture },
              set: { architecture in
                do {
                  config = try model.select(architecture, in: config)
                } catch {
                  self.error = error.localizedDescription
                }
              }
            )
          ) {
            ForEach(capabilities.architectures, id: \.self) { Text($0.name).tag($0) }
          }
          Picker(L10n.chipset.text, selection: $config.hardware.chipset) {
            ForEach(board?.chipsets ?? [], id: \.self) { Text($0.name).tag($0) }
          }
        } footer: {
          if config.hardware.architecture != .host { Text(L10n.emulatedArchitecture.text) }
        }
      }
      Section {
        if supportsUEFI {
          Toggle(L10n.uefi.text, isOn: $config.boot.uefi).toggleStyle(.switch)
            .disabled(board?.bios == false)
          Toggle(L10n.secureBoot.text, isOn: $config.boot.secureBoot).toggleStyle(.switch)
            .disabled(!config.boot.uefi)
        }
        Toggle(L10n.tpm.text, isOn: $config.hardware.tpm).toggleStyle(.switch)
      }
    }
  }

  /// A choice among the catalog's models: the recommended ones first, under their header, the
  /// first of them the default, then the rest.
  private func choice<Device: Hashable>(
    _ label: L10n, _ chosen: Binding<Device?>, _ recommended: [Device], _ catalog: [Device],
    name: @escaping (Device) -> String
  ) -> some View {
    let others = catalog.filter { !recommended.contains($0) }
    return Group {
      if let first = recommended.first, recommended.count + others.count > 1 {
        Picker(
          label.text,
          selection: Binding(
            get: { chosen.wrappedValue ?? first }, set: { chosen.wrappedValue = $0 })
        ) {
          Section(L10n.recommended.text) {
            ForEach(recommended, id: \.self) { Text(name($0)).tag($0) }
          }
          if !others.isEmpty {
            Section {
              ForEach(others, id: \.self) { Text(name($0)).tag($0) }
            }
          }
        }
      }
    }
  }

  private var audio: some View {
    Group {
      Section {
        Toggle(L10n.audio.text, isOn: $config.audio.enabled)
        if config.audio.enabled, let capabilities {
          choice(
            L10n.soundCard, $config.audio.model, capabilities.recommended.soundCards,
            capabilities.soundCards, name: \.name)
        }
      }
      if config.audio.enabled, records {
        Section {
          Toggle(L10n.microphone.text, isOn: $config.audio.input)
        } header: {
          Text(L10n.input.text)
        } footer: {
          Text(L10n.microphoneDescription.text)
        }
      }
    }
    // A card that cannot record takes no sound input.
    .onChange(of: records) { _, records in
      if !records { config.audio.input = false }
    }
  }

  private var soundCard: SoundCard? {
    config.audio.model ?? capabilities?.recommended.soundCards.first
  }

  private var records: Bool {
    soundCard.map { capabilities?.recordingSoundCards.contains($0) == true } ?? false
  }

  private func graphicsMaximum(_ preset: Preset) -> Int {
    config.svga3 ? preset.graphicsMax.svga3 : preset.graphicsMax.svga2
  }

  private func fitGraphicsMemory() {
    if let preset, let memory = config.graphics.memory, memory > graphicsMaximum(preset) {
      config.graphics.memory = nil
    }
  }

  private var display: some View {
    Group {
      Section {
        Toggle(L10n.displayAdapter.text, isOn: $config.graphics.enabled)
      } footer: {
        Text(L10n.displayAdapterDescription.text)
      }
      if config.graphics.enabled {
        Section {
          if let preset {
            IntegerSlider(
              L10n.videoMemory.text,
              value: Binding(
                get: { config.graphics.memory ?? 0 },
                set: { config.graphics.memory = $0 == 0 ? nil : $0 }),
              range: 0...graphicsMaximum(preset),
              step: preset.graphicsStep, format: VMFormat.memory, zeroLabel: L10n.automatic.text)
          }
          if config.supportsAdapterIdentity {
            Picker(L10n.adapterIdentity.text, selection: $config.graphics.identity) {
              ForEach(AdapterIdentity.allCases, id: \.self) { Text($0.name).tag($0) }
            }
          }
        } header: {
          Text(L10n.graphics.text)
        }
      }
    }
  }

  /// The Mac's interfaces, with one the machine names that is absent now.
  private var bridgeInterfaces: [String] {
    let available = preset?.bridgeInterfaces ?? []
    guard let chosen = config.network.interface, !available.contains(chosen) else {
      return available
    }
    return available + [chosen]
  }

  private var network: some View {
    Group {
      Section {
        Toggle(L10n.network.text, isOn: $config.network.enabled)
          .onChange(of: config.network.enabled) { _, enabled in
            if !enabled {
              config.network.portMappings = []
            }
          }
        if config.network.enabled, let capabilities {
          choice(
            L10n.networkAdapter, $config.network.model,
            capabilities.recommendedAdapters(config.hardware.architecture),
            capabilities.networkAdapters, name: \.name)
        }
      }
      if config.network.enabled {
        Section {
          Picker(L10n.networkMode.text, selection: $config.network.mode) {
            ForEach(NetworkMode.allCases) { mode in
              Text(mode.name).tag(mode)
                .disabled(mode == .bridged && !Entitlements.bridgedNetworking)
            }
          }
          .onChange(of: config.network.mode) { _, mode in
            switch mode {
            case .nat: config.network.interface = nil
            case .bridged: config.network.portMappings = []
            }
          }
          if config.network.mode == .bridged {
            Picker(L10n.networkInterface.text, selection: $config.network.interface) {
              Text(L10n.automatic).tag(String?.none)
              ForEach(bridgeInterfaces, id: \.self) { name in
                Text(BridgeInterface.label(name)).tag(String?.some(name))
              }
            }
          }
        } footer: {
          if !Entitlements.bridgedNetworking {
            Text(L10n.networkModeBridgedNotPermitted.text)
          } else if config.network.mode == .bridged {
            Text(L10n.networkModeBridgedDescription.text)
          }
        }
      }
      if config.network.enabled, config.network.mode == .nat, let preset {
        Section(L10n.ports.text) {
          PortMappingList(mappings: $config.network.portMappings, maximum: preset.portMappingMax)
        }
      }
    }
  }
}

struct EditorActions: View {
  @ObservedObject var model: AppModel
  let draft: MachineDraft?
  let preset: Preset?
  let sharingFiles: [SelectedFile]
  @Binding var saving: Bool
  @Binding var error: String?
  @Environment(\.dismiss) private var dismiss

  private var canSave: Bool {
    guard let draft, let preset else { return false }
    return draft.storage.canSave(diskRange: preset.diskMinMib...preset.diskMaxMib)
      && (!draft.usesAutomaticSetup || draft.setup.isValid)
  }

  var body: some View {
    let id = draft?.config.id ?? ""
    HStack {
      Button(L10n.cancel.text) {
        if saving { model.cancelTransfer(id: id) } else { dismiss() }
      }
      .keyboardShortcut(.cancelAction)
      .disabled(saving && !model.canCancelTransfer(id: id))
      Spacer()
      if saving { TransferIndicator(progress: model.transfers[id]) }
      Button(draft?.creating == false ? L10n.save.text : L10n.create.text, action: save)
        .buttonStyle(.borderedProminent).keyboardShortcut(.defaultAction)
        .disabled(saving || !canSave)
    }.padding(20)
  }

  private func save() {
    guard let draft else { return }
    saving = true
    error = nil
    Task {
      defer { withExtendedLifetime((draft, sharingFiles)) {} }
      do {
        try await model.save(draft, sharingFiles: sharingFiles)
        model.sheet = nil
      } catch is CancellationError {
        saving = false
      } catch {
        self.error = error.localizedDescription
        saving = false
      }
    }
  }
}

private enum EditorSection: String, CaseIterable, Identifiable {
  case general, hardware, display, storage, audio, network, integration, power
  var id: Self { self }
  var label: String {
    switch self {
    case .general: L10n.general.text
    case .hardware: L10n.hardware.text
    case .display: L10n.display.text
    case .storage: L10n.storage.text
    case .audio: L10n.audio.text
    case .network: L10n.network.text
    case .integration: L10n.integration.text
    case .power: L10n.power.text
    }
  }
  var subtitle: String? {
    switch self {
    case .integration: L10n.integrationDescription.text
    case .power: L10n.powerDescription.text
    default: nil
    }
  }
  var symbol: String {
    switch self {
    case .general: "gearshape"
    case .hardware: "cpu"
    case .display: "display"
    case .storage: "internaldrive"
    case .audio: "speaker.wave.2"
    case .network: "network"
    case .integration: "sparkles"
    case .power: "power"
    }
  }
}

private enum BridgeInterface {
  static func label(_ name: String) -> String {
    let interfaces = SCNetworkInterfaceCopyAll() as? [SCNetworkInterface] ?? []
    let display = interfaces.first { SCNetworkInterfaceGetBSDName($0) as String? == name }
      .flatMap { SCNetworkInterfaceGetLocalizedDisplayName($0) as String? }
    return display.map { "\($0) (\(name))" } ?? name
  }
}
