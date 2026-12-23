import Foundation

enum Operation: String, Encodable {
  case peripherals, sharing
  case changeMedia = "change_media"
  case usbAttach = "usb_attach"
  case usbDetach = "usb_detach"
  case usbDevices = "usb_devices"
  case select
  case dropUnrecommended = "drop_unrecommended"
  case list, desktop, preset, create, open, reload, relink, duplicate, move, cancel, unlink, update
  case delete
  case diskInfo = "disk_info"
  case displayInfo = "display_info"
  case inspectMedia = "inspect_media"
  case start, pause, resume, stop, restart, key, pointer, wheel, release, shutdown, ves, logs, focus
  case drag, seamless, window, media, artwork, applications, launch
  case windowIcons = "window_icons"
  case tray
  case trayClick = "tray_click"
  case trayDismiss = "tray_dismiss"
  case hostPointer = "host_pointer"
  case clearLogs = "clear_logs"
  case readLog = "read_log"
  case exportLog = "export_log"
  case forceStop = "force_stop"
  case saveState = "save_state"
  case commitState = "commit_state"
  case cancelState = "cancel_state"
  case waitSaved = "wait_saved"
  case discardState = "discard_state"
  case restore, snapshots
  case createSnapshot = "create_snapshot"
  case restoreSnapshot = "restore_snapshot"
  case renameSnapshot = "rename_snapshot"
  case deleteSnapshot = "delete_snapshot"
  case agents
  case agentStatus = "agent_status"
  case disconnectAgent = "disconnect_agent"
}

enum Codec {
  static func encode<T: Encodable>(_ value: T) throws -> Data {
    let encoder = JSONEncoder()
    encoder.keyEncodingStrategy = .convertToSnakeCase
    return try encoder.encode(value)
  }
  static func decode<T: Decodable>(_ type: T.Type, from data: Data) throws -> T {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    return try decoder.decode(type, from: data)
  }
}

struct ManagerRequest<Fields: Encodable>: Encodable {
  var operation: Operation
  var id: String?
  var fields: Fields
  private enum CodingKeys: CodingKey { case operation, id }
  func encode(to encoder: any Encoder) throws {
    var container = encoder.container(keyedBy: CodingKeys.self)
    try container.encode(operation, forKey: .operation)
    try container.encodeIfPresent(id, forKey: .id)
    try fields.encode(to: encoder)
  }
}

struct NoFields: Encodable, Sendable {}

struct Empty: Decodable, Sendable {}

struct Identity: Decodable, Sendable { var id: String }

/// A package opened where it is: the machine it is, or none when its identity is a machine's
/// that is not available, for the user to call a move or a copy.
struct OpenedPackage: Decodable, Sendable {
  var id: String?
  var linked: Bool?
}

struct MovedPackage: Decodable, Sendable {
  var path: String
  var linked: Bool
}

struct ManagerFailure: LocalizedError, Sendable {
  var message: String
  var errorDescription: String? { message }
}

/// What chosen files hold: disks, optical images with the system each installs, and raw images of
/// a floppy disk's size.
struct MediaSelection: Decodable {
  let disks: [Int]
  let images: [Image]
  let floppies: [Image]
  struct Image: Decodable {
    let index: Int
    let name: String
    var system: InstalledSystem?
  }
}

/// The system an installation disc installs, as far as its files tell: the architectures it boots
/// on, ARM64 first.
struct InstalledSystem: Decodable {
  var guest: Guest?
  var architectures: [Architecture]
}

struct DiskInfo: Decodable, Sendable {
  var size: UInt64
  var allocated: UInt64
}

/// A snapshot of a machine, whose picture only one taken while it ran has.
struct Snapshot: Decodable, Identifiable, Sendable {
  var id: String
  var name: String
  /// Milliseconds since the Unix epoch.
  var created: Double
  var preview: String?
  var date: Date { Date(timeIntervalSince1970: created / 1000) }
}

struct LogSession: Decodable, Identifiable, Sendable {
  var id: String
  var name: String
  var started: Double
  var date: Date { Date(timeIntervalSince1970: started) }
}

struct LogText: Decodable, Sendable {
  var text: String
}
