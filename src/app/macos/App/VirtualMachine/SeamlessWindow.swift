import AppKit

final class SeamlessWindow: NSWindow {
  var guest: GuestWindow?
  /// Stays above the launcher even when the app is in the background.
  private(set) var isTrayMenu = false
  let view: SeamlessView
  private weak var controller: SeamlessController?
  var console: NSWindow? { controller?.console }

  init(guest: GuestWindow, controller: SeamlessController) {
    self.guest = guest
    self.controller = controller
    view = SeamlessView(controller: controller)
    super.init(contentRect: .zero, styleMask: .borderless, backing: .buffered, defer: false)
    isReleasedWhenClosed = false
    isOpaque = false
    backgroundColor = .clear
    acceptsMouseMovedEvents = true
    tabbingMode = .disallowed
    contentView = view
  }

  func follow(_ guest: GuestWindow, trayMenu: Bool) {
    self.guest = guest
    isTrayMenu = trayMenu
    title = guest.title
    // Match guest window levels so clicks can't raise a window above one the guest keeps in front.
    let transient = [.menu, .popup, .tooltip].contains(guest.kind) || trayMenu
    let level: NSWindow.Level = transient ? .popUpMenu : guest.topmost ? .floating : .normal
    if self.level != level { self.level = level }
    hidesOnDeactivate = transient && !trayMenu
    isExcludedFromWindowsMenu = guest.kind != .normal
    collectionBehavior = guest.kind == .normal ? [.managed] : [.transient, .ignoresCycle]
    let style: NSWindow.StyleMask = guest.kind == .normal && guest.resizable ? .resizable : []
    if styleMask != style { styleMask = style }
  }

  override var canBecomeKey: Bool { guest?.kind == .normal && !isTrayMenu }
  override var canBecomeMain: Bool { guest?.kind == .normal }

  /// AppKit's resize border extends ~5 pt inward over guest titlebar controls, so inner clicks go
  /// directly to the view; tracks its own press because AppKit drops releases outside the window.
  override func sendEvent(_ event: NSEvent) {
    switch event.type {
    case .leftMouseDown
    where styleMask.contains(.resizable)
      && view.bounds.insetBy(dx: Self.edge, dy: Self.edge).contains(
        view.convert(event.locationInWindow, from: nil)):
      // This press skips AppKit's handling, which would bring the window
      // over another app's and activate this one.
      if canBecomeKey, !isKeyWindow || !NSApp.isActive { controller?.takeFront(self) }
      pressing = true
      view.mouseDown(with: event)
    case .leftMouseDragged where pressing:
      view.mouseDragged(with: event)
    case .leftMouseUp where pressing:
      pressing = false
      view.mouseUp(with: event)
    default:
      super.sendEvent(event)
    }
  }
  private static let edge: CGFloat = 2
  private var pressing = false

  override func miniaturize(_ sender: Any?) { controller?.minimize(self) }

  override func performClose(_ sender: Any?) {
    _ = delegate?.windowShouldClose?(self)
  }
}

final class SeamlessView: NSView {
  private weak var controller: SeamlessController?
  private var tracking: NSTrackingArea?
  private let picture = CALayer()
  private var inset: CGFloat = 0
  private var shown: (id: UInt32, sequence: UInt64)?

  init(controller: SeamlessController) {
    self.controller = controller
    super.init(frame: .zero)
    wantsLayer = true
    layer?.backgroundColor = .clear
    picture.contentsGravity = .resize
    picture.masksToBounds = true
    layer?.addSublayer(picture)
  }

  required init?(coder: NSCoder) { fatalError("init(coder:) is not used") }

  override var acceptsFirstResponder: Bool { true }
  override var wantsUpdateLayer: Bool { true }
  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

  /// Skips unchanged frames so updating one window doesn't redraw the others.
  func show(_ head: DisplayHead) -> Bool {
    guard shown?.id != head.id || shown?.sequence != head.sequence else { return false }
    shown = (head.id, head.sequence)
    CATransaction.begin()
    CATransaction.setDisableActions(true)
    picture.show(head)
    CATransaction.commit()
    return true
  }

  func show(crop: CGRect, radius: CGFloat, inset: CGFloat) {
    guard picture.contentsRect != crop || picture.cornerRadius != radius || self.inset != inset
    else { return }
    self.inset = inset
    CATransaction.begin()
    CATransaction.setDisableActions(true)
    picture.contentsRect = crop
    picture.cornerRadius = radius
    picture.frame = bounds.insetBy(dx: inset, dy: inset)
    CATransaction.commit()
    window?.invalidateShadow()
  }

  override func setFrameSize(_ newSize: NSSize) {
    super.setFrameSize(newSize)
    CATransaction.begin()
    CATransaction.setDisableActions(true)
    picture.frame = bounds.insetBy(dx: inset, dy: inset)
    CATransaction.commit()
  }

  override func updateTrackingAreas() {
    if let tracking { removeTrackingArea(tracking) }
    let area = NSTrackingArea(
      rect: .zero,
      options: [.mouseMoved, .cursorUpdate, .activeAlways, .inVisibleRect],
      owner: self)
    tracking = area
    addTrackingArea(area)
    super.updateTrackingAreas()
  }

  private func pointer(_ event: NSEvent, press button: UInt8 = 0, down: Bool = false) {
    guard let controller, let window = window as? SeamlessWindow else { return }
    controller.pointer(event, in: window, press: button, down: down)
  }

  override func mouseDown(with event: NSEvent) { pointer(event, press: 1, down: true) }
  override func mouseUp(with event: NSEvent) { pointer(event, press: 1) }
  override func rightMouseDown(with event: NSEvent) { pointer(event, press: 4, down: true) }
  override func rightMouseUp(with event: NSEvent) { pointer(event, press: 4) }
  override func otherMouseDown(with event: NSEvent) { pointer(event, press: 2, down: true) }
  override func otherMouseUp(with event: NSEvent) { pointer(event, press: 2) }
  override func mouseMoved(with event: NSEvent) { pointer(event) }
  override func mouseDragged(with event: NSEvent) { pointer(event) }
  override func rightMouseDragged(with event: NSEvent) { pointer(event) }
  override func otherMouseDragged(with event: NSEvent) { pointer(event) }
  override func cursorUpdate(with event: NSEvent) { controller?.pointerOver() }
  override func scrollWheel(with event: NSEvent) {
    guard let window else { return }
    controller?.scroll(event, in: window)
  }

  override func keyDown(with event: NSEvent) {
    guard !event.isARepeat else { return }
    // Control-Option-R lets go of a held pointer, as in the console.
    if event.keyCode == 15 && event.modifierFlags.contains([.control, .option]),
      controller?.releaseHold() == true
    {
      return
    }
    controller?.key(event.keyCode, down: true)
  }
  override func keyUp(with event: NSEvent) { controller?.key(event.keyCode, down: false) }
  override func flagsChanged(with event: NSEvent) { controller?.flagsChanged(event) }
  /// Forwards Command shortcuts to the guest except Control-Command (reserved for the app).
  override func performKeyEquivalent(with event: NSEvent) -> Bool {
    guard window?.isKeyWindow == true, !event.modifierFlags.contains([.command, .control])
    else { return false }
    keyDown(with: event)
    return true
  }
}
