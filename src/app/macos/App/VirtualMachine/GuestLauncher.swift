import AppKit
import SwiftUI

/// What the menu bar's item opens in seamless mode, where the guest's taskbar
/// does not show: its running windows and its applications. The panel takes
/// the keyboard without activating the app, so the app's other windows stay
/// where they are until the user picks something.
@MainActor
final class GuestLauncher: NSObject, NSWindowDelegate {
  static let shared = GuestLauncher()
  private static let size = CGSize(width: 844, height: 578)
  /// The room around the glass for its shadow, which a window's own shadow
  /// would trace as a chamfered box round corners this large: the shadow's
  /// blur and offset fade out within it, where a narrower one cut them off at
  /// the panel's edge.
  private static let margin: CGFloat = 64
  /// Just under the guest's menus and popups, which show over the launcher,
  /// and over everything else of the app's.
  private static let level = NSWindow.Level(rawValue: NSWindow.Level.popUpMenu.rawValue - 1)
  private var panel: LauncherPanel?
  private var machine: (model: AppModel, id: String)?
  private var clicks: Any?
  private var inside: Any?
  private var actions: NSObjectProtocol?
  private var closed: TimeInterval = 0

  var isOpen: Bool { panel != nil }

  func toggle(model: AppModel, id: String, on screen: NSScreen?) {
    if panel != nil {
      close()
      return
    }
    // The press on the menu bar's item closes the panel before its click ends
    // here, which should not open it again.
    guard ProcessInfo.processInfo.systemUptime - closed > 0.5 else { return }
    guard let area = (screen ?? NSScreen.main)?.visibleFrame else { return }
    model.contents.refreshApplications(id: id)
    let size = Self.size
    let panel = LauncherPanel(
      contentRect: NSRect(
        x: area.midX - size.width / 2, y: area.midY - size.height / 2, width: size.width,
        height: size.height
      ).insetBy(dx: -Self.margin, dy: -Self.margin),
      styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
    panel.isReleasedWhenClosed = false
    panel.isOpaque = false
    panel.backgroundColor = .clear
    panel.hasShadow = false
    panel.hidesOnDeactivate = false
    panel.isFloatingPanel = true
    panel.level = Self.level
    panel.animationBehavior = .documentWindow
    panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
    panel.delegate = self
    panel.contentView = NSHostingView(
      rootView: LauncherView(
        model: model, desktops: model.desktops, contents: model.contents, id: id, size: size
      ) { [weak self] in self?.close() }
      .padding(Self.margin))
    self.panel = panel
    machine = (model, id)
    panel.makeKeyAndOrderFront(nil)
    // SwiftUI's focus may come before the panel is key and then never comes,
    // so the search field takes the keyboard directly once laid out.
    DispatchQueue.main.async { [weak panel] in
      guard let panel, let content = panel.contentView else { return }
      content.layoutSubtreeIfNeeded()
      if let field = content.firstEditableField, panel.firstResponder !== field.currentEditor() {
        panel.makeFirstResponder(field)
      }
    }
    // Clicks elsewhere reach the app only if they land on its own windows;
    // they close the guest's open tray menu first, as they would a Mac menu.
    clicks = NSEvent.addGlobalMonitorForEvents(
      matching: [.leftMouseDown, .rightMouseDown, .otherMouseDown]
    ) { [weak self] _ in
      MainActor.assumeIsolated {
        guard let self else { return }
        if let (model, id) = self.machine, model.trayMenu(id: id)?.window != nil {
          model.trayDismiss(id: id)
        } else {
          self.close()
        }
      }
    }
    // While the guest's tray menu is open, the launcher's presses and keys
    // close it as they would a Mac menu.
    inside = NSEvent.addLocalMonitorForEvents(
      matching: [.leftMouseDown, .rightMouseDown, .otherMouseDown, .keyDown]
    ) { [weak self] event in
      MainActor.assumeIsolated { self?.dismissTrayMenu(for: event) ?? true } ? event : nil
    }
    // What the More menu does takes the user to the app: its open panels,
    // alerts and the console.
    actions = NotificationCenter.default.addObserver(
      forName: NSMenu.willSendActionNotification, object: nil, queue: .main
    ) { [weak self] _ in
      MainActor.assumeIsolated {
        self?.close()
        NSApp.activate(ignoringOtherApps: true)
      }
    }
  }

  /// Closes the launcher, and with it a menu of the guest's that a click on
  /// one of its notification-area icons opened, as a click elsewhere in the
  /// guest would; a menu that went by itself, as the user picked from it,
  /// closes the launcher without that.
  func close(dismissingTray: Bool = true) {
    guard let panel else { return }
    self.panel = nil
    if let (model, id) = machine, dismissingTray { model.trayDismiss(id: id) }
    machine = nil
    closed = ProcessInfo.processInfo.systemUptime
    if let clicks { NSEvent.removeMonitor(clicks) }
    clicks = nil
    if let inside { NSEvent.removeMonitor(inside) }
    inside = nil
    if let actions { NotificationCenter.default.removeObserver(actions) }
    actions = nil
    panel.delegate = nil
    panel.close()
  }

  /// Closes the guest's open tray menu for a press or key in the launcher or
  /// its popover; whether the event carries on, which only a key other than
  /// Escape does, as a Mac menu takes the press that closes it.
  private func dismissTrayMenu(for event: NSEvent) -> Bool {
    guard let panel, let window = event.window, window === panel || window.parent === panel,
      let (model, id) = machine, model.trayMenu(id: id)?.window != nil
    else { return true }
    model.trayDismiss(id: id)
    return event.type == .keyDown && event.keyCode != 53
  }

  /// The launcher goes as another window takes the keyboard, but not for a
  /// press in a guest's menu over it, which closes the launcher once the menu
  /// goes, nor for its own popover.
  func windowDidResignKey(_ notification: Notification) {
    if let event = NSApp.currentEvent, [.leftMouseDown, .rightMouseDown].contains(event.type),
      let window = event.window as? SeamlessWindow,
      window.guest?.kind != .normal || window.isTrayMenu
    {
      return
    }
    // The window taking the keyboard is known once this returns.
    DispatchQueue.main.async { [weak self] in
      guard let panel = self?.panel, !panel.isKeyWindow, NSApp.keyWindow?.parent !== panel
      else { return }
      self?.close()
    }
  }
}

extension NSView {
  fileprivate var firstEditableField: NSTextField? {
    if let field = self as? NSTextField, field.isEditable { return field }
    return subviews.lazy.compactMap(\.firstEditableField).first
  }
}

private final class LauncherPanel: NSPanel {
  override var canBecomeKey: Bool { true }
  override func cancelOperation(_ sender: Any?) { GuestLauncher.shared.close() }
}

private struct LauncherView: View {
  @ObservedObject var model: AppModel
  @ObservedObject var desktops: GuestDesktops
  @ObservedObject var contents: GuestContents
  let id: String
  let size: CGSize
  let close: () -> Void
  @State private var search = ""
  @FocusState private var searching: Bool
  @State private var showsHidden = false

  private static let searchLimit = 32
  /// The icons the header holds at most, which leaves the search field over
  /// 400 points, and each one's side.
  private static let headerIcons = 8
  private static let trayButton: CGFloat = 28
  private static let column: CGFloat = 112.5
  private static let columns = Array(
    repeating: GridItem(.fixed(column), spacing: 0, alignment: .top), count: 7)
  private static let shape = RoundedRectangle(cornerRadius: 28, style: .continuous)

  private var windows: [GuestWindow] {
    let all = (desktops[id]?.windows ?? []).filter { $0.kind == .normal }
    return search.isEmpty ? all : all.filter { $0.title.localizedCaseInsensitiveContains(search) }
  }
  private var applications: [GuestApplication] {
    let all = contents.applications[id] ?? []
    return search.isEmpty ? all : all.filter { $0.name.localizedCaseInsensitiveContains(search) }
  }
  /// The notification area's icons that Windows shows on its taskbar, as
  /// many as the header holds.
  private var shownIcons: [GuestTrayIcon] {
    Array((contents.trayIcons[id] ?? []).filter(\.promoted).prefix(Self.headerIcons))
  }
  /// The rest, as Windows keeps them behind its Show Hidden Icons button.
  private var hiddenIcons: [GuestTrayIcon] {
    let shown = Set(shownIcons.map(\.id))
    return (contents.trayIcons[id] ?? []).filter { !shown.contains($0.id) }
  }

  var body: some View {
    VStack(spacing: 0) {
      HStack(spacing: 15) {
        Image(systemName: "square.grid.2x2").font(.system(size: 22)).foregroundStyle(.secondary)
          .frame(width: 25)
        TextField(model.machine(id: id)?.config.name ?? "", text: $search)
          .textFieldStyle(.plain)
          .font(.system(size: 26))
          .focused($searching)
          .onSubmit(openFirst)
          // Long enough for any application's name; more typed or pasted is
          // cut off.
          .onChange(of: search) { _, text in
            if text.count > Self.searchLimit { search = String(text.prefix(Self.searchLimit)) }
            showsHidden = false
          }
        // The guest's notification area as its taskbar shows it: the hidden
        // icons' button, then the icons the user keeps on the taskbar.
        HStack(spacing: 2) {
          if !hiddenIcons.isEmpty {
            Button {
              showsHidden.toggle()
            } label: {
              Image(systemName: "chevron.down").font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.secondary)
                .rotationEffect(.degrees(showsHidden ? 180 : 0))
                .animation(.easeOut(duration: 0.15), value: showsHidden)
                .frame(width: Self.trayButton, height: Self.trayButton)
                .contentShape(.rect)
            }
            .buttonStyle(.plain)
            .modifier(HoverHighlight())
            .accessibilityLabel(L10n.showHiddenIcons.text)
            .help(L10n.showHiddenIcons.text)
            .popover(isPresented: $showsHidden, arrowEdge: .bottom) { hiddenIconsGrid }
          }
          ForEach(shownIcons) { trayButton($0) }
        }
        .fixedSize()
        Menu {
          VirtualMachineMenu(
            model: model, id: id, confirmation: VMConfirmation.alert(model: model, id: id))
        } label: {
          Image(systemName: "ellipsis").font(.system(size: 20)).foregroundStyle(.secondary)
            .frame(width: 25, height: 25).contentShape(.rect)
        }
        .menuStyle(.button)
        .buttonStyle(.plain)
        .menuIndicator(.hidden)
        .fixedSize()
        .accessibilityLabel(L10n.more.text)
        .help(L10n.more.text)
      }
      .padding(.leading, 21)
      .padding(.trailing, 20)
      .frame(height: 56)
      Divider().padding(.horizontal, 20)
      content
    }
    .frame(width: size.width, height: size.height)
    .clipShape(Self.shape)
    .glassBackground(in: Self.shape)
    .shadow(color: .black.opacity(0.28), radius: 28, y: 14)
    .onAppear { searching = true }
    // SwiftUI gives the focus only to a key window, which the panel may not
    // yet be as the view appears.
    .onReceive(NotificationCenter.default.publisher(for: NSWindow.didBecomeKeyNotification)) { _ in
      searching = true
    }
  }

  @ViewBuilder private var content: some View {
    if contents.applications[id] == nil && windows.isEmpty {
      ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
    } else if applications.isEmpty && windows.isEmpty {
      ContentUnavailableView.search(text: search).frame(maxHeight: .infinity)
    } else {
      ScrollView {
        VStack(alignment: .leading, spacing: 0) {
          if !windows.isEmpty {
            Text(L10n.running.text)
              .font(.system(size: 13, weight: .semibold))
              .foregroundStyle(.secondary)
              .padding(.leading, 1.5)
              .padding(.bottom, 4)
            LazyVGrid(columns: Self.columns, spacing: 0) {
              ForEach(windows, id: \.id) { window in
                LauncherCell(
                  title: window.title, image: contents.windowIcons[id]?[window.id],
                  placeholder: "macwindow"
                ) { open(window) }
              }
            }
            if !applications.isEmpty {
              Divider().padding(.top, 5).padding(.bottom, 11)
            }
          }
          LazyVGrid(columns: Self.columns, spacing: 0) {
            ForEach(applications) { application in
              LauncherCell(
                title: application.name, image: application.icon?.image, placeholder: "app"
              ) { launch(application) }
            }
          }
        }
        .frame(width: Self.column * 7, alignment: .leading)
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.leading, 19.5)
        .padding(.top, windows.isEmpty ? 20 : 14)
        .padding(.bottom, 18)
      }
    }
  }

  /// The hidden icons in a small grid, in a popover from their button, as
  /// Windows shows them over its taskbar.
  private var hiddenIconsGrid: some View {
    let count = min(hiddenIcons.count, 6)
    let columns = Array(repeating: GridItem(.fixed(Self.trayButton), spacing: 4), count: count)
    return PopoverPanel(width: CGFloat(count) * (Self.trayButton + 4) - 4) {
      LazyVGrid(columns: columns, spacing: 4) {
        ForEach(hiddenIcons) { trayButton($0) }
      }
    }
    .onChange(of: hiddenIcons.isEmpty) { _, empty in
      if empty { showsHidden = false }
    }
  }

  private func trayButton(_ icon: GuestTrayIcon) -> some View {
    // A menu the click opened shows over the launcher, which stays.
    TrayButton(icon: icon, dismiss: { if model.trayMenu(id: id)?.window == nil { close() } }) {
      click, point in
      model.trayClick(icon.id, click, at: point, id: id)
    }
    .frame(width: Self.trayButton, height: Self.trayButton)
  }

  private func openFirst() {
    if let window = windows.first {
      open(window)
    } else if let application = applications.first {
      launch(application)
    }
  }

  private func open(_ window: GuestWindow) {
    model.bringForward(window.id, id: id)
    close()
  }

  private func launch(_ application: GuestApplication) {
    model.launch(application.id, id: id)
    close()
  }
}

private struct HoverHighlight: ViewModifier {
  @State private var hovering = false

  func body(content: Content) -> some View {
    content
      .background(
        hovering ? AnyShapeStyle(.quaternary) : AnyShapeStyle(.clear), in: .rect(cornerRadius: 6)
      )
      .onHover { hovering = $0 }
  }
}

private struct TrayButton: View {
  let icon: GuestTrayIcon
  let dismiss: () -> Void
  let click: (TrayClick, NSPoint) -> Void

  var body: some View {
    TrayClickArea(icon: icon, dismiss: dismiss, click: click)
      .modifier(HoverHighlight())
      .help(icon.tip)
  }
}

/// Draws a tray icon and turns presses into the taskbar's clicks, at the
/// icon's middle on the Mac's screens: a press, a second press, and a
/// secondary or Control press. After a press the launcher goes, so that the
/// window the guest's program opens shows, once a second press can no longer
/// follow; a secondary press opens a menu, which shows over the launcher.
private struct TrayClickArea: NSViewRepresentable {
  let icon: GuestTrayIcon
  let dismiss: () -> Void
  let click: (TrayClick, NSPoint) -> Void

  func makeNSView(context: Context) -> TrayClickView { TrayClickView() }

  func updateNSView(_ view: TrayClickView, context: Context) {
    view.image = icon.image?.image
    view.setAccessibilityLabel(icon.tip)
    view.click = click
    view.dismiss = dismiss
  }
}

private final class TrayClickView: NSView {
  var image: NSImage? { didSet { needsDisplay = true } }
  var click: ((TrayClick, NSPoint) -> Void)?
  var dismiss: (() -> Void)?

  override func draw(_ dirtyRect: NSRect) {
    let side: CGFloat = 20
    image?.draw(
      in: NSRect(x: bounds.midX - side / 2, y: bounds.midY - side / 2, width: side, height: side))
  }

  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

  override func mouseDown(with event: NSEvent) {
    if event.modifierFlags.contains(.control) {
      send(.right)
    } else {
      send(event.clickCount == 2 ? .double : event.clickCount == 1 ? .left : nil)
    }
  }

  override func rightMouseDown(with event: NSEvent) { send(.right) }

  override func isAccessibilityElement() -> Bool { true }
  override func accessibilityRole() -> NSAccessibility.Role? { .button }
  override func accessibilityPerformPress() -> Bool {
    send(.left)
    return true
  }
  override func accessibilityPerformShowMenu() -> Bool {
    send(.right)
    return true
  }

  private func send(_ kind: TrayClick?) {
    guard let kind, let window else { return }
    let middle = convert(NSPoint(x: bounds.midX, y: bounds.midY), to: nil)
    click?(kind, window.convertPoint(toScreen: middle))
    switch kind {
    case .right: break
    case .double: dismiss?()
    case .left:
      DispatchQueue.main.asyncAfter(deadline: .now() + NSEvent.doubleClickInterval) {
        [weak self] in
        if let self, self.window?.isVisible == true { self.dismiss?() }
      }
    }
  }
}

private struct LauncherCell: View {
  let title: String
  let image: NSImage?
  let placeholder: String
  let action: () -> Void
  @State private var hovering = false

  var body: some View {
    Button(action: action) {
      VStack(spacing: 9) {
        Group {
          if let image {
            Image(nsImage: image).resizable().interpolation(.high)
          } else {
            Image(systemName: placeholder).resizable().scaledToFit().padding(10)
              .foregroundStyle(.secondary)
          }
        }
        .frame(width: 61, height: 61)
        Text(title).font(.system(size: 13)).lineLimit(1)
      }
      .padding(.vertical, 8)
      .padding(.horizontal, 5)
      .frame(maxWidth: .infinity)
      .contentShape(.rect)
      .background(
        hovering ? AnyShapeStyle(.quaternary) : AnyShapeStyle(.clear), in: .rect(cornerRadius: 14))
    }
    .buttonStyle(.plain)
    .onHover { hovering = $0 }
    .help(title)
  }
}
