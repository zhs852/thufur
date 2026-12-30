import Foundation

struct Machine: Decodable, Identifiable, Sendable {
  var config: VMConfig
  var path: String
  var state: VMState
  /// Whether the package is outside the library, opened where it is.
  var linked: Bool
  /// Why it runs on the translator, more slowly than it could.
  var obstacle: String?
  var id: String { config.id }
  /// Whether the guest follows the window's size now: Thufur Tools setting
  /// the size Thufur's display driver offers, or VMware Tools serving
  /// resolutions.
  var autoResizeDisplayActive: Bool {
    config.automaticallyAdjustsResolution
      && (state.nativeDisplayActive && state.tools?.resolution == true
        || state.vmwareTools?.resolution == true)
  }
  /// Whether the guest's Thufur Tools want the version this app carries:
  /// older ones, or a display driver that does not start, as when it speaks
  /// an older protocol than this app. Only Windows on Arm has Thufur's
  /// display driver; other guests keep their own.
  var toolsNeedUpdate: Bool {
    state.toolsOutdated
      || (config.guest.kind == .windows && config.hardware.architecture == .arm64
        && state.tools != nil && !state.nativeDisplayActive)
  }
}

struct Library: Decodable, Sendable {
  var machines: [Machine]
  var unavailable: [UnavailableMachine]
  /// The copies and imports running now, by the machine each makes or changes.
  var transfers: [String: TransferProgress]
}

/// How far a copy or import is, in bytes.
struct TransferProgress: Decodable, Equatable, Sendable {
  var done: UInt64
  var total: UInt64
  var fraction: Double? { total == 0 ? nil : min(1, Double(done) / Double(total)) }
}

struct UnavailableMachine: Decodable, Identifiable, Sendable {
  var path: String
  var error: String
  /// The machine of a package opened elsewhere, which keeps its place while
  /// its disk is not connected.
  var machine: String?
  var id: String { machine ?? path }
  var name: String { URL(fileURLWithPath: path).deletingPathExtension().lastPathComponent }
  /// The disk to connect for a missing package opened from one.
  var message: String {
    let components = URL(fileURLWithPath: path).pathComponents
    if machine != nil, components.count > 2, components[1] == "Volumes",
      !FileManager.default.fileExists(atPath: path)
    {
      return L10n.connectDisk(components[2]).text
    }
    return error
  }

  private enum CodingKeys: String, CodingKey {
    case path, error
    case machine = "id"
  }
}

enum VMStatus: String, Decodable, Sendable {
  case stopped, starting, running, paused, stopping, saving, saved
  var label: String {
    switch self {
    case .stopped: L10n.stopped.text
    case .starting: L10n.starting.text
    case .running: L10n.running.text
    case .paused: L10n.paused.text
    case .stopping: L10n.stopping.text
    case .saving: L10n.savingState.text
    case .saved: L10n.saved.text
    }
  }
  var active: Bool { self != .stopped && self != .saved }
}

struct VMState: Decodable, Sendable {
  var status: VMStatus
  var error: String?
  var displayError: String?
  var nativeDisplayActive: Bool
  /// Whether the guest put the machine to sleep, which a key press, a click or
  /// the power button ends.
  var asleep: Bool
  var ports: [AssignedPort]
  var pid: Int?
  var saveReady: Bool
  var saveGeneration: UInt64
  var vesReady: Bool
  var usb: [AttachedUSBDevice]
  var tools: ThufurTools?
  /// Whether that agent is older than the one the app carries.
  var toolsOutdated: Bool
  var vmwareTools: VMwareTools?
  var guestAddress: String? { tools?.addresses.first ?? vmwareTools?.address }
  /// A guest drag ready to leave the console, by the token
  /// `thufur_desktop_drag_out` takes.
  var guestDrag: UInt64?
  /// Whether the agent lists the guest's windows, for seamless mode.
  var seamless: Bool
  var pointerHeld: GuestHold?
  /// Whether the guest reads the tablet's positions; without, the console
  /// captures the pointer on a click and sends motion.
  var absolutePointer: Bool
  /// The guest's player, and a number that changes with its artwork.
  var media: GuestPlayer?
  var artwork: UInt64
  /// A number that changes with what the guest can open.
  var applications: UInt64
  /// A number that changes with the icons of the guest's windows.
  var windowIcons: UInt64
  /// A number that changes with the guest's notification area.
  var tray: UInt64
  /// A number that changes with each reset of the machine.
  var resets: UInt64
  var canControlVES: Bool {
    vesReady && status == .running
      && ports.contains { $0.protocol == .tcp && $0.guestPort == 11811 }
  }
}

struct AssignedPort: Decodable, Sendable {
  var `protocol`: Transport
  var hostPort: Int
  var guestPort: Int
}

/// A USB device of the Mac's on a virtual machine, by its registry ID.
struct AttachedUSBDevice: Decodable, Equatable, Identifiable, Sendable {
  var id: UInt64
  var name: String
}

struct ThufurTools: Decodable, Equatable, Sendable {
  var system: String
  var version: String
  var hostName: String?
  var addresses: [String]
  /// Whether the agent sets Windows' resolution to the window's size.
  var resolution: Bool
  /// Whether the agent shows the shared items.
  var folders: Bool
}

/// VMware Tools in the guest, as it describes itself and its guest through
/// the backdoor port.
struct VMwareTools: Decodable, Equatable, Sendable {
  var description: String?
  var system: String?
  var hostName: String?
  var address: String?
  /// Whether the tools set the guest's displays to the window's size.
  var resolution: Bool
}

struct PeripheralState: Decodable, Equatable, Sendable {
  var disks: [DiskDevice]
  var images: [String]
  var floppies: [String]
}

struct DiskDevice: Decodable, Equatable, Identifiable, Sendable {
  var device: String
  var image: String?
  var removable: Bool
  var id: String { device }
  var name: String { image.map { URL(fileURLWithPath: $0).lastPathComponent } ?? L10n.none.text }
}
