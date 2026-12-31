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
  var autoResizeDisplayActive: Bool {
    config.automaticallyAdjustsResolution
      && (state.nativeDisplayActive && state.tools?.resolution == true
        || state.vmwareTools?.resolution == true)
  }
  /// Only Windows on Arm uses Thufur's display driver; a non-starting driver
  /// indicates a protocol mismatch.
  var toolsNeedUpdate: Bool {
    state.toolsOutdated
      || (config.guest.kind == .windows && config.hardware.architecture == .arm64
        && state.tools != nil && !state.nativeDisplayActive)
  }
}

struct GuestNotification: Decodable, Sendable {
  let machine: String
  let title: String
  let body: String
}

struct Library: Decodable, Sendable {
  var notifications: Bool
  var machines: [Machine]
  var unavailable: [UnavailableMachine]
  var transfers: [String: TransferProgress]
}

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
  var asleep: Bool
  var ports: [AssignedPort]
  var pid: Int?
  var saveReady: Bool
  var saveGeneration: UInt64
  var vesReady: Bool
  var usb: [AttachedUSBDevice]
  var tools: ThufurTools?
  var toolsOutdated: Bool
  var vmwareTools: VMwareTools?
  var guestAddress: String? { tools?.addresses.first ?? vmwareTools?.address }
  /// A guest drag ready to leave the console, by the token
  /// `thufur_desktop_drag_out` takes.
  var guestDrag: UInt64?
  var seamless: Bool
  var pointerHeld: GuestHold?
  /// When false, the console captures the pointer on click and sends relative motion.
  var absolutePointer: Bool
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
  var resolution: Bool
  var folders: Bool
}

struct VMwareTools: Decodable, Equatable, Sendable {
  var description: String?
  var system: String?
  var hostName: String?
  var address: String?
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
