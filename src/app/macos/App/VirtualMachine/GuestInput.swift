import AppKit
import ThufurManager

extension AppModel {
  func key(_ code: Int, down: Bool, id: String) {
    guard let code = UInt16(exactly: code) else { return }
    let usage = thufur_key_usage(code)
    guard usage >= 0 else { return }
    input(.key, id: id, fields: KeyRequest(usage: Int(usage), down: down))
  }

  /// `x` and `y` are 0...32767 across the desktop; `buttons` bits are left=1, middle=2, right=4.
  func pointer(
    id: String, x: Int = 0, y: Int = 0, dx: Int = 0, dy: Int = 0, buttons: UInt8,
    relative: Bool = false
  ) {
    input(
      .pointer, id: id,
      fields: PointerRequest(x: x, y: y, dx: dx, dy: dy, buttons: buttons, relative: relative))
  }

  func scroll(
    _ turn: GuestWheel.Turn, id: String, x: Int, y: Int, buttons: UInt8, relative: Bool = false
  ) {
    guard turn != .init() else { return }
    pointer(id: id, x: x, y: y, buttons: buttons, relative: relative)
    input(.wheel, id: id, fields: turn)
  }

  /// `refresh` is in millihertz.
  func offerMode(id: String, head: UInt32, width: Int, height: Int, refresh: Int) {
    input(
      .displayInfo, id: id,
      fields: DisplayInfoRequest(
        info: .init(head: head, width: width, height: height, refresh: refresh)))
  }

  /// Whether one of the machine's windows is key, which the clipboard crosses only while it is.
  func focus(_ focused: Bool, id: String) {
    input(.focus, id: id, fields: FocusRequest(focused: focused))
  }
}

extension NSCursor {
  @MainActor static let blank = NSCursor(
    image: NSImage(size: NSSize(width: 1, height: 1)), hotSpot: .zero)
}
