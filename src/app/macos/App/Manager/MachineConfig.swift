import Foundation

enum Guest: String, Codable, CaseIterable, Sendable {
  case windows = "windows"
  case linux
  case blackberry10 = "blackberry_10"
  case other
  var name: String {
    switch self {
    case .windows: "Windows"
    case .linux: "Linux"
    case .blackberry10: "BlackBerry 10"
    case .other: L10n.other.text
    }
  }
  var symbol: String { self == .blackberry10 ? "iphone.gen1" : "desktopcomputer" }
  var minimumDisplaySize: CGSize {
    self == .windows ? CGSize(width: 800, height: 600) : CGSize(width: 1, height: 1)
  }
}

enum BlackBerryDevice: String, Codable, Sendable {
  case allTouch1280x768 = "all_touch_1280x768"
  case keyboard720x720 = "keyboard_720x720"
  case allTouch1280x720 = "all_touch_1280x720"
  case keyboard1440x1440 = "keyboard_1440x1440"
  case classic720x720 = "classic_720x720"

  var label: String {
    switch self {
    case .allTouch1280x768: L10n.allTouchDevice("1280 × 768").text
    case .keyboard720x720: L10n.keyboardDevice("720 × 720").text
    case .allTouch1280x720: L10n.allTouchDevice("1280 × 720").text
    case .keyboard1440x1440: L10n.keyboardDevice("1440 × 1440").text
    case .classic720x720: L10n.classicDevice("720 × 720").text
    }
  }
}

enum Transport: String, Codable, CaseIterable, Sendable { case tcp, udp }

enum Architecture: String, Codable, Sendable {
  case x86
  case x64 = "x86_64"
  case arm64 = "aarch64"
  var name: String {
    switch self {
    case .x86: "x86"
    case .x64: "x86-64"
    case .arm64: "Arm64"
    }
  }
  /// The Mac's own architecture, whatever the app runs as: Apple silicon's even under Rosetta.
  static let host: Architecture = {
    var arm64: Int32 = 0
    var size = MemoryLayout<Int32>.size
    let found = sysctlbyname("hw.optional.arm64", &arm64, &size, nil, 0) == 0
    return found && arm64 == 1 ? .arm64 : .x64
  }()
}

enum Chipset: String, Codable, Sendable {
  case i440fx, q35, virt
  var name: String {
    switch self {
    case .i440fx: "i440FX"
    case .q35: "Q35"
    case .virt: "Thufur Virt"
    }
  }
}

enum SoundCard: String, Codable, Sendable {
  case ac97, hda, es1371
  var name: String {
    switch self {
    case .ac97: "AC97"
    case .hda: "Intel HD Audio"
    case .es1371: "Ensoniq AudioPCI"
    }
  }
}

enum NetworkAdapter: String, Codable, Sendable {
  case vmxnet3, rtl8139, pcnet
  var name: String {
    switch self {
    case .vmxnet3: "VMware VMXNET3"
    case .rtl8139: "Realtek RTL8139"
    case .pcnet: "AMD PCnet"
    }
  }
}

/// What a machine may carry: every model of the catalog, and the ones the guest has drivers for,
/// each list's default first.
struct GuestCapabilities: Decodable, Sendable {
  var blackberryDevices: [BlackBerryDevice]
  var architectures: [Architecture]
  var chipsets: [Chipset]
  var guestToolsArchitectures: [Architecture]
  var soundCards: [SoundCard]
  /// The sound cards that record from the Mac's sound input.
  var recordingSoundCards: [SoundCard]
  var networkAdapters: [NetworkAdapter]
  var disks: [DiskLimit]
  var boards: [Board]
  var recommended: Recommended

  struct DiskLimit: Decodable, Sendable {
    var chipset: Chipset
    var disks: Int
  }

  struct Board: Decodable, Sendable {
    var architecture: Architecture
    /// The guest's chipsets for the architecture, the default first.
    var chipsets: [Chipset]
    var uefiChipsets: [Chipset]
    var bios: Bool
  }

  struct Recommended: Decodable, Sendable {
    var soundCards: [SoundCard]
    var networkAdapters: [Adapters]
  }

  struct Adapters: Decodable, Sendable {
    var architecture: Architecture
    var adapters: [NetworkAdapter]
  }

  func diskLimit(_ chipset: Chipset) -> Int {
    disks.first { $0.chipset == chipset }?.disks ?? 0
  }

  func board(_ architecture: Architecture) -> Board? {
    boards.first { $0.architecture == architecture }
  }

  func recommendedAdapters(_ architecture: Architecture) -> [NetworkAdapter] {
    recommended.networkAdapters.first { $0.architecture == architecture }?.adapters ?? []
  }
}

struct PortMapping: Codable, Identifiable, Sendable {
  var id = UUID()
  var `protocol`: Transport
  var hostPort: Int
  var guestPort: Int
  enum CodingKeys: String, CodingKey { case `protocol`, hostPort, guestPort }
}

struct VMConfig: Codable, Sendable {
  var id: String
  var name: String
  var guest: GuestConfig
  var hardware: HardwareConfig
  var boot: BootConfig
  var graphics: GraphicsConfig
  var audio: AudioConfig
  var network: NetworkConfig
  var storage: StorageConfig
  var sharing: SharingConfig
  var tools: ToolsConfig
  /// The idle pause, when the machine has one; the manager leaves the key out
  /// while it is off.
  var power: PowerConfig?
  /// Whether Thufur Tools, or VMware Tools through the backdoor port, can
  /// serve the guest: every system but BlackBerry 10.
  var supportsIntegration: Bool { guest.kind != .blackberry10 }
  var supportsAdapterIdentity: Bool {
    hardware.architecture == .arm64
      || (guest.kind == .windows && hardware.architecture == .x64 && hardware.chipset == .q35
        && boot.uefi)
  }
  var svga3: Bool {
    hardware.architecture == .arm64 || (supportsAdapterIdentity && graphics.identity == .thufur)
  }
  var automaticallyAdjustsResolution: Bool {
    supportsIntegration && graphics.enabled && graphics.autoResize
  }
}

struct SharingConfig: Codable, Equatable, Sendable {
  var enabled: Bool
  var entries: [SharedEntry]

  /// Shares `paths` read-only, after the items already shared, each once.
  mutating func add(_ paths: [String]) {
    for path in paths where !entries.contains(where: { $0.path == path }) {
      entries.append(SharedEntry(path: path, writable: false))
    }
  }
}

struct ToolsConfig: Codable, Sendable {
  var clipboard: ClipboardMode
  /// Whether agents and the command line may run programs in the guest.
  var commands: Bool
}

/// When a machine pauses itself after a stretch without host input.
struct PowerConfig: Codable, Equatable, Sendable {
  /// Minutes without keyboard or mouse input before the machine pauses; 0
  /// keeps it running, and absent follows the default: one minute, or none
  /// while agents may use the machine.
  var pauseAfterIdleMinutes: Int?
}

enum ClipboardMode: String, CaseIterable, Codable, Identifiable, Sendable {
  case off
  case toGuest = "to_guest"
  case toHost = "to_host"
  case both
  var id: Self { self }
  var label: String {
    switch self {
    case .off: L10n.clipboardOff.text
    case .toGuest: L10n.clipboardToGuest.text
    case .toHost: L10n.clipboardToHost.text
    case .both: L10n.clipboardBoth.text
    }
  }
}

struct SharedEntry: Codable, Equatable, Identifiable, Sendable {
  var path: String
  var writable: Bool
  var id: String { path }
  var name: String { URL(fileURLWithPath: path).lastPathComponent }
  var isAvailable: Bool { FileManager.default.isReadableFile(atPath: path) }
}

struct GuestConfig: Codable, Sendable {
  var kind: Guest
  var blackberryDevice: BlackBerryDevice?
}

struct HardwareConfig: Codable, Sendable {
  var architecture: Architecture
  var chipset: Chipset
  var cpus: Int
  var memory: Int
  var tpm: Bool
  /// Whether the guest finds a serial port; `config.toml` alone chooses, and the app only keeps
  /// it.
  var serial: Bool
}

enum Firmware: String, Codable, Sendable { case uefi, bios }

struct BootConfig: Codable, Sendable {
  var firmware: Firmware
  var secureBoot: Bool
  var uefi: Bool {
    get { firmware == .uefi }
    set { firmware = newValue ? .uefi : .bios }
  }
}

struct AudioConfig: Codable, Sendable {
  var enabled: Bool
  var input: Bool
  /// The sound card, when not the guest's default.
  var model: SoundCard?
}

struct GraphicsConfig: Codable, Sendable {
  var enabled: Bool
  /// The graphics memory in MiB; automatic when absent.
  var memory: Int?
  var autoResize: Bool
  var identity: AdapterIdentity
}

enum AdapterIdentity: String, Codable, CaseIterable, Sendable {
  case automatic, thufur
  var name: String {
    switch self {
    case .automatic: L10n.automatic.text
    case .thufur: "Thufur"
    }
  }
}

struct NetworkConfig: Codable, Sendable {
  var enabled: Bool
  var mode: NetworkMode
  /// The adapter, when not the guest's default on its architecture.
  var model: NetworkAdapter?
  /// The interface a bridged network uses; when absent, the first with a
  /// link in the Mac's service order, followed as that changes.
  var interface: String?
  var portMappings: [PortMapping]
}

enum NetworkMode: String, Codable, Sendable, CaseIterable, Identifiable {
  case nat, bridged
  var id: Self { self }
  var name: L10n {
    switch self {
    case .nat: L10n.networkModeNAT
    case .bridged: L10n.networkModeBridged
    }
  }
}

struct StorageConfig: Codable, Sendable {
  /// The disks as `Disks/NAME`, the optical images as `Images/NAME` and the floppy images as
  /// `Floppies/NAME`, in boot order.
  var media: [String]
}

struct Preset: Decodable, Sendable {
  var capabilities: GuestCapabilities
  var config: VMConfig?
  var memoryMin: Int
  var memoryMax: Int
  var cpuMax: Int
  /// The sizes of a disk the app makes or grows, and a new machine's, in MiB.
  var diskMinMib: Int
  var diskMaxMib: Int
  var diskDefaultMib: Int?
  var portMappingMax: Int
  var bridgeInterfaces: [String]
  struct GraphicsMax: Decodable, Sendable {
    var svga2: Int
    var svga3: Int
  }
  var graphicsMax: GraphicsMax
  var graphicsStep: Int

  /// `hardware` within what the guest takes and this Mac has.
  func fit(_ hardware: inout HardwareConfig) {
    hardware.cpus = min(max(hardware.cpus, 1), cpuMax)
    hardware.memory = min(max(hardware.memory, memoryMin), memoryMax)
  }
}
