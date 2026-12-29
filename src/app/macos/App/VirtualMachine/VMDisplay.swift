import AppKit
import Combine
import SwiftUI

struct VMDisplay: NSViewRepresentable {
  @ObservedObject var model: AppModel
  let machine: Machine
  @Binding var adjustingResolution: Bool
  @Binding var holdingPointer: Bool
  @AppStorage(AppPreference.smoothScaling.rawValue) private var smoothScaling = true
  @AppStorage(AppPreference.physicalResolution.rawValue) private var physicalResolution = true

  func makeNSView(context: Context) -> DisplayView {
    let view = DisplayView()
    view.model = model
    view.resolutionChanging = { adjustingResolution = $0 }
    view.holdingChanged = holdingChanged
    return view
  }

  func updateNSView(_ view: DisplayView, context: Context) {
    view.minimumHostMode = machine.config.guest.kind.minimumDisplaySize
    if view.vmID != machine.id {
      view.releaseInput()
      view.vmID = machine.id
      view.displayedFrame = nil
    }
    view.resolutionChanging = { adjustingResolution = $0 }
    view.holdingChanged = holdingChanged
    view.autoResize = machine.config.automaticallyAdjustsResolution
    view.physicalResolution = physicalResolution
    view.autoResizeActive = machine.autoResizeDisplayActive
    view.acceptsInput =
      !model.unavailable(id: machine.id) && machine.state.status == .running
    view.resumeOnClick = machine.state.status == .paused
    view.pointerHold = machine.state.pointerHeld
    view.absolutePointer = machine.state.absolutePointer
    view.smoothScaling = smoothScaling
    view.toolsConnected = machine.state.tools != nil
    view.guestDrag = machine.state.guestDrag
    view.seamless = model.seamlessIDs.contains(machine.id)
  }

  /// Passes a change of hold on after the update that brought it, since a
  /// hold the guest starts arrives inside `updateNSView`, where SwiftUI drops
  /// a change to its state.
  private func holdingChanged(_ holding: Bool) {
    DispatchQueue.main.async { holdingPointer = holding }
  }

  static func dismantleNSView(_ view: DisplayView, coordinator: ()) {
    view.resolutionChanging = nil
    view.holdingChanged = nil
    view.finishResolutionChange()
    view.releaseInput()
  }
}

@MainActor
final class DisplayView: NSView {
  weak var model: AppModel? {
    didSet {
      updates = model?.displayChanges.sink { [weak self] id in
        guard let self, self.vmID == id else { return }
        self.requestDisplay()
      }
    }
  }
  private var updates: AnyCancellable?
  private func requestDisplay() {
    if vmID.flatMap({ model?.frame(id: $0) }) == nil { displayedFrame = nil }
    // A window no one sees, as the console hidden in seamless mode, shows
    // nothing, so frames wait until it shows again. A frame holds a buffer
    // of each head the guest draws into, so none is kept.
    guard window?.occlusionState.contains(.visible) == true else {
      displayedFrame = nil
      return
    }
    needsDisplay = true
  }
  var vmID: String? {
    didSet {
      if oldValue != vmID {
        if guestPointerLeftOut, let oldValue {
          guestPointerLeftOut = false
          model?.hostPointer(false, id: oldValue)
        }
        presentedSequence = 0
        resetHostModes()
        redisplay()
      }
    }
  }
  var acceptsInput = false {
    didSet {
      if oldValue && !acceptsInput {
        releaseInput()
        resetHostModes()
      }
      if !oldValue && acceptsInput {
        resetHostModes()
        reportHostModes()
      }
    }
  }
  /// Whether a click on the greyed-out display resumes the machine, which
  /// the user does rather than reaching for the toolbar.
  var resumeOnClick = false
  var autoResizeActive = false {
    didSet {
      if oldValue != autoResizeActive {
        if !autoResizeActive { finishResolutionChange() }
        redisplay()
      }
    }
  }
  var autoResize = false {
    didSet {
      if oldValue != autoResize {
        resetHostModes()
        reportHostModes()
      }
    }
  }
  var physicalResolution = false {
    didSet {
      if oldValue != physicalResolution {
        resetHostModes()
        reportHostModes()
      }
    }
  }
  /// Where a guest program holds its pointer, as a game does. While the
  /// display has input, the Mac's pointer then stays put and its motion goes
  /// to the guest's relative mouse, until Control-Option-R.
  var pointerHold: GuestHold? {
    didSet {
      guard (oldValue == nil) != (pointerHold == nil) else { return }
      if pointerHold == nil { declined = !absolutePointer }
      updateHold()
    }
  }
  /// Whether the guest reads the tablet's positions. A guest that does not,
  /// such as DOS or an installer before its USB drivers, has the pointer held
  /// as a guest program would hold it, from a click inside until
  /// Control-Option-R.
  var absolutePointer = true {
    didSet {
      guard absolutePointer != oldValue else { return }
      declined = !absolutePointer
      updateHold()
    }
  }
  private(set) var holding = false
  /// The user released a held pointer, which stays free until they click.
  private var declined = false {
    didSet { if declined != oldValue { updatePointer() } }
  }
  private var hovers: Bool { !holding }
  var holdingChanged: ((Bool) -> Void)?
  /// The guest's pointer as the Mac's, made for its image and the display's
  /// scale.
  private var guestCursor: (sequence: UInt64, scale: CGFloat, cursor: NSCursor)?
  /// The cursor the view shows over the guest, while it shows the guest's
  /// pointer as the Mac's own.
  private var shownCursor: NSCursor?
  private var guestPointerLeftOut = false
  private var macPointerHidden = false
  /// Whether the machine's windows show seamlessly, which then decides
  /// the guest's display modes.
  var seamless = false {
    didSet {
      if oldValue && !seamless {
        resetHostModes()
        reportHostModes()
      }
    }
  }
  /// The frame the layers show. Its predecessor stays out of the guest's
  /// reach for one more frame, since the window server may still be reading
  /// it when the layers change.
  var displayedFrame: DisplayFrame? {
    didSet { if displayedFrame == nil { previousFrame = nil } }
  }
  private var previousFrame: DisplayFrame?
  private var heads: [CALayer] = []
  private var shown: [(id: UInt32, sequence: UInt64)?] = []
  var smoothScaling = false {
    didSet { if oldValue != smoothScaling { redisplay() } }
  }
  private(set) var buttons: UInt8 = 0
  private var keys = GuestKeys()
  private var wheel = GuestWheel()
  private(set) var captured = false
  /// A click inside an agent-held console, from its press until it takes
  /// the machine over, which needs the app active and the window key.
  private var takingOver = false
  private var observers: [NSObjectProtocol] = []
  private var keyUpMonitor: Any?
  private var frameRect = CGRect.zero
  private var headRects: [CGRect] = []
  private var tracking: NSTrackingArea?
  var toolsConnected = false
  var guestDrag: UInt64?
  var dragOut = DragOut.none
  var dropping = false
  private(set) var presentedSequence: UInt64 = 0
  private struct HostMode: Equatable {
    let width: Int
    let height: Int
    let refresh: Int
  }
  private var hostModes: [UInt32: HostMode] = [:]
  private var pendingHostModes: [UInt32: HostMode] = [:]
  private var hostModeTask: Task<Void, Never>?
  private var awaitingResolution = false
  private var resolutionTimeout: Task<Void, Never>?
  var resolutionChanging: ((Bool) -> Void)?
  var minimumHostMode = CGSize(width: 1, height: 1)

  override var acceptsFirstResponder: Bool { true }
  override var isOpaque: Bool { false }

  init() {
    super.init(frame: .zero)
    wantsLayer = true
    layerContentsRedrawPolicy = .onSetNeedsDisplay
    layer?.backgroundColor = .black
    registerForDraggedTypes([.fileURL])
    let center = NotificationCenter.default
    for name in [
      NSApplication.didResignActiveNotification, NSWindow.didResignKeyNotification,
      NSWindow.willCloseNotification,
      NSWindow.willEnterFullScreenNotification, NSWindow.willExitFullScreenNotification,
      NSWindow.didChangeScreenNotification,
    ] {
      observers.append(
        center.addObserver(forName: name, object: nil, queue: .main) { [weak self] notification in
          let eventWindow = notification.object as? NSWindow
          MainActor.assumeIsolated {
            guard let self else { return }
            if name == NSApplication.didResignActiveNotification
              || eventWindow === self.window
            {
              self.releaseInput()
              self.reportHostModes()
            }
          }
        })
    }
    // A click that brought the window forward takes the machine over once
    // the activation it started completes.
    for name in [NSApplication.didBecomeActiveNotification, NSWindow.didBecomeKeyNotification] {
      observers.append(
        center.addObserver(forName: name, object: nil, queue: .main) { [weak self] notification in
          let eventWindow = notification.object as? NSWindow
          MainActor.assumeIsolated {
            guard let self, self.takingOver, NSEvent.pressedMouseButtons & 1 == 0,
              name == NSApplication.didBecomeActiveNotification || eventWindow === self.window
            else { return }
            self.takeOver()
          }
        })
    }
    observers.append(
      center.addObserver(
        forName: NSWindow.didChangeOcclusionStateNotification, object: nil, queue: .main
      ) { [weak self] notification in
        let eventWindow = notification.object as? NSWindow
        MainActor.assumeIsolated {
          guard let self, eventWindow === self.window else { return }
          self.requestDisplay()
        }
      })
    // The clipboard crosses only while the machine's window is key.
    for (name, focused) in [
      (NSWindow.didBecomeKeyNotification, true), (NSWindow.didResignKeyNotification, false),
    ] {
      observers.append(
        center.addObserver(forName: name, object: nil, queue: .main) { [weak self] notification in
          let eventWindow = notification.object as? NSWindow
          MainActor.assumeIsolated {
            guard let self, eventWindow === self.window, let id = self.vmID else { return }
            self.model?.focus(focused, id: id)
          }
        })
    }
    // AppKit consumes Command-key releases before they reach the responder.
    keyUpMonitor = NSEvent.addLocalMonitorForEvents(matching: .keyUp) { [weak self] event in
      let handled = MainActor.assumeIsolated {
        guard let self, event.modifierFlags.contains(.command),
          self.window?.isKeyWindow == true, self.window?.firstResponder === self,
          self.acceptsInput, self.captured
        else { return false }
        self.keyUp(with: event)
        return true
      }
      return handled ? nil : event
    }
  }

  required init(coder: NSCoder) { fatalError("init(coder:) is not used") }

  override func viewDidMoveToWindow() {
    super.viewDidMoveToWindow()
    if let window {
      window.acceptsMouseMovedEvents = true
      redisplay()
    }
    reportHostModes()
    if window == nil {
      finishResolutionChange()
      releaseInput()
      displayedFrame = nil
      // Pictures shown elsewhere draw the guest's pointer again.
      updatePointer()
    }
  }

  override func viewWillMove(toWindow newWindow: NSWindow?) {
    if newWindow !== window { releaseInput() }
    super.viewWillMove(toWindow: newWindow)
  }

  isolated deinit {
    hostModeTask?.cancel()
    resolutionTimeout?.cancel()
    releaseInput()
    if let keyUpMonitor { NSEvent.removeMonitor(keyUpMonitor) }
    for observer in observers { NotificationCenter.default.removeObserver(observer) }
  }

  override func resignFirstResponder() -> Bool {
    releaseInput()
    return super.resignFirstResponder()
  }

  override func updateTrackingAreas() {
    if let tracking { removeTrackingArea(tracking) }
    let area = NSTrackingArea(
      rect: .zero,
      options: [
        .mouseMoved, .mouseEnteredAndExited, .activeAlways, .inVisibleRect,
        .enabledDuringMouseDrag,
      ],
      owner: self)
    tracking = area
    addTrackingArea(area)
    super.updateTrackingAreas()
  }

  override func layout() {
    super.layout()
    reportHostModes()
    needsDisplay = true
  }

  override func viewWillStartLiveResize() {
    super.viewWillStartLiveResize()
    notifyResizing()
  }

  override func viewDidEndLiveResize() {
    super.viewDidEndLiveResize()
    reportHostModes()
    hostModeTask?.cancel()
    publishHostModes()
    if autoResizeActive && !awaitingResolution { awaitResolutionChange() }
  }

  override func viewDidChangeBackingProperties() {
    super.viewDidChangeBackingProperties()
    reportHostModes()
    needsDisplay = true
  }

  private func resetHostModes() {
    finishResolutionChange()
    hostModeTask?.cancel()
    hostModeTask = nil
    hostModes.removeAll()
    pendingHostModes.removeAll()
  }

  private func reportHostModes() {
    guard acceptsInput, !seamless, !inLiveResize, let screen = window?.screen,
      bounds.width >= 1, bounds.height >= 1
    else { return }
    let displayID =
      (screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value
    let nominal = displayID.flatMap { CGDisplayCopyDisplayMode($0)?.refreshRate } ?? 0
    let refresh = Int((nominal > 0 ? nominal : Double(screen.maximumFramesPerSecond)) * 1000)
    let frame = displayedFrame
    let pixels = physicalResolution ? convertToBacking(bounds.size) : bounds.size
    let fixed =
      physicalResolution ? screen.convertRectToBacking(screen.frame).size : screen.frame.size
    let scaleX = frame.map { pixels.width / Double($0.width) } ?? 1
    let scaleY = frame.map { pixels.height / Double($0.height) } ?? 1
    var changed = false
    func report(_ head: UInt32, width: Double, height: Double) {
      // A fixed recommendation keeps the monitor connected without replacing
      // a resolution selected inside the guest after every window resize.
      if !autoResize && hostModes[head] != nil { return }
      let width = autoResize ? width : fixed.width
      let height = autoResize ? height : fixed.height
      // Transient small windows must not become preferred Windows modes:
      // the native driver accepts them and guest-sized windows then stay tiny.
      let mode = HostMode(
        width: Int(width.rounded()).clamped(to: Int(minimumHostMode.width)...8192),
        height: Int(height.rounded()).clamped(to: Int(minimumHostMode.height)...8192),
        refresh: refresh)
      guard pendingHostModes[head] != mode else { return }
      pendingHostModes[head] = mode
      changed = true
    }
    if let frame, !frame.heads.isEmpty {
      for head in frame.heads {
        report(head.id, width: Double(head.width) * scaleX, height: Double(head.height) * scaleY)
      }
    } else {
      report(0, width: pixels.width, height: pixels.height)
    }
    guard changed else { return }
    hostModeTask?.cancel()
    if hostModes.isEmpty {
      publishHostModes()
    } else {
      // Live drags and animated window changes produce one final hotplug.
      hostModeTask = Task { @MainActor [weak self] in
        do { try await Task.sleep(for: .milliseconds(200)) } catch { return }
        self?.publishHostModes()
      }
    }
  }

  private func publishHostModes() {
    guard acceptsInput, !seamless, !inLiveResize, let vmID, window != nil else { return }
    // The display waits, blurred, only for a guest known to show another
    // size: not for a mode it already shows, as one sent again once input
    // returns after Shut Down or Pause, nor before any frame says what it
    // shows, as when a console opens on a running machine.
    let shown = model?.frame(id: vmID)?.heads
    var changed = false
    for (head, mode) in pendingHostModes where hostModes[head] != mode {
      hostModes[head] = mode
      model?.offerMode(
        id: vmID, head: head, width: mode.width, height: mode.height, refresh: mode.refresh)
      changed =
        changed
        || shown.map { heads in
          !heads.contains { $0.id == head && $0.width == mode.width && $0.height == mode.height }
        } ?? false
    }
    if changed && autoResizeActive { awaitResolutionChange() }
  }

  private func notifyResizing() {
    DispatchQueue.main.async { [weak self] in
      guard let self else { return }
      self.resolutionChanging?(
        self.autoResizeActive && (self.inLiveResize || self.awaitingResolution))
    }
  }

  private func awaitResolutionChange() {
    awaitingResolution = true
    notifyResizing()
    resolutionTimeout?.cancel()
    resolutionTimeout = Task { @MainActor [weak self] in
      for attempt in 1...3 {
        do { try await Task.sleep(for: .seconds(2)) } catch { return }
        self?.repeatHostModes(attempt: attempt)
      }
      do { try await Task.sleep(for: .seconds(2)) } catch { return }
      self?.finishResolutionChange()
    }
    // Show an idle frame again too: its dimensions may already match the request.
    needsDisplay = true
  }

  /// Asks again for a mode the guest has not taken, or stops waiting if it
  /// has but no new frame came to say so. A monitor's mode is new to the guest
  /// only if it differs, so the request differs in a refresh no one can see.
  private func repeatHostModes(attempt: Int) {
    guard !inLiveResize, let vmID, let heads = model?.frame(id: vmID)?.heads, !heads.isEmpty else {
      return
    }
    let missed = heads.filter { head in
      hostModes[head.id].map { $0.width != head.width || $0.height != head.height } ?? false
    }
    guard !missed.isEmpty else {
      finishResolutionChange()
      return
    }
    for head in missed {
      guard let mode = hostModes[head.id] else { continue }
      model?.offerMode(
        id: vmID, head: head.id, width: mode.width, height: mode.height,
        refresh: mode.refresh + attempt)
    }
  }

  func finishResolutionChange() {
    awaitingResolution = false
    resolutionTimeout?.cancel()
    resolutionTimeout = nil
    notifyResizing()
  }

  private func confirmResolution(_ sizes: [(id: UInt32, width: Int, height: Int)]) {
    guard awaitingResolution, autoResizeActive, !inLiveResize, !sizes.isEmpty,
      sizes.allSatisfy({ head in
        guard let mode = hostModes[head.id], mode == pendingHostModes[head.id] else { return false }
        return mode.width == head.width && mode.height == head.height
      })
    else { return }
    finishResolutionChange()
  }

  private func redisplay() {
    shown = shown.map { _ in nil }
    needsDisplay = true
  }

  override var wantsUpdateLayer: Bool { true }

  /// Shows the newest frame: each head's lease becomes its layer's contents,
  /// which the window server composites without a copy.
  override func updateLayer() {
    // The pointer's image and the display's scale come with each frame.
    defer { updatePointer() }
    guard window?.occlusionState.contains(.visible) == true else {
      displayedFrame = nil
      return
    }
    let frame = vmID.flatMap { model?.frame(id: $0) }
    if frame !== displayedFrame {
      let last = displayedFrame
      displayedFrame = frame
      if frame != nil { previousFrame = last }
    }
    reportHostModes()
    frameRect = .zero
    headRects.removeAll(keepingCapacity: true)
    CATransaction.begin()
    CATransaction.setDisableActions(true)
    defer { CATransaction.commit() }
    let count = frame?.heads.count ?? 0
    while heads.count > count {
      heads.removeLast().removeFromSuperlayer()
      shown.removeLast()
    }
    while heads.count < count {
      let head = CALayer()
      head.contentsGravity = .resize
      layer?.addSublayer(head)
      heads.append(head)
      shown.append(nil)
    }
    presentedSequence = frame?.sequence ?? 0
    guard let frame else { return }
    // The layout runs from the top; the view's coordinates run up.
    let flipped = { (rect: CGRect) in
      CGRect(
        x: rect.minX, y: self.bounds.height - rect.maxY, width: rect.width, height: rect.height)
    }
    let layout = frame.layout(in: bounds.size, fill: autoResizeActive)
    frameRect = flipped(layout.desktop)
    let filter: CALayerContentsFilter = smoothScaling ? .linear : .nearest
    for (index, head) in frame.heads.enumerated() {
      let rect = flipped(layout.heads[index])
      headRects.append(rect)
      let picture = heads[index]
      picture.frame = backingAlignedRect(rect, options: .alignAllEdgesNearest)
      picture.magnificationFilter = filter
      picture.minificationFilter = filter
      guard shown[index]?.id != head.id || shown[index]?.sequence != head.sequence else { continue }
      shown[index] = (head.id, head.sequence)
      picture.show(head)
    }
    if awaitingResolution {
      let id = vmID
      let sizes = frame.heads.map { (id: $0.id, width: $0.width, height: $0.height) }
      Task { @MainActor [weak self] in
        guard let self, self.vmID == id else { return }
        self.confirmResolution(sizes)
      }
    }
  }

  func releaseInput() {
    dragOut = .none
    guard captured else { return }
    captured = false
    if let vmID { model?.release(id: vmID) }
    buttons = 0
    keys.reset()
    if holding {
      holding = false
      returnPointer()
      CGAssociateMouseAndMouseCursorPosition(1)
      holdingChanged?(false)
    }
    updatePointer()
  }

  private func grabMouse() {
    guard acceptsInput, !captured, NSApp.isActive, let window, window.isKeyWindow,
      window.makeFirstResponder(self)
    else { return }
    captured = true
    updateHold()
    updatePointer()
  }

  /// Holds the Mac's pointer while the guest holds its own, unless the user
  /// let it go, and puts it back where the guest's is once the hold ends.
  /// The pointer changes between the tablet and the mouse only with no button
  /// held, since a press does not carry over from one to the other.
  private func updateHold() {
    let hold = captured && (pointerHold != nil || !absolutePointer) && !declined
    guard hold != holding, buttons == 0 else { return }
    holding = hold
    if !hold { returnPointer() }
    CGAssociateMouseAndMouseCursorPosition(hold ? 0 : 1)
    holdingChanged?(hold)
    updatePointer()
  }

  /// Shows the guest's pointer as the Mac's own while the guest follows the
  /// Mac's, so it moves at the Mac's pace and the pictures leave it out. A
  /// held pointer, or a guest without a pointer of its own, which draws one
  /// in its pictures, keeps the Mac's hidden over the display. Released, the
  /// pictures still leave it out: drawn again, it would show for a moment
  /// where the guest last had it, short of the edge the Mac's pointer left
  /// by. Only an agent driving the machine has the pictures show it, so
  /// that its moves can be watched, and only until the user takes the
  /// pointer, which then shows once, as the Mac's. A hold the user let go
  /// of leaves a guest that no longer follows, often with its own pointer
  /// hidden, so the Mac's arrow shows at once rather than once the pointer
  /// leaves the display.
  private func updatePointer() {
    let follows = !holding && !declined
    let image = follows ? displayedFrame?.pointer.flatMap(cursor(for:)) : nil
    let leftOut = image != nil && (captured || !agentHolds)
    if leftOut != guestPointerLeftOut, let vmID {
      guestPointerLeftOut = leftOut
      model?.hostPointer(leftOut, id: vmID)
    }
    let cursor = captured ? image : nil
    let hide = captured && (holding || follows && cursor == nil)
    if hide != macPointerHidden {
      macPointerHidden = hide
      if hide { NSCursor.hide() } else { NSCursor.unhide() }
    }
    guard cursor !== shownCursor else { return }
    shownCursor = cursor
    // A released pointer takes the Mac's arrow back at once, rather than
    // keeping the guest's image until something else sets a cursor.
    (cursor ?? .arrow).set()
    window?.invalidateCursorRects(for: self)
  }

  /// The Mac cursor for the guest's pointer at the display's scale: blank
  /// while the guest hides it.
  private func cursor(for pointer: DisplayPointer) -> NSCursor? {
    guard pointer.visible else { return .blank }
    guard let frame = displayedFrame, frame.width > 0 else { return nil }
    let scale = frameRect.width / CGFloat(frame.width)
    if let guestCursor, guestCursor.sequence == pointer.sequence, guestCursor.scale == scale {
      return guestCursor.cursor
    }
    guard scale > 0, let image = pointer.image() else { return nil }
    let size = NSSize(
      width: CGFloat(pointer.width) * scale, height: CGFloat(pointer.height) * scale)
    let cursor = NSCursor(
      image: NSImage(cgImage: image, size: size),
      hotSpot: NSPoint(x: CGFloat(pointer.hotX) * scale, y: CGFloat(pointer.hotY) * scale))
    guestCursor = (pointer.sequence, scale, cursor)
    return cursor
  }

  override func resetCursorRects() {
    if let shownCursor { addCursorRect(frameRect, cursor: shownCursor) }
  }

  /// Puts the Mac's pointer where the guest's is after a hold moved it by
  /// motion, so the tablet takes it up from there.
  private func returnPointer() {
    guard let guestPointer = vmID.flatMap({ model?.desktops[$0]?.pointerPosition }),
      let frame = displayedFrame,
      let index = frame.heads.firstIndex(where: { $0.id == guestPointer.head }),
      index < headRects.count, let window, let screen = NSScreen.screens.first
    else { return }
    let head = frame.heads[index]
    let rect = headRects[index]
    let point = NSPoint(
      x: rect.minX + (CGFloat(guestPointer.x) + 0.5) * rect.width / CGFloat(head.width),
      y: rect.maxY - (CGFloat(guestPointer.y) + 0.5) * rect.height / CGFloat(head.height))
    let onScreen = window.convertPoint(toScreen: convert(point, to: nil))
    CGWarpMouseCursorPosition(CGPoint(x: onScreen.x, y: screen.frame.maxY - onScreen.y))
  }

  private func isInsideDisplay(_ event: NSEvent) -> Bool {
    isInsideDisplay(convert(event.locationInWindow, from: nil))
  }

  func isInsideDisplay(_ point: NSPoint) -> Bool {
    // A blank guest still needs input to wake its display.
    displayedFrame == nil ? bounds.contains(point) : headRects.contains { $0.contains(point) }
  }

  var pointerInsideDisplay: Bool {
    guard let window,
      NSWindow.windowNumber(at: NSEvent.mouseLocation, belowWindowWithWindowNumber: 0)
        == window.windowNumber
    else { return false }
    return isInsideDisplay(convert(window.mouseLocationOutsideOfEventStream, from: nil))
  }

  private func pointerPosition(_ point: NSPoint) -> (x: Int, y: Int) {
    let viewport = displayedFrame == nil ? bounds : frameRect
    return (
      Int((point.x - viewport.minX) / viewport.width * 32767).clamped(to: 0...32767),
      Int((viewport.maxY - point.y) / viewport.height * 32767).clamped(to: 0...32767)
    )
  }

  /// The guest head under `point` and the position on it in its pixels,
  /// the nearest head's edge when `point` is outside every head.
  func headPosition(_ point: NSPoint) -> HeadPoint? {
    guard let frame = displayedFrame else { return nil }
    let distance = { (rect: CGRect) -> CGFloat in
      hypot(
        max(rect.minX - point.x, 0, point.x - rect.maxX),
        max(rect.minY - point.y, 0, point.y - rect.maxY))
    }
    let nearest = zip(frame.heads, headRects).min { distance($0.1) < distance($1.1) }
    guard let (head, rect) = nearest, rect.width > 0, rect.height > 0 else { return nil }
    let x = Int((point.x - rect.minX) / rect.width * CGFloat(head.width))
    let y = Int((rect.maxY - point.y) / rect.height * CGFloat(head.height))
    return HeadPoint(
      head: head.id, x: x.clamped(to: 0...(head.width - 1)),
      y: y.clamped(to: 0...(head.height - 1)))
  }

  private func pointer(_ event: NSEvent, buttons newButtons: UInt8? = nil) {
    guard acceptsInput, let vmID else { return }
    let point = convert(event.locationInWindow, from: nil)
    if dragOutside(event, at: point) { return }
    if !holding {
      // Queued events may still describe an inside position after the pointer exits.
      guard pointerInsideDisplay && isInsideDisplay(point) else {
        releaseInput()
        return
      }
      if !captured {
        // While an agent holds the machine, the user takes over with a click, not by hovering.
        guard !agentHolds else { return }
        grabMouse()
      }
    }
    guard captured else { return }
    if let newButtons { buttons = newButtons }
    let (x, y) = pointerPosition(point)
    model?.pointer(
      id: vmID, x: x, y: y, dx: Int(event.deltaX.rounded()), dy: Int(event.deltaY.rounded()),
      buttons: buttons, relative: holding)
    if buttons == 0 { updateHold() }
  }

  private var agentHolds: Bool {
    vmID.flatMap { model?.agents.agent(using: $0) } != nil
  }
  /// While an agent holds the machine, the click that brings the window
  /// forward takes it over too: AppKit keeps that click from a view that
  /// does not accept it, and a click is the only way in.
  override func acceptsFirstMouse(for event: NSEvent?) -> Bool {
    if resumeOnClick { return true }
    guard let event, agentHolds, !captured else { return false }
    return isInsideDisplay(event)
  }
  /// Takes an agent-held machine over for the click that asked to, or
  /// leaves that to the activation the click started.
  private func takeOver() {
    if pointerInsideDisplay { grabMouse() }
    if captured || !pointerInsideDisplay { takingOver = false }
  }
  override func mouseDown(with event: NSEvent) {
    // A paused machine's display is greyed out; a click on it resumes the
    // machine, as the toolbar's button does.
    if resumeOnClick {
      if let vmID { model?.perform(.resume, id: vmID) }
      return
    }
    // While an agent holds the machine, the press only starts the takeover.
    if agentHolds && !captured { takingOver = isInsideDisplay(event) }
    if declined && isInsideDisplay(event) {
      declined = false
      updateHold()
    }
    pointer(event, buttons: buttons | 1)
  }
  override func mouseUp(with event: NSEvent) {
    // While an agent holds the machine, a click takes it over on release.
    if takingOver { takeOver() }
    pointer(event, buttons: buttons & ~1)
  }
  override func mouseEntered(with event: NSEvent) {
    if hovers && pointerInsideDisplay && !agentHolds { grabMouse() }
  }
  override func mouseExited(with event: NSEvent) {
    if !pointerInsideDisplay { takingOver = false }
    if hovers && !pointerInsideDisplay { releaseInput() }
  }
  override func rightMouseDown(with event: NSEvent) { pointer(event, buttons: buttons | 4) }
  override func rightMouseUp(with event: NSEvent) { pointer(event, buttons: buttons & ~4) }
  override func otherMouseDown(with event: NSEvent) { pointer(event, buttons: buttons | 2) }
  override func otherMouseUp(with event: NSEvent) { pointer(event, buttons: buttons & ~2) }
  override func mouseMoved(with event: NSEvent) { pointer(event) }
  override func mouseDragged(with event: NSEvent) { pointer(event) }
  override func rightMouseDragged(with event: NSEvent) { pointer(event) }
  override func otherMouseDragged(with event: NSEvent) { pointer(event) }
  override func scrollWheel(with event: NSEvent) {
    let point = convert(event.locationInWindow, from: nil)
    guard acceptsInput, isInsideDisplay(point), let vmID,
      captured || !agentHolds,
      !hovers || pointerInsideDisplay
    else { return }
    let (x, y) = pointerPosition(point)
    model?.scroll(wheel.turn(event), id: vmID, x: x, y: y, buttons: buttons, relative: holding)
  }
  override func keyDown(with event: NSEvent) {
    guard acceptsInput, captured, let vmID, !event.isARepeat else { return }
    // Control-Option-R lets go of a held pointer, or else releases captured
    // input: R for release.
    if event.keyCode == 15 && event.modifierFlags.contains([.control, .option]) {
      if holding {
        declined = true
        updateHold()
      } else {
        releaseInput()
      }
      return
    }
    model?.key(Int(event.keyCode), down: true, id: vmID)
  }
  override func keyUp(with event: NSEvent) {
    guard acceptsInput, captured, let vmID else { return }
    model?.key(Int(event.keyCode), down: false, id: vmID)
  }
  override func flagsChanged(with event: NSEvent) {
    guard acceptsInput, captured, let vmID else { return }
    for (code, down) in keys.flagsChanged(event) { model?.key(code, down: down, id: vmID) }
  }
  override func performKeyEquivalent(with event: NSEvent) -> Bool {
    if !captured && event.modifierFlags.contains(.command) { return false }
    if window?.firstResponder === self, acceptsInput, captured {
      keyDown(with: event)
      return true
    }
    return false
  }
}

extension CALayer {
  /// Shows `head`'s surface. A surface the layer already shows may hold new pixels, which the
  /// layer reads only once its contents are set again.
  func show(_ head: DisplayHead) {
    if contents != nil && CFEqual(contents as CFTypeRef, head.surface) { contents = nil }
    contents = head.surface
  }
}
