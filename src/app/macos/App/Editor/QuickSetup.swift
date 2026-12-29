import AppKit
import SwiftUI

struct QuickSetup: View {
  @ObservedObject var model: AppModel
  let image: ChosenImage
  @State private var guest: Guest
  @State private var architecture: Architecture
  @State private var name = ""
  @State private var hardware: HardwareConfig?
  /// Disk size in GB.
  @State private var diskSize: Decimal?
  @State private var setup = AutomaticSetup()
  @State private var saving = false
  @State private var error: String?
  @State private var selected: VMConfig?

  /// Other uses the Windows defaults because it has no preset.
  init(model: AppModel, image: ChosenImage) {
    self.model = model
    self.image = image
    let guest = image.disc?.system?.guest ?? .other
    _guest = State(initialValue: guest)
    _architecture = State(initialValue: image.disc?.system?.architectures.first ?? .host)
    let windows = model.presets[.windows]
    _hardware = State(initialValue: (model.presets[guest]?.config ?? windows?.config)?.hardware)
    let size = model.presets[guest]?.diskDefaultMib ?? windows?.diskDefaultMib
    _diskSize = State(initialValue: size.map { DiskSize.gigabytes(mib: $0) })
  }

  private var preset: Preset? { model.presets[guest] }

  /// Prefer the host architecture to avoid emulation.
  private var architectures: [Architecture] {
    let offered = preset?.capabilities.architectures ?? []
    return ([.host] + [.arm64, .x64, .x86].filter { $0 != .host }).filter(offered.contains)
  }

  private var effectiveArchitecture: Architecture? {
    architectures.contains(architecture) ? architecture : architectures.first
  }

  private func select() {
    guard var config = preset?.config ?? model.presets[.windows]?.config else {
      selected = nil
      return
    }
    config.guest.kind = guest
    if let effectiveArchitecture, guest != .blackberry10 {
      do {
        config = try model.select(
          effectiveArchitecture, in: config, uefi: effectiveArchitecture != .x86)
      } catch {
        self.error = error.localizedDescription
        selected = nil
        return
      }
    }
    selected = config
  }

  private var draft: MachineDraft? {
    guard let preset, var config = selected else { return nil }
    if let hardware {
      config.hardware.cpus = hardware.cpus
      config.hardware.memory = hardware.memory
      preset.fit(&config.hardware)
    }
    config.name = name
    let storage = StorageEdit(
      config: config, creating: true, diskSize: diskSize.map { DiskSize.mib(gigabytes: $0) })
    var draft = MachineDraft(config: config, storage: storage, setup: setup, creating: true)
    if let disc = image.disc {
      _ = draft.storage.add(
        [image.file], disks: [], images: [disc], floppies: [], limit: 0)
    } else {
      draft.storage.remove(Set(draft.storage.disks.map(\.device)))
      _ = draft.storage.add(
        [image.file], disks: [0], images: [], floppies: [],
        limit: preset.capabilities.diskLimit(config.hardware.chipset))
    }
    return draft
  }

  var body: some View {
    VStack(spacing: 0) {
      settings.disabled(saving)
      Divider()
      EditorActions(
        model: model, draft: guest == .blackberry10 ? nil : draft, preset: preset,
        sharingFiles: [], saving: $saving, error: $error)
    }
    .frame(width: 560, height: 600)
    .errorAlert($error)
    .onAppear(perform: select)
    .onChange(of: guest) { select() }
    .onChange(of: effectiveArchitecture) { select() }
    .interactiveDismissDisabled(saving)
  }

  private var settings: some View {
    Form {
      Section {
        Label {
          Text(image.file.url.lastPathComponent).lineLimit(1).truncationMode(.middle)
        } icon: {
          Image(nsImage: NSWorkspace.shared.icon(forFile: image.file.url.path))
            .resizable().frame(width: 32, height: 32)
        }
        TextField(L10n.name.text, text: $name, prompt: Text(guest.name))
      }
      Section {
        Picker(L10n.operatingSystem.text, selection: $guest) {
          ForEach(Guest.allCases, id: \.self) { Text($0.name).tag($0) }
        }
        if architectures.count > 1 {
          Picker(
            L10n.architecture.text,
            selection: Binding(get: { effectiveArchitecture ?? .host }, set: { architecture = $0 })
          ) {
            ForEach(architectures, id: \.self) { Text($0.name).tag($0) }
          }
        }
      } footer: {
        if guest == .blackberry10 {
          Text(L10n.customSetupNeeded.text)
        } else if let effectiveArchitecture, effectiveArchitecture != .host {
          Text(L10n.emulatedArchitecture.text)
        }
      }
      if let preset, let hardware {
        Section {
          ProcessorsAndMemory(
            hardware: Binding(get: { hardware }, set: { self.hardware = $0 }), preset: preset)
          if draft?.storage.hasNewDisk == true {
            DiskSizeField(title: L10n.diskSize.text, size: $diskSize)
          }
        }
      }
      if guest == .windows {
        AutomaticSetupSection(setup: $setup, hasNewDisk: draft?.storage.hasNewDisk == true)
      }
    }
    .formStyle(.grouped)
  }
}

struct ChosenImage {
  let file: SelectedFile
  let disc: MediaSelection.Image?
}
