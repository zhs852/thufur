import Foundation

struct PresetRequest: Encodable, Sendable { var guest: Guest }

struct InspectMediaRequest: Encodable, Sendable {
  var paths: [String]
  var images: [String]
  var floppies: [String]
}

struct DiskInfoRequest: Encodable, Sendable { var disk: String }

/// Only creation takes `setup` and `destination`.
struct SaveRequest: Encodable {
  var config: VMConfig
  var floppies: [ImageSource]
  var disks: [DiskEntry]
  var setup: AutomaticSetup?
  var destination: String?
}

/// A null path keeps the existing floppy image.
struct ImageSource: Encodable {
  var name: String
  var path: String?
  private enum CodingKeys: CodingKey { case name, path }
  func encode(to encoder: any Encoder) throws {
    var container = encoder.container(keyedBy: CodingKeys.self)
    try container.encode(name, forKey: .name)
    try container.encode(path, forKey: .path)
  }
}

/// A null disk source keeps the existing file.
struct DiskEntry: Encodable {
  enum Source: Encodable {
    case `import`(path: String)
    case new(sizeMib: Int)
    case resize(sizeMib: Int)
    private enum CodingKeys: CodingKey { case kind, path, sizeMib }
    func encode(to encoder: any Encoder) throws {
      var container = encoder.container(keyedBy: CodingKeys.self)
      switch self {
      case .import(let path):
        try container.encode("import", forKey: .kind)
        try container.encode(path, forKey: .path)
      case .new(let size):
        try container.encode("new", forKey: .kind)
        try container.encode(size, forKey: .sizeMib)
      case .resize(let size):
        try container.encode("resize", forKey: .kind)
        try container.encode(size, forKey: .sizeMib)
      }
    }
  }
  var name: String
  var disk: Source?
  private enum CodingKeys: CodingKey { case name, disk }
  func encode(to encoder: any Encoder) throws {
    var container = encoder.container(keyedBy: CodingKeys.self)
    try container.encode(name, forKey: .name)
    try container.encode(disk, forKey: .disk)
  }
}

enum PackageResolution: String, Encodable, Sendable { case replace, copy }

struct OpenRequest: Encodable, Sendable {
  var path: String
  var resolution: PackageResolution?
}

struct PathRequest: Encodable, Sendable { var path: String }

struct DuplicateRequest: Encodable, Sendable {
  var name: String
  var destination: String?
}

struct MoveRequest: Encodable, Sendable { var destination: String? }

/// A null image ejects the medium.
struct ChangeMediaRequest: Encodable, Sendable {
  var device: String
  var image: String?
  private enum CodingKeys: CodingKey { case device, image }
  func encode(to encoder: any Encoder) throws {
    var container = encoder.container(keyedBy: CodingKeys.self)
    try container.encode(device, forKey: .device)
    try container.encode(image, forKey: .image)
  }
}

struct SharingRequest: Encodable { var config: SharingConfig }

struct USBAttachRequest: Encodable, Sendable {
  var device: UInt64
  var name: String
  var accessory: [UInt8]
}

struct USBDetachRequest: Encodable, Sendable { var device: UInt64 }

struct USBDevicesRequest: Encodable, Sendable { var devices: [USBAccessory] }

struct SavedStateRequest: Encodable, Sendable {
  var generation: UInt64
  var error: String?
}

struct SnapshotRequest: Encodable, Sendable {
  var snapshot: String?
  var name: String?
}

struct WaitSavedRequest: Encodable, Sendable { var ids: [String] }

struct SelectRequest: Encodable, Sendable {
  var config: VMConfig
  var architecture: Architecture
  var uefi: Bool
}

struct ConfigRequest: Encodable, Sendable { var config: VMConfig }

struct KeyRequest: Encodable, Sendable {
  var usage: Int
  var down: Bool
}

struct PointerRequest: Encodable, Sendable {
  var x: Int
  var y: Int
  var dx: Int
  var dy: Int
  var buttons: UInt8
  var relative: Bool
}

struct DisplayInfoRequest: Encodable, Sendable {
  struct Info: Encodable, Sendable {
    var head: UInt32
    var width: Int
    var height: Int
    var refresh: Int
  }
  var info: Info
}

struct VESRequest: Encodable, Sendable { var control: VESControl }

enum VESControl: Encodable, Sendable {
  case button(VESButton)
  case sensor(VESSensor, value: Double)
  case orientation(pitch: Double, roll: Double, yaw: Double)
  private enum CodingKeys: CodingKey { case kind, button, sensor, value, pitch, roll, yaw }
  func encode(to encoder: any Encoder) throws {
    var container = encoder.container(keyedBy: CodingKeys.self)
    switch self {
    case .button(let button):
      try container.encode("button", forKey: .kind)
      try container.encode(button.rawValue, forKey: .button)
    case .sensor(let sensor, let value):
      try container.encode("sensor", forKey: .kind)
      try container.encode(sensor.rawValue, forKey: .sensor)
      try container.encode(value, forKey: .value)
    case .orientation(let pitch, let roll, let yaw):
      try container.encode("orientation", forKey: .kind)
      try container.encode(pitch, forKey: .pitch)
      try container.encode(roll, forKey: .roll)
      try container.encode(yaw, forKey: .yaw)
    }
  }
}

struct FocusRequest: Encodable, Sendable { var focused: Bool }

struct DragRequest: Encodable, Sendable { var event: DragEvent }

/// A point in a guest head's pixels.
struct HeadPoint: Encodable, Sendable {
  var head: UInt32
  var x: Int
  var y: Int
}

enum DragEvent: Encodable, Sendable {
  case enter(paths: [String], HeadPoint)
  case move(HeadPoint)
  case drop, leave
  /// The pointer left the view with a button held.
  case query(HeadPoint)
  private enum CodingKeys: CodingKey { case drag, paths }
  func encode(to encoder: any Encoder) throws {
    var container = encoder.container(keyedBy: CodingKeys.self)
    switch self {
    case .enter(let paths, let point):
      try container.encode("enter", forKey: .drag)
      try container.encode(paths, forKey: .paths)
      try point.encode(to: encoder)
    case .move(let point):
      try container.encode("move", forKey: .drag)
      try point.encode(to: encoder)
    case .drop: try container.encode("drop", forKey: .drag)
    case .leave: try container.encode("leave", forKey: .drag)
    case .query(let point):
      try container.encode("query", forKey: .drag)
      try point.encode(to: encoder)
    }
  }
}

struct SwitchRequest: Encodable, Sendable { var on: Bool }

struct WindowRequest: Encodable, Sendable {
  var window: UInt64
  var control: WindowControl
}

enum WindowControl: Encodable, Sendable {
  case activate
  case frame(GuestWindow.Frame)
  case minimize, close
  private enum CodingKeys: CodingKey { case kind }
  func encode(to encoder: any Encoder) throws {
    var container = encoder.container(keyedBy: CodingKeys.self)
    switch self {
    case .activate: try container.encode("activate", forKey: .kind)
    case .frame(let frame):
      try container.encode("frame", forKey: .kind)
      try frame.encode(to: encoder)
    case .minimize: try container.encode("minimize", forKey: .kind)
    case .close: try container.encode("close", forKey: .kind)
    }
  }
}

struct MediaRequest: Encodable, Sendable { var command: MediaCommand }

enum MediaCommand: Encodable, Sendable {
  case play, pause, toggle, next, previous
  /// To a position in microseconds.
  case seek(Int)
  func encode(to encoder: any Encoder) throws {
    var container = encoder.singleValueContainer()
    switch self {
    case .play: try container.encode("Play")
    case .pause: try container.encode("Pause")
    case .toggle: try container.encode("Toggle")
    case .next: try container.encode("Next")
    case .previous: try container.encode("Previous")
    // The snake case encoder preserves dictionary keys.
    case .seek(let microseconds): try container.encode(["Seek": microseconds])
    }
  }
}

struct LaunchRequest: Encodable, Sendable { var application: UInt32 }

struct TrayClickRequest: Encodable, Sendable {
  var icon: UInt32
  var click: TrayClick
  var head: UInt32
  var x: UInt32
  var y: UInt32
}

enum TrayClick: String, Encodable, Sendable {
  case left = "Left"
  case right = "Right"
  /// The second click of a double click, after a left one.
  case double = "Double"
}

struct AgentsRequest: Encodable, Sendable { var socket: String? }

struct LogRequest: Encodable, Sendable { var session: String }
