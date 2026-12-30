import AppKit
import SwiftUI

/// Keep library and per-VM windows separate even when macOS prefers tabs.
struct WindowBehavior: NSViewRepresentable {
  var sidebarItem: String?
  var excludeFromWindowMenu = false
  var consoleID: String?
  var confirmation: Binding<Operation?>?
  /// A window without toolbar items still gets a toolbar, so its subtitle
  /// sits under the title instead of beside it.
  var stacksTitle = false
  func makeNSView(context: Context) -> WindowView { WindowView() }
  func updateNSView(_ view: WindowView, context: Context) {
    view.sidebarItem = sidebarItem
    view.stacksTitle = stacksTitle
    view.excludeFromWindowMenu = excludeFromWindowMenu
    view.consoleID = consoleID
    view.confirmation = confirmation
    view.window?.isExcludedFromWindowsMenu = excludeFromWindowMenu
    view.updateToolbar()
  }
}

@MainActor
final class WindowFocus: NSObject, ObservableObject {
  static let shared = WindowFocus()
  @Published private(set) var console: WindowView?

  override init() {
    super.init()
    for name in [NSWindow.didBecomeKeyNotification, NSWindow.didResignKeyNotification] {
      NotificationCenter.default.addObserver(
        self, selector: #selector(update), name: name, object: nil)
    }
  }

  @objc func update() {
    DispatchQueue.main.async {
      let console = WindowView.console()
      if self.console !== console { self.console = console }
    }
  }
}

final class WindowView: NSView {
  var sidebarItem: String?
  var stacksTitle = false
  var excludeFromWindowMenu = false
  var consoleID: String?
  var confirmation: Binding<Operation?>?
  static func console(in view: NSView? = keyContent) -> WindowView? {
    guard let view else { return nil }
    if let view = view as? WindowView, view.consoleID != nil { return view }
    return view.subviews.lazy.compactMap { console(in: $0) }.first
  }
  private static var keyContent: NSView? {
    guard let window = NSApp.keyWindow as? SeamlessWindow else {
      return NSApp.keyWindow?.contentView
    }
    return window.console?.contentView
  }
  private var updatePending = false
  override func viewDidMoveToWindow() {
    super.viewDidMoveToWindow()
    WindowFocus.shared.update()
    window?.tabbingMode = .disallowed
    window?.isExcludedFromWindowsMenu = excludeFromWindowMenu
    updateToolbar()
  }

  func updateToolbar() {
    guard !updatePending else { return }
    updatePending = true
    DispatchQueue.main.async { [weak self] in
      guard let self else { return }
      self.updatePending = false
      if self.stacksTitle, let window = self.window, window.toolbar == nil {
        window.toolbar = NSToolbar()
      }
      self.window?.toolbarStyle = .unified
      guard let toolbar = self.window?.toolbar else { return }
      toolbar.displayMode = .iconOnly
      if #available(macOS 15, *) { toolbar.allowsDisplayModeCustomization = false }
      guard let id = self.sidebarItem,
        let item = toolbar.items.first(where: { $0.itemIdentifier.rawValue == id }),
        let separator = toolbar.items.firstIndex(where: { $0 is NSTrackingSeparatorToolbarItem }),
        let index = toolbar.items.firstIndex(where: { $0 === item })
      else { return }
      // Navigational items belong to the detail titlebar. Keep this native
      // menu beside the sidebar toggle, before the split-view separator.
      item.isNavigational = false
      // The item comes after the separator, which keeps its place as the item leaves.
      guard index > separator else { return }
      toolbar.removeItem(at: index)
      toolbar.insertItem(withItemIdentifier: item.itemIdentifier, at: separator)
      toolbar.items[separator].isNavigational = false
    }
  }
}
