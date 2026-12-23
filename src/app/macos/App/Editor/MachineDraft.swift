import Foundation

struct MachineDraft {
  var config: VMConfig
  var storage: StorageEdit
  var setup = AutomaticSetup()
  let creating: Bool

  /// `config` as the editor opens it: a new machine has no name of its own yet and makes each disk
  /// its template names, of the `preset`'s size.
  init(config: VMConfig, creating: Bool, preset: Preset?) {
    self.config = config
    self.creating = creating
    preset?.fit(&self.config.hardware)
    if creating { self.config.name = "" }
    storage = StorageEdit(config: config, creating: creating, diskSize: preset?.diskDefaultMib)
  }

  init(config: VMConfig, storage: StorageEdit, setup: AutomaticSetup, creating: Bool) {
    self.config = config
    self.storage = storage
    self.setup = setup
    self.creating = creating
  }

  var usesAutomaticSetup: Bool {
    creating && config.guest.kind == .windows && storage.hasNewDisk && setup.enabled
  }

  var displayName: String {
    config.name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
      ? config.guest.kind.name : config.name
  }

  var saved: VMConfig {
    var saved = config
    saved.name = displayName
    saved.storage.media = storage.devices.map(\.id.entry)
    return saved
  }
}
