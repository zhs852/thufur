import AppKit

/// Translates AppKit modifier flag changes into individual guest key press/release events.
struct GuestKeys {
  private var modifiers: Set<UInt16> = []

  mutating func reset() { modifiers.removeAll() }

  mutating func flagsChanged(_ event: NSEvent) -> [(code: Int, down: Bool)] {
    let flag: NSEvent.ModifierFlags
    switch event.keyCode {
    case 54, 55: flag = .command
    case 56, 60: flag = .shift
    case 58, 61: flag = .option
    case 59, 62: flag = .control
    case 57: flag = .capsLock
    default: return []
    }
    let code = event.keyCode
    // Caps Lock reports each press as a change, so it taps.
    if code == 57 { return [(57, true), (57, false)] }
    let down = event.modifierFlags.contains(flag) && !modifiers.contains(code)
    if down { modifiers.insert(code) } else { modifiers.remove(code) }
    return [(Int(code), down)]
  }
}
