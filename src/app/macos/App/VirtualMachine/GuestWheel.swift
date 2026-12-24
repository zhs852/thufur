import AppKit

/// The Mac's scrolling as turns of the guest's wheel.
struct GuestWheel {
  /// Parts of a detent, 120 to one, away from the user and to the right.
  struct Turn: Encodable, Equatable, Sendable {
    var vertical: Int16 = 0
    var horizontal: Int16 = 0
  }

  private static let detent: Int16 = 120
  /// A trackpad's points for one detent, about what a guest's program scrolls for it.
  private static let points: CGFloat = 80
  /// A trackpad's movement too small to send.
  private var rest: CGFloat = 0

  mutating func turn(_ event: NSEvent) -> Turn {
    let (right, up) = (-event.scrollingDeltaX, event.scrollingDeltaY)
    // A swipe is never quite straight, and the guest would drift.
    let vertical = abs(up) >= abs(right)
    let delta = vertical ? up : right
    guard delta != 0 else { return Turn() }
    let parts: Int16
    if event.hasPreciseScrollingDeltas {
      rest += delta * CGFloat(Self.detent) / Self.points
      let whole = rest.rounded(.towardZero)
      rest -= whole
      parts = Int16(clamping: Int(whole))
    } else {
      // The delta is accelerated, down to a tenth for a slow notch, while the guest expects its
      // own mouse's notches.
      parts = delta > 0 ? Self.detent : -Self.detent
    }
    return vertical ? Turn(vertical: parts) : Turn(horizontal: parts)
  }
}
