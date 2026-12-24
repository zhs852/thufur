import AppKit
import ThufurManager

extension AppModel {
  /// A key of the Mac's, by its virtual key code, going down or up; one the guest's keyboard
  /// lacks sends nothing.
  func key(_ code: Int, down: Bool, id: String) {
    guard let code = UInt16(exactly: code) else { return }
    let usage = thufur_key_usage(code)
    guard usage >= 0 else { return }
    input(.key, id: id, fields: KeyRequest(usage: Int(usage), down: down))
  }

  /// The pointer at `x` and `y`, each 0...32767 across the guest's desktop, with the guest's
  /// `buttons` held: left 1, middle 2, right 4. With `relative`, the guest's mouse moves by `dx`
  /// and `dy` instead, while the guest holds its pointer.
  func pointer(
    id: String, x: Int = 0, y: Int = 0, dx: Int = 0, dy: Int = 0, buttons: UInt8,
    relative: Bool = false
  ) {
    input(
      .pointer, id: id,
      fields: PointerRequest(x: x, y: y, dx: dx, dy: dy, buttons: buttons, relative: relative))
  }

  /// Turns the wheel at `x` and `y`, with the `buttons` held.
  func scroll(
    _ turn: GuestWheel.Turn, id: String, x: Int, y: Int, buttons: UInt8, relative: Bool = false
  ) {
    guard turn != .init() else { return }
    pointer(id: id, x: x, y: y, buttons: buttons, relative: relative)
    input(.wheel, id: id, fields: turn)
  }

  /// Offers head `head` the mode of the window or display that shows it: its size in pixels and
  /// its refresh in thousandths of a hertz.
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
