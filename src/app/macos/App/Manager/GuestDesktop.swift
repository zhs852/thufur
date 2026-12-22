import AppKit

/// What seamless mode follows of a guest's desktop, which changes as often as
/// its windows move and so arrives apart from the machine's state.
struct GuestDesktop: Decodable, Equatable, Sendable {
  /// The guest's windows while seamless mode is on, front-most first, or
  /// none while the guest cannot list them.
  var windows: [GuestWindow]?
  var pointer: GuestPointer
  /// Where the guest's pointer is while a program holds it, and where it
  /// was let go.
  var pointerPosition: GuestPosition?
}

/// A guest window, its frame in its head's pixels.
struct GuestWindow: Decodable, Equatable, Sendable {
  struct Frame: Codable, Equatable, Sendable {
    var x: Int
    var y: Int
    var width: Int
    var height: Int
  }
  enum Kind: String, Decodable, Sendable {
    case normal = "Normal"
    case popup = "Popup"
    case menu = "Menu"
    case tooltip = "Tooltip"
    case overlay = "Overlay"
  }
  var id: UInt64
  var head: UInt32
  var frame: Frame
  var radius: Int
  var kind: Kind
  var owner: UInt64?
  var title: String
  var maximized: Bool
  var minimized: Bool
  var resizable: Bool
  /// Whether it stays in front of every window that does not.
  var topmost: Bool
  var focused: Bool
  /// The head that shows only this window: its window head if the guest
  /// captures it, or its own head while it holds that in full screen.
  var surface: UInt32?
}

/// A place on a guest head, in its pixels.
struct GuestPosition: Decodable, Equatable, Sendable {
  var head: UInt32
  var x: Int
  var y: Int
}

struct GuestHold: Decodable, Equatable, Sendable {
  var head: UInt32
  var frame: GuestWindow.Frame
}

enum GuestPointer: String, Decodable, Sendable {
  case arrow = "Arrow"
  case text = "Text"
  case hand = "Hand"
  case cross = "Cross"
  case wait = "Wait"
  case notAllowed = "NotAllowed"
  case move = "Move"
  case resizeVertical = "ResizeVertical"
  case resizeHorizontal = "ResizeHorizontal"
  case resizeDown = "ResizeDown"
  case resizeUp = "ResizeUp"
  case hidden = "Hidden"
}

struct GuestPlayer: Decodable, Equatable, Sendable {
  enum Playback: String, Decodable, Sendable {
    case playing = "Playing"
    case paused = "Paused"
    case stopped = "Stopped"
  }
  var title: String
  var artist: String
  var album: String
  var playback: Playback?
  /// Thousandths of normal speed.
  var rate: UInt16?
  var commands: UInt16
  var durationUs: UInt64?
  /// The position in microseconds and how long ago it was true.
  var positionUs: [UInt64]?

  static let play: UInt16 = 1
  static let pause: UInt16 = 1 << 1
  static let toggle: UInt16 = 1 << 2
  static let next: UInt16 = 1 << 4
  static let previous: UInt16 = 1 << 5
  static let seek: UInt16 = 1 << 6

  var speed: Double { Double(rate ?? 1000) / 1000 }
  var subtitle: String { [artist, album].filter { !$0.isEmpty }.joined(separator: " – ") }
}

struct GuestApplication: Decodable, Identifiable, Sendable {
  var id: UInt32
  var name: String
  var icon: GuestIcon?
}

struct GuestWindowIcon: Decodable, Sendable {
  var window: UInt64
  var icon: GuestIcon
}

struct GuestTrayIcon: Decodable, Identifiable, Sendable {
  var id: UInt32
  var tip: String
  /// Whether Windows shows it on the taskbar rather than among the hidden
  /// icons.
  var promoted: Bool
  var image: GuestIcon?
}

/// An icon the guest sent, as an image that decodes once however often it
/// shows.
struct GuestIcon: Decodable, @unchecked Sendable {
  let image: NSImage

  init(from decoder: any Decoder) throws {
    let container = try decoder.singleValueContainer()
    guard let image = NSImage(data: try container.decode(Data.self)) else {
      throw DecodingError.dataCorruptedError(in: container, debugDescription: "not an image")
    }
    self.image = image
  }
}
