import AppKit
import Combine

enum MenuBarIcon: String, CaseIterable, Identifiable {
  case always, running, seamless, never
  var id: Self { self }
  var label: String {
    switch self {
    case .always: L10n.menuBarIconAlways.text
    case .running: L10n.menuBarIconRunning.text
    case .seamless: L10n.menuBarIconSeamless.text
    case .never: L10n.menuBarIconNever.text
    }
  }
}

extension UserDefaults {
  /// Observable under the name of its default, unlike the item's own saved
  /// visibility, which would otherwise call back while the item changes it.
  @objc fileprivate dynamic var menuBarIcon: String? {
    string(forKey: AppPreference.menuBarIcon.rawValue)
  }
}

@MainActor
final class MenuBarItem: NSObject {
  private let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
  private weak var model: AppModel?
  private var updates: [AnyCancellable] = []
  private var icon = MenuBarIcon.seamless { didSet { updateVisibility() } }
  private var running = false { didSet { updateVisibility() } }
  private var seamless = false { didSet { updateVisibility() } }

  init(model: AppModel) {
    self.model = model
    super.init()
    guard let button = item.button else { return }
    button.image = Self.icon
    button.setAccessibilityLabel("Thufur")
    button.target = self
    button.action = #selector(clicked(_:))
    button.sendAction(on: [.leftMouseUp, .rightMouseUp])
    updates = [
      model.$machines.sink { [weak self] in
        self?.running = $0.contains { $0.state.status.active }
      },
      model.$seamlessIDs.sink { [weak self] in self?.seamless = !$0.isEmpty },
      UserDefaults.standard.publisher(for: \.menuBarIcon).sink { [weak self] in
        self?.icon = $0.flatMap(MenuBarIcon.init) ?? .seamless
      },
    ]
  }

  private func updateVisibility() {
    let visible =
      switch icon {
      case .always: true
      case .running: running
      case .seamless: seamless
      case .never: false
      }
    if item.isVisible != visible { item.isVisible = visible }
  }

  @objc private func clicked(_ button: NSStatusBarButton) {
    guard let model else { return }
    let event = NSApp.currentEvent
    let secondary = event?.type == .rightMouseUp || event?.modifierFlags.contains(.control) == true
    if !secondary, model.seamlessIDs.count == 1, let id = model.seamlessIDs.first {
      GuestLauncher.shared.toggle(model: model, id: id, on: button.window?.screen)
    } else {
      GuestLauncher.shared.close()
      item.menu = menu(model)
      button.performClick(nil)
      item.menu = nil
    }
  }

  private func menu(_ model: AppModel) -> NSMenu {
    let menu = NSMenu()
    addMachines(to: menu)
    if !menu.items.isEmpty { menu.addItem(.separator()) }
    let quit = NSMenuItem(
      title: L10n.quitThufur.text, action: #selector(NSApplication.terminate(_:)),
      keyEquivalent: "")
    quit.target = NSApp
    menu.addItem(quit)
    return menu
  }

  func addMachines(to menu: NSMenu) {
    guard let model, !model.closing else { return }
    let machines = model.libraryItems.compactMap(\.machine).filter(\.state.status.active)
    if !machines.isEmpty { menu.addItem(.sectionHeader(title: L10n.running.text)) }
    for machine in machines {
      let actions = NSMenu()
      // Leaving seamless mode is what opening such a machine would do.
      if model.seamlessIDs.contains(machine.id) {
        actions.addItem(
          action(L10n.exitSeamlessMode.text, #selector(toggleSeamless(_:)), id: machine.id))
      } else {
        actions.addItem(action(L10n.open.text, #selector(show(_:)), id: machine.id))
        if model.canBeSeamless(machine) {
          actions.addItem(.separator())
          actions.addItem(
            action(L10n.enterSeamlessMode.text, #selector(toggleSeamless(_:)), id: machine.id))
        }
      }
      let entry = NSMenuItem(title: machine.config.name, action: nil, keyEquivalent: "")
      entry.submenu = actions
      menu.addItem(entry)
    }
  }

  private func action(_ title: String, _ selector: Selector, id: String) -> NSMenuItem {
    let item = NSMenuItem(title: title, action: selector, keyEquivalent: "")
    item.target = self
    item.representedObject = id
    return item
  }

  @objc private func show(_ sender: NSMenuItem) {
    guard let id = sender.representedObject as? String else { return }
    model?.showDisplay(id: id)
    NSApp.activate(ignoringOtherApps: true)
  }

  @objc private func toggleSeamless(_ sender: NSMenuItem) {
    guard let model, let id = sender.representedObject as? String else { return }
    model.setSeamless(!model.seamlessIDs.contains(id), id: id)
    NSApp.activate(ignoringOtherApps: true)
  }

  private static let icon: NSImage = {
    let image = NSImage(size: NSSize(width: 18, height: 18), flipped: true) { rect in
      // The icon's artwork spans 184...840 by 250...813 of 1024.
      let scale = rect.width / 656 * 0.95
      func point(_ x: CGFloat, _ y: CGFloat) -> NSPoint {
        NSPoint(
          x: rect.midX + (x - 512) * scale, y: rect.midY + (y - 531.5) * scale)
      }
      let top = NSBezierPath()
      top.move(to: point(196, 586))
      top.curve(to: point(512, 250), controlPoint1: point(236, 393), controlPoint2: point(365, 250))
      top.curve(to: point(828, 586), controlPoint1: point(659, 250), controlPoint2: point(788, 393))
      top.curve(to: point(512, 632), controlPoint1: point(704, 574), controlPoint2: point(630, 632))
      top.curve(to: point(196, 586), controlPoint1: point(394, 632), controlPoint2: point(320, 574))
      let bottom = NSBezierPath()
      bottom.move(to: point(196, 586))
      bottom.curve(
        to: point(512, 632), controlPoint1: point(320, 574), controlPoint2: point(394, 632))
      bottom.curve(
        to: point(828, 586), controlPoint1: point(630, 632), controlPoint2: point(704, 574))
      bottom.curve(
        to: point(840, 673), controlPoint1: point(835, 616), controlPoint2: point(840, 647))
      bottom.curve(
        to: point(512, 813), controlPoint1: point(840, 763), controlPoint2: point(697, 813))
      bottom.curve(
        to: point(184, 673), controlPoint1: point(327, 813), controlPoint2: point(184, 763))
      bottom.curve(
        to: point(196, 586), controlPoint1: point(184, 647), controlPoint2: point(189, 616))
      NSColor.black.setFill()
      top.fill()
      NSColor.black.withAlphaComponent(0.5).setFill()
      bottom.fill()
      return true
    }
    image.isTemplate = true
    return image
  }()
}
