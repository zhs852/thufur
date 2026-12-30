import AppKit
import Combine

/// Maps each guest head to a Mac display's visible frame in list order so pointer coordinates stay absolute.
@MainActor
final class SeamlessController: NSObject, NSWindowDelegate {
  let id: String
  private weak var model: AppModel?
  private var windows: [UInt64: SeamlessWindow] = [:]
  private var listed: [GuestWindow] = []
  private var frame: DisplayFrame?
  private var hostModes: [UInt32: CGSize] = [:]
  private var updates: AnyCancellable?
  private var observers: [NSObjectProtocol] = []
  private var keyUpMonitor: Any?
  /// Active only while a guest window lets the pointer through.
  private var pointerMonitors: [Any] = []
  private var buttons: UInt8 = 0
  private var keys = GuestKeys()
  private var wheel = GuestWheel()
  private var cursor = NSCursor.arrow
  private var focused = false
  /// Set while the app moves a window, so the move is not sent back.
  private var placing = false
  private var zooming: Set<UInt64> = []
  private var press: (id: UInt64, frame: GuestWindow.Frame, grab: NSPoint)?
  /// Tracked locally so a dragged window follows the Mac pointer directly instead of waiting for guest frames.
  private var drag: (id: UInt64, grab: NSPoint)?
  /// Holds the drop target until the guest's window list settles; apps that move their own window lag behind the pointer.
  private var dropped: (id: UInt64, frame: GuestWindow.Frame, sent: Bool, until: Date)?
  /// Tracks a menu opened from a launcher tray click so it stays above the launcher in the background.
  private var trayMenu: (icon: UInt32, window: UInt64?, until: Date, before: Set<UInt64>)?
  var openTrayMenu: (icon: UInt32, window: UInt64?)? { trayMenu.map { ($0.icon, $0.window) } }
  /// Window requested from outside the app; activates the app only once a new focused window arrives.
  private var awaited: (front: UInt64?, until: Date)?
  /// Tracks windows already brought forward so reappearing ones don't steal focus again.
  private var known: Set<UInt64>?
  /// Windows brought forward that stay first until the guest's list says so.
  private var raising: [UInt64: Date] = [:]
  private var hold: GuestHold?
  private var holder: UInt64?
  /// Guest pointer position during a hold, used to warp the Mac pointer on release.
  private var guestPointer: GuestPosition?
  /// The user let go of a held pointer, which stays free until they click.
  private var declined = false
  /// Waits for the console to leave full screen first; hiding a full-screen window leaves an empty Space.
  private var leavingFullScreen: NSObjectProtocol?
  private var restoresFullScreen = false

  init(model: AppModel, id: String) {
    self.model = model
    self.id = id
  }

  var console: NSWindow? {
    NSApp.windows.first {
      !($0 is SeamlessWindow) && WindowView.console(in: $0.contentView)?.consoleID == id
    }
  }

  func start() {
    guard let console, console.styleMask.contains(.fullScreen) else { return begin() }
    restoresFullScreen = true
    leavingFullScreen = NotificationCenter.default.addObserver(
      forName: NSWindow.didExitFullScreenNotification, object: console, queue: .main
    ) { [weak self] _ in
      MainActor.assumeIsolated { self?.begin() }
    }
    console.toggleFullScreen(nil)
  }

  private func begin() {
    if let leavingFullScreen { NotificationCenter.default.removeObserver(leavingFullScreen) }
    leavingFullScreen = nil
    model?.input(.seamless, id: id, fields: SwitchRequest(on: true))
    updates = model?.displayChanges.sink { [weak self] changed in
      guard let self, changed == self.id else { return }
      self.present()
    }
    let center = NotificationCenter.default
    observers.append(
      center.addObserver(
        forName: NSApplication.didChangeScreenParametersNotification, object: nil, queue: .main
      ) { [weak self] _ in
        MainActor.assumeIsolated {
          self?.hostModes.removeAll()
          self?.reportHostModes()
          self?.place()
        }
      })
    observers.append(
      center.addObserver(
        forName: NSApplication.didResignActiveNotification, object: nil, queue: .main
      ) { [weak self] _ in
        MainActor.assumeIsolated { self?.releaseInput() }
      })
    // AppKit consumes Command-key releases before they reach the view.
    keyUpMonitor = NSEvent.addLocalMonitorForEvents(matching: .keyUp) { [weak self] event in
      let handled = MainActor.assumeIsolated {
        guard let self, event.modifierFlags.contains(.command),
          let window = NSApp.keyWindow as? SeamlessWindow, window.delegate === self
        else { return false }
        self.key(event.keyCode, down: false)
        return true
      }
      return handled ? nil : event
    }
    reportHostModes()
    present()
    if let desktop = model?.desktops[id] { update(desktop) }
  }

  func stop() {
    if let leavingFullScreen {
      // Seamless mode ends before it began: the console stays as it is.
      NotificationCenter.default.removeObserver(leavingFullScreen)
      self.leavingFullScreen = nil
      return
    }
    if let keyUpMonitor { NSEvent.removeMonitor(keyUpMonitor) }
    keyUpMonitor = nil
    watchPointer(false)
    model?.input(.seamless, id: id, fields: SwitchRequest(on: false))
    updates = nil
    for observer in observers { NotificationCenter.default.removeObserver(observer) }
    observers.removeAll()
    releaseInput()
    for window in windows.values { close(window) }
    windows.removeAll()
    listed.removeAll()
    known = nil
    raising.removeAll()
    frame = nil
    showConsole()
    if restoresFullScreen, model?.machine(id: id)?.state.status.active == true,
      let console, !console.styleMask.contains(.fullScreen)
    {
      console.toggleFullScreen(nil)
    }
  }

  func update(_ machine: Machine) {
    guard leavingFullScreen == nil else { return }
    if hold != machine.state.pointerHeld {
      hold = machine.state.pointerHeld
      if hold == nil { declined = false }
    }
    checkHold()
  }

  func update(_ desktop: GuestDesktop) {
    guard leavingFullScreen == nil else { return }
    follow(desktop.pointer)
    guestPointer = desktop.pointerPosition
    guard let windows = desktop.windows else {
      // The guest cannot list its windows, so the console shows it whole.
      for window in self.windows.values { window.orderOut(nil) }
      if !listed.isEmpty || console?.isVisible == false { showConsole() }
      listed = []
      return
    }
    if console?.isVisible == true { console?.orderOut(nil) }
    let shown = windows.filter { !$0.minimized }
    if known == nil { known = Set(shown.map(\.id)) }
    guard shown != listed else { return }
    listed = shown
    // A window that moves at its size while the button is down is being
    // dragged by its title bar.
    if let press, drag == nil, let guest = shown.first(where: { $0.id == press.id }),
      guest.frame.width == press.frame.width, guest.frame.height == press.frame.height,
      guest.frame.x != press.frame.x || guest.frame.y != press.frame.y
    {
      drag = (press.id, press.grab)
    }
    settleDrop()
    followTrayMenu()
    place()
    raiseTrayMenu()
  }

  /// Matches the first new menu, popup, or owned topmost window (e.g. Steam's browser menu) to the tray click.
  private func followTrayMenu() {
    guard let menu = trayMenu else { return }
    if let window = menu.window {
      guard !listed.contains(where: { $0.id == window }) else { return }
      trayMenu = nil
      GuestLauncher.shared.close(dismissingTray: false)
    } else if let arrived = listed.first(where: {
      ([.menu, .popup].contains($0.kind) || ($0.topmost && $0.owner != nil))
        && !menu.before.contains($0.id)
    }), Date.now < menu.until {
      trayMenu?.window = arrived.id
    } else if Date.now >= menu.until {
      trayMenu = nil
    }
  }

  private func raiseTrayMenu() {
    guard let id = trayMenu?.window, let window = windows[id] else { return }
    window.orderFrontRegardless()
  }

  func dismissTray() {
    guard trayMenu != nil else { return }
    trayMenu = nil
    model?.input(.trayDismiss, id: id)
  }

  /// Snaps the guest window to the drop target unless the guest resized it (e.g. Windows Snap).
  private func settleDrop() {
    guard let drop = dropped else { return }
    guard Date.now < drop.until, let guest = listed.first(where: { $0.id == drop.id }),
      guest.frame.width == drop.frame.width, guest.frame.height == drop.frame.height
    else {
      dropped = nil
      return
    }
    if guest.frame == drop.frame {
      dropped = nil
    } else if !drop.sent {
      dropped?.sent = true
      send(drop.frame, of: drop.id)
    }
  }

  private func screen(head: UInt32) -> NSScreen? {
    let heads = frame?.heads.map(\.id).sorted() ?? [0]
    guard let index = heads.firstIndex(of: head), index < NSScreen.screens.count else { return nil }
    return NSScreen.screens[index]
  }

  /// Uses one scale for both axes so guest windows keep their aspect ratio regardless of guest mode.
  private func scale(head: UInt32, on screen: NSScreen) -> (CGSize, CGFloat)? {
    let area = screen.visibleFrame
    let size =
      frame?.heads.first { $0.id == head }.map { CGSize(width: $0.width, height: $0.height) }
      ?? hostModes[head]
    guard let size, size.width > 0, size.height > 0 else { return nil }
    return (size, min(area.width / size.width, area.height / size.height))
  }

  private func reportHostModes() {
    guard let model, let machine = model.machine(id: id) else { return }
    let physical =
      UserDefaults.standard.object(forKey: AppPreference.physicalResolution.rawValue) as? Bool
      ?? true
    let minimum = machine.config.guest.kind.minimumDisplaySize
    let heads = frame?.heads.map(\.id).sorted() ?? [0]
    for head in heads {
      guard let screen = screen(head: head) else { continue }
      let area = physical ? screen.convertRectToBacking(screen.visibleFrame) : screen.visibleFrame
      let size = CGSize(
        width: max(area.width.rounded(), minimum.width),
        height: max(area.height.rounded(), minimum.height))
      guard hostModes[head] != size else { continue }
      hostModes[head] = size
      model.offerMode(
        id: id, head: head, width: Int(size.width), height: Int(size.height),
        refresh: screen.maximumFramesPerSecond * 1000)
    }
  }

  private func placement(_ window: GuestWindow) -> NSRect? {
    guard let screen = screen(head: window.head),
      let (_, scale) = scale(head: window.head, on: screen)
    else { return nil }
    let area = screen.visibleFrame
    let box = window.frame
    return NSRect(
      x: area.minX + CGFloat(box.x) * scale,
      y: area.maxY - CGFloat(box.y + box.height) * scale,
      width: CGFloat(box.width) * scale, height: CGFloat(box.height) * scale)
  }

  /// Insets rounded windows by 1 px so Windows' own border doesn't double up with macOS's shadow.
  private func showPicture(_ guest: GuestWindow, in window: SeamlessWindow) {
    guard let screen = screen(head: guest.head),
      let (size, scale) = scale(head: guest.head, on: screen)
    else { return }
    guard !awaitsSurface(guest) else { return }
    // A popup's margin, which holds a shadow of its own or as a crop what lies
    // under it, would show as an outline in macOS's shadow.
    let shadow =
      guest.kind == .normal || guest.kind != .overlay && own(guest)?.fillsFrame == true
    if window.hasShadow != shadow { window.hasShadow = shadow }
    let box = guest.frame
    let rim: CGFloat = guest.radius > 0 && box.width > 2 && box.height > 2 ? 1 : 0
    let surface = own(guest).map { CGSize(width: $0.width, height: $0.height) } ?? size
    let source =
      own(guest) == nil
      ? CGRect(x: box.x, y: box.y, width: box.width, height: box.height)
      : CGRect(origin: .zero, size: surface)
    let part = source.insetBy(dx: rim, dy: rim)
    // The surface's rows run downward and the unit square's upward.
    window.view.show(
      crop: CGRect(
        x: part.minX / surface.width, y: 1 - part.maxY / surface.height,
        width: part.width / surface.width, height: part.height / surface.height),
      radius: (CGFloat(guest.radius) - rim) * scale, inset: rim * scale)
  }

  private func place() {
    let ids = Set(listed.map(\.id))
    let gone = windows.filter { !ids.contains($0.key) }
    for id in gone.keys { windows[id] = nil }
    let arrived = listed.filter {
      windows[$0.id] == nil && $0.kind == .normal && $0.id != trayMenu?.window
    }
    placing = true
    defer { placing = false }
    for guest in listed {
      guard let rect = placement(guest), shows(guest) else {
        windows[guest.id]?.orderOut(nil)
        continue
      }
      let window = windows[guest.id] ?? makeWindow(guest)
      let wasMaximized = window.guest?.maximized
      window.follow(guest, trayMenu: guest.id == trayMenu?.window)
      if window.frame != rect && drag?.id != guest.id && dropped?.id != guest.id
        && !window.inLiveResize && !zooming.contains(guest.id)
      {
        if window.isVisible, let wasMaximized, wasMaximized != guest.maximized {
          zoom(window, to: rect, id: guest.id)
        } else {
          window.setFrame(rect, display: false)
        }
      }
      showPicture(guest, in: window)
    }
    restack()
    present()
    follow(arrived: arrived.filter { windows[$0.id] != nil })
    watchPointer(listed.contains(where: mayBeClear))
    // The launcher keeps the keyboard while it is open, whatever the guest
    // focuses then, as when its tray menu closes.
    let normal = listed.filter { $0.kind == .normal && windows[$0.id]?.isTrayMenu == false }
    let front =
      normal.first(where: \.focused)
      ?? (gone.values.contains(where: \.isKeyWindow) ? normal.first : nil)
    if NSApp.isActive, !GuestLauncher.shared.isOpen, let front, let window = windows[front.id],
      !window.isKeyWindow
    {
      window.makeKey()
    }
    // As the key window closes, AppKit brings the app's next window over the
    // other apps' windows, unless another is key already.
    for window in gone.values { close(window) }
  }

  /// Transparent click-through windows (e.g. desktop pets) need global pointer moves to learn when the cursor enters their opaque area.
  private func watchPointer(_ on: Bool) {
    guard on == pointerMonitors.isEmpty else { return }
    guard on else {
      pointerMonitors.forEach(NSEvent.removeMonitor)
      pointerMonitors.removeAll()
      return
    }
    let elsewhere = NSEvent.addGlobalMonitorForEvents(matching: .mouseMoved) { [weak self] _ in
      MainActor.assumeIsolated {
        guard let self else { return }
        self.letPointerThrough()
        let point = NSEvent.mouseLocation
        guard self.reachesGuest(point), let (x, y) = self.position(point) else { return }
        self.model?.pointer(id: self.id, x: x, y: y, buttons: self.buttons)
      }
    }
    let inApp = NSEvent.addLocalMonitorForEvents(matching: .mouseMoved) { [weak self] event in
      MainActor.assumeIsolated { self?.letPointerThrough() }
      return event
    }
    pointerMonitors = [elsewhere, inApp].compactMap { $0 }
  }

  /// Hides overlays and full-head borderless crops (e.g. desktop pets) that would cover the Mac with the guest desktop.
  private func shows(_ guest: GuestWindow) -> Bool {
    guard own(guest) == nil else { return true }
    // A window waits for its picture, and one that has a picture keeps it.
    guard !awaitsSurface(guest) else { return windows[guest.id] != nil }
    guard guest.kind != .overlay else { return false }
    guard guest.radius == 0, !guest.maximized,
      let head = frame?.heads.first(where: { $0.id == guest.head })
    else { return true }
    return guest.frame.width < head.width || guest.frame.height < head.height
  }

  func expectWindow() {
    awaited = (listed.first { $0.focused }?.id, .now + 15)
  }

  /// Brings new windows forward because Windows places new windows of background processes behind
  /// the foreground; steals keyboard focus only if the app is active or awaiting a window.
  private func follow(arrived: [GuestWindow]) {
    let expected = awaited.map { Date.now < $0.until } ?? false
    for guest in arrived.reversed() {
      guard let window = windows[guest.id],
        known?.insert(guest.id).inserted == true || expected
      else { continue }
      control(guest.id, .activate)
      raising[guest.id] = .now + 2
      window.orderFrontRegardless()
    }
    guard let awaited else { return }
    guard expected else {
      self.awaited = nil
      return
    }
    guard
      let front = listed.first(where: {
        $0.focused && $0.kind == .normal && $0.id != trayMenu?.window
      }),
      front.id != awaited.front, let window = windows[front.id]
    else { return }
    self.awaited?.front = front.id
    takeFront(window)
  }

  /// Makes the window main and key before activating so macOS brings only this window forward.
  func takeFront(_ window: SeamlessWindow) {
    window.orderFrontRegardless()
    window.makeMain()
    window.makeKey()
    NSApp.activate(ignoringOtherApps: true)
  }

  private func raisedFirst(_ ids: [UInt64]) -> [UInt64] {
    ids.filter { raising[$0] != nil } + ids.filter { raising[$0] == nil }
  }

  private func makeWindow(_ guest: GuestWindow) -> SeamlessWindow {
    let window = SeamlessWindow(guest: guest, controller: self)
    window.delegate = self
    windows[guest.id] = window
    return window
  }

  /// Moves only out-of-order windows so the rest keep their z-order relative to other apps' windows.
  private func restack() {
    raising = raising.filter { $0.value > .now }
    let shown = raisedFirst(
      listed.filter { windows[$0.id] != nil && placement($0) != nil && shows($0) }.map(\.id))
    let onScreen = NSApp.orderedWindows.compactMap { window -> UInt64? in
      guard let id = (window as? SeamlessWindow)?.guest?.id, windows[id] === window else {
        return nil
      }
      return id
    }
    guard
      shown != onScreen.filter(shown.contains)
        || shown.contains(where: { windows[$0]?.isVisible == false })
    else { return }
    var settled = Set<UInt64>()
    var reached = -1
    for id in onScreen {
      guard let place = shown.firstIndex(of: id), place > reached else { continue }
      settled.insert(id)
      reached = place
    }
    var above: SeamlessWindow?
    for id in shown {
      guard let window = windows[id] else { continue }
      if !settled.contains(id) || !window.isVisible {
        if let above {
          window.order(.below, relativeTo: above.windowNumber)
        } else {
          window.orderFront(nil)
        }
      }
      above = window
    }
  }

  private func own(_ guest: GuestWindow) -> DisplayHead? {
    guest.surface.flatMap { id in
      frame?.windows.first { $0.id == id }
        ?? (id == guest.head ? frame?.heads.first { $0.id == id } : nil)
    }
  }

  private func awaitsSurface(_ guest: GuestWindow) -> Bool {
    guest.surface != nil && own(guest) == nil
  }

  private func present() {
    guard let next = model?.frame(id: id) else { return }
    let changed =
      frame?.heads.map(\.id) != next.heads.map(\.id)
      || zip(frame?.heads ?? [], next.heads).contains {
        $0.width != $1.width || $0.height != $1.height
      }
    frame = next
    for window in windows.values {
      guard let guest = window.guest, !awaitsSurface(guest),
        let surface = own(guest) ?? next.heads.first(where: { $0.id == guest.head })
      else { continue }
      if window.view.show(surface) { showPicture(guest, in: window) }
    }
    letPointerThrough()
    let pictured = listed.contains { windows[$0.id] == nil && own($0) != nil }
    if changed || pictured {
      reportHostModes()
      place()
    }
  }

  private func close(_ window: SeamlessWindow) {
    window.delegate = nil
    window.orderOut(nil)
  }

  private func showConsole() {
    guard let console else {
      model?.openConsole(id: id)
      return
    }
    console.makeKeyAndOrderFront(nil)
  }

  func windowDidBecomeKey(_ notification: Notification) {
    guard let window = notification.object as? SeamlessWindow, let guest = window.guest else {
      return
    }
    if !focused {
      focused = true
      model?.focus(true, id: id)
    }
    raising = raising.filter { $0.key == guest.id }
    if !guest.focused { control(guest.id, .activate) }
  }

  func windowDidResignKey(_ notification: Notification) {
    // Another of the guest's windows may take the key status next.
    DispatchQueue.main.async { [weak self] in
      guard let self, self.focused, !(NSApp.keyWindow is SeamlessWindow) else { return }
      self.focused = false
      self.releaseInput()
      self.model?.focus(false, id: self.id)
    }
  }

  func windowShouldClose(_ sender: NSWindow) -> Bool {
    if let guest = (sender as? SeamlessWindow)?.guest { control(guest.id, .close) }
    return false
  }

  func windowDidMove(_ notification: Notification) { moved(notification) }
  func windowDidResize(_ notification: Notification) { moved(notification) }
  /// The guest may have kept a size of its own.
  func windowDidEndLiveResize(_ notification: Notification) { place() }

  private func zoom(_ window: SeamlessWindow, to rect: NSRect, id: UInt64) {
    zooming.insert(id)
    NSAnimationContext.runAnimationGroup { context in
      context.duration = window.animationResizeTime(rect)
      window.animator().setFrame(rect, display: true)
    } completionHandler: { [weak self] in
      MainActor.assumeIsolated {
        self?.zooming.remove(id)
        self?.place()
      }
    }
  }

  private func moved(_ notification: Notification) {
    guard !placing, let window = notification.object as? SeamlessWindow, let guest = window.guest,
      !zooming.contains(guest.id),
      let frame = guestFrame(of: window, on: guest.head)
    else { return }
    send(frame, of: guest.id)
  }

  private func guestFrame(of window: NSWindow, on head: UInt32) -> GuestWindow.Frame? {
    guard let screen = screen(head: head), let (_, scale) = scale(head: head, on: screen)
    else { return nil }
    let area = screen.visibleFrame
    let rect = window.frame
    return GuestWindow.Frame(
      x: Int(((rect.minX - area.minX) / scale).rounded()),
      y: Int(((area.maxY - rect.maxY) / scale).rounded()),
      width: Int((rect.width / scale).rounded()),
      height: Int((rect.height / scale).rounded()))
  }

  private func send(_ frame: GuestWindow.Frame, of window: UInt64) {
    control(window, .frame(frame))
  }

  func bringForward(_ id: UInt64) {
    control(id, .activate)
    guard let window = windows[id] else {
      expectWindow()
      return
    }
    takeFront(window)
  }

  func trayClick(_ icon: UInt32, _ click: TrayClick, at point: NSPoint) {
    let first = frame?.heads.first
    let place =
      onHead(point).map { head, x, y in
        (
          head.id, UInt32(Int(x).clamped(to: 0...max(head.width - 1, 0))),
          UInt32(Int(y).clamped(to: 0...max(head.height - 1, 0)))
        )
      } ?? (first?.id ?? 0, UInt32(max(first?.width ?? 0, 0) / 2), 0)
    model?.input(
      .trayClick, id: id,
      fields: TrayClickRequest(icon: icon, click: click, head: place.0, x: place.1, y: place.2))
    // Either click may open a menu, as Steam's primary one does.
    trayMenu = (icon, nil, .now + 3, Set(listed.map(\.id)))
    if click != .right { expectWindow() }
  }

  func minimize(_ window: SeamlessWindow) {
    if let guest = window.guest { control(guest.id, .minimize) }
  }

  private func control(_ window: UInt64, _ control: WindowControl) {
    model?.input(.window, id: id, fields: WindowRequest(window: window, control: control))
  }

  private func position(_ point: NSPoint) -> (x: Int, y: Int)? {
    guard let frame, frame.width > 0, frame.height > 0, let (head, x, y) = onHead(point) else {
      return nil
    }
    return (
      Int((Double(head.x - frame.x) + x) / Double(frame.width) * 32767).clamped(to: 0...32767),
      Int((Double(head.y - frame.y) + y) / Double(frame.height) * 32767).clamped(to: 0...32767)
    )
  }

  private func onHead(_ point: NSPoint) -> (DisplayHead, x: Double, y: Double)? {
    for head in frame?.heads ?? [] {
      guard let screen = screen(head: head.id), NSMouseInRect(point, screen.visibleFrame, false),
        let (_, scale) = scale(head: head.id, on: screen)
      else { continue }
      let area = screen.visibleFrame
      return (head, (point.x - area.minX) / scale, (area.maxY - point.y) / scale)
    }
    return nil
  }

  func pointer(
    _ event: NSEvent, in window: SeamlessWindow, press button: UInt8 = 0, down: Bool = false
  ) {
    let point = window.convertPoint(toScreen: event.locationInWindow)
    // A press can come before the window lets the pointer through.
    if down, holder == nil, !covers(window, point) { return }
    let held = buttons & 1 != 0
    buttons = down ? buttons | button : buttons & ~button
    // A release the app missed, as when it landed outside its windows, still
    // releases: the Mac's buttons are the truth.
    buttons &= Self.pressedButtons | (down ? button : 0)
    if buttons != 0 || overWindow(point) { shownCursor.set() }
    if down, declined { declined = false }
    // The pointer changes between the tablet and the mouse only with no
    // button held, since a press does not carry over from one to the other.
    if holder == nil, buttons == 0, holds(window), let guest = window.guest {
      holder = guest.id
      CGAssociateMouseAndMouseCursorPosition(0)
      NSCursor.hide()
    }
    if holder != nil {
      model?.pointer(
        id: id, dx: Int(event.deltaX.rounded()), dy: Int(event.deltaY.rounded()),
        buttons: buttons, relative: true)
      checkHold()
      return
    }
    if button == 1, down, let guest = window.guest {
      let origin = window.frame.origin
      press = (guest.id, guest.frame, NSPoint(x: point.x - origin.x, y: point.y - origin.y))
      if dropped?.id == guest.id { dropped = nil }
    } else if held, buttons & 1 == 0 {
      if let drag, let moving = windows[drag.id] {
        placing = true
        moving.setFrameOrigin(NSPoint(x: point.x - drag.grab.x, y: point.y - drag.grab.y))
        placing = false
        if let guest = moving.guest, let frame = guestFrame(of: moving, on: guest.head) {
          dropped = (drag.id, frame, false, .now + 2)
          // A guest that keeps its window where it was sends no new list.
          DispatchQueue.main.asyncAfter(deadline: .now() + 2.1) { [weak self] in
            self?.settleDrop()
            self?.place()
          }
        }
      }
      press = nil
      drag = nil
      place()
    }
    if let drag, let moving = windows[drag.id] {
      placing = true
      moving.setFrameOrigin(NSPoint(x: point.x - drag.grab.x, y: point.y - drag.grab.y))
      placing = false
    }
    // The key window receives the pointer's moves wherever it is.
    if buttons == 0, !held, !reachesGuest(point) { return }
    guard let (x, y) = position(point) else { return }
    model?.pointer(id: id, x: x, y: y, buttons: buttons)
  }

  private func overWindow(_ point: NSPoint) -> Bool {
    let number = NSWindow.windowNumber(at: point, belowWindowWithWindowNumber: 0)
    return windows.values.contains { $0.windowNumber == number && covers($0, point) }
  }

  /// Suppresses pointer moves outside guest windows during a pointer hold so they don't rotate a game camera.
  private func reachesGuest(_ point: NSPoint) -> Bool {
    if overWindow(point) { return true }
    guard hold == nil else { return false }
    let front = listed.lazy.compactMap { self.windows[$0.id] }
      .first { $0.isVisible && self.covers($0, point) }
    guard let front else { return true }
    guard front.guest?.kind == .overlay else { return false }
    let number = NSWindow.windowNumber(at: point, belowWindowWithWindowNumber: 0)
    return NSWindow.windowNumbers(options: .allApplications)?
      .prefix { $0.intValue != number }
      .contains { $0.intValue == front.windowNumber } ?? false
  }

  private func mayBeClear(_ guest: GuestWindow) -> Bool {
    own(guest) != nil && (guest.kind == .overlay || !guest.resizable && !guest.maximized)
  }

  private func covers(_ window: SeamlessWindow, _ point: NSPoint) -> Bool {
    let frame = window.frame
    guard let guest = window.guest, NSMouseInRect(point, frame, false) else { return false }
    guard mayBeClear(guest), let picture = own(guest) else { return true }
    return picture.covers(
      CGPoint(
        x: (point.x - frame.minX) / frame.width, y: (frame.maxY - point.y) / frame.height))
  }

  /// Toggles `ignoresMouseEvents` over transparent areas because macOS hit-tests transparent layers;
  /// skips changes while a button is held.
  private func letPointerThrough() {
    let point = NSEvent.mouseLocation
    let held = NSEvent.pressedMouseButtons != 0
    for window in windows.values {
      let overlay = window.guest?.kind == .overlay
      let through = overlay || (NSMouseInRect(point, window.frame, false) && !covers(window, point))
      if window.ignoresMouseEvents != through, overlay || !held {
        window.ignoresMouseEvents = through
      }
    }
  }

  private func holds(_ window: SeamlessWindow?) -> Bool {
    guard let window, let guest = window.guest, let hold, !declined, NSApp.isActive,
      window.isKeyWindow, guest.kind == .normal, guest.head == hold.head
    else { return false }
    let area = hold.frame
    let inside = NSPoint(
      x: CGFloat(area.x) + CGFloat(area.width) / 2, y: CGFloat(area.y) + CGFloat(area.height) / 2)
    let box = guest.frame
    return NSRect(x: box.x, y: box.y, width: box.width, height: box.height).contains(inside)
  }

  private func checkHold() {
    if let holder, buttons == 0, !holds(windows[holder]) { endHold() }
  }

  /// Warps the Mac pointer to the guest's position so absolute tablet input resumes seamlessly.
  private func endHold() {
    guard holder != nil else { return }
    holder = nil
    if let guestPointer, let screen = screen(head: guestPointer.head),
      let (_, scale) = scale(head: guestPointer.head, on: screen),
      let top = NSScreen.screens.first?.frame.maxY
    {
      let area = screen.visibleFrame
      CGWarpMouseCursorPosition(
        CGPoint(
          x: area.minX + (CGFloat(guestPointer.x) + 0.5) * scale,
          y: top - (area.maxY - (CGFloat(guestPointer.y) + 0.5) * scale)))
    }
    CGAssociateMouseAndMouseCursorPosition(1)
    NSCursor.unhide()
  }

  func releaseHold() -> Bool {
    guard holder != nil else { return false }
    declined = true
    endHold()
    shownCursor.set()
    return true
  }

  private static var pressedButtons: UInt8 {
    let mac = NSEvent.pressedMouseButtons
    return (mac & 1 != 0 ? 1 : 0) | (mac & 4 != 0 ? 2 : 0) | (mac & 2 != 0 ? 4 : 0)
  }

  func scroll(_ event: NSEvent, in window: NSWindow) {
    guard let (x, y) = position(window.convertPoint(toScreen: event.locationInWindow)) else {
      return
    }
    model?.scroll(
      wheel.turn(event), id: id, x: x, y: y, buttons: buttons, relative: holder != nil)
  }

  func key(_ code: UInt16, down: Bool) {
    model?.key(Int(code), down: down, id: id)
  }

  func flagsChanged(_ event: NSEvent) {
    for (code, down) in keys.flagsChanged(event) { model?.key(code, down: down, id: id) }
  }

  func pointerOver() {
    if overWindow(NSEvent.mouseLocation) { shownCursor.set() }
  }

  /// Shows the arrow after the user releases a hold because holding programs often hide their cursor.
  private var shownCursor: NSCursor { hold != nil && declined ? .arrow : cursor }

  private func follow(_ shape: GuestPointer) {
    let next = shape.cursor
    guard next !== cursor else { return }
    cursor = next
    pointerOver()
  }

  private func releaseInput() {
    endHold()
    buttons = 0
    keys.reset()
    model?.release(id: id)
  }
}

extension GuestPointer {
  /// macOS has no public wait cursor, so `.wait` maps to `.arrow`.
  @MainActor fileprivate var cursor: NSCursor {
    switch self {
    case .arrow, .wait: .arrow
    case .text: .iBeam
    case .hand: .pointingHand
    case .cross: .crosshair
    case .notAllowed: .operationNotAllowed
    case .move: .openHand
    case .resizeVertical: .resizeUpDown
    case .resizeHorizontal: .resizeLeftRight
    case .resizeDown:
      if #available(macOS 15, *) {
        .frameResize(position: .topLeft, directions: .all)
      } else {
        .arrow
      }
    case .resizeUp:
      if #available(macOS 15, *) {
        .frameResize(position: .topRight, directions: .all)
      } else {
        .arrow
      }
    case .hidden: .blank
    }
  }
}
