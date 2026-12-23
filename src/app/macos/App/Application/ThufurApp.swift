import AppKit
import SwiftUI
import UserNotifications

@main
struct ThufurApp: App {
  @StateObject private var model = AppModel()
  @StateObject private var focus = WindowFocus.shared
  @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate

  init() {
    NSWindow.allowsAutomaticWindowTabbing = false
    // A write to a VMM or guest that has gone fails as an error the manager
    // handles, as in a Rust program, rather than ending the app.
    signal(SIGPIPE, SIG_IGN)
  }

  var body: some Scene {
    Group {
      Window("Thufur", id: "library") {
        LibraryView(model: model)
          .frame(minWidth: 900, minHeight: 600)
          .onAppear {
            delegate.model = model
            model.open()
          }
          .onOpenURL { model.openPackage($0) }
      }
      .defaultSize(width: 1100, height: 750)
      .windowStyle(.titleBar)
      .windowToolbarStyle(.unified(showsTitle: true))
      WindowGroup(L10n.virtualMachine.text, id: "display", for: String.self) { $id in
        if let id {
          VMConsoleView(model: model, previews: model.previews, id: id)
            .frame(minWidth: 200, minHeight: 140)
            .onAppear {
              delegate.model = model
              model.open()
            }
        }
      }
      .defaultSize(width: 1000, height: 750)
      .windowToolbarStyle(.unified(showsTitle: true))
      .commandsRemoved()
      Window(L10n.logs.text, id: "logs") {
        LogsView(model: model).frame(minWidth: 650, minHeight: 400)
      }
      .defaultSize(width: 900, height: 600)
      .windowToolbarStyle(.unified(showsTitle: true))
      .commandsRemoved()
      WindowGroup(L10n.logs.text, id: "machine-logs", for: String.self) { $id in
        if let id {
          LogsView(model: model, id: id).frame(minWidth: 650, minHeight: 400)
        }
      }
      .defaultSize(width: 900, height: 600)
      .windowToolbarStyle(.unified(showsTitle: true))
      .commandsRemoved()
      WindowGroup(L10n.snapshots.text, id: "snapshots", for: String.self) { $id in
        if let id {
          SnapshotsView(model: model, id: id).frame(minWidth: 420, minHeight: 300)
            .onAppear {
              delegate.model = model
              model.open()
            }
        }
      }
      .defaultSize(width: 560, height: 440)
      .windowToolbarStyle(.unified(showsTitle: true))
      .commandsRemoved()
      Settings {
        AppSettingsView(model: model)
      }
      .windowResizability(.contentSize)
      .windowToolbarStyle(.unified(showsTitle: true))
      WindowGroup(L10n.fileSharing.text, id: "file-sharing", for: String.self) { $id in
        if let id {
          Group {
            if let draft = model.sharingDraft, draft.id == id {
              FileSharingDraftEditor(draft: draft)
                .onDisappear { if model.sharingDraft?.id == id { model.sharingDraft = nil } }
            } else if let machine = model.machine(id: id) {
              FileSharingEditor(model: model, machine: machine)
            } else {
              ContentUnavailableView(L10n.unavailable.text, systemImage: "folder")
            }
          }.frame(minWidth: 520, minHeight: 320)
            .onAppear {
              delegate.model = model
              model.open()
            }
        }
      }
      .defaultSize(width: 640, height: 400)
      .windowToolbarStyle(.unified(showsTitle: true))
      .commandsRemoved()
    }
    .commands {
      LibraryCommands(model: model, console: focus.console)
      VirtualMachineCommands(
        model: model, console: focus.console)
    }
  }
}

private struct VirtualMachineCommands: Commands {
  let model: AppModel
  let console: WindowView?
  var body: some Commands {
    if let console, let id = console.consoleID {
      CommandMenu(L10n.virtualMachine.text) {
        // In seamless mode the console is hidden and cannot show an alert.
        VirtualMachineMenu(
          model: model, id: id,
          confirmation: (console.window?.isVisible == true ? console.confirmation : nil)
            ?? VMConfirmation.alert(model: model, id: id))
      }
    }
  }
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate, UNUserNotificationCenterDelegate {
  weak var model: AppModel? {
    didSet {
      if let model, menuBarItem == nil {
        menuBarItem = MenuBarItem(model: model)
        model.usb.start(model: model)
      }
    }
  }
  private var menuBarItem: MenuBarItem?

  func applicationWillFinishLaunching(_ notification: Notification) {
    UNUserNotificationCenter.current().delegate = self
  }

  nonisolated func userNotificationCenter(
    _ center: UNUserNotificationCenter, willPresent notification: UNNotification
  ) async -> UNNotificationPresentationOptions {
    [.banner, .list]
  }

  /// Shows the machine an agent started when the user clicks its notification.
  nonisolated func userNotificationCenter(
    _ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse
  ) async {
    guard let id = response.notification.request.content.userInfo["machine"] as? String
    else { return }
    await showMachine(id)
  }

  func applicationDockMenu(_ sender: NSApplication) -> NSMenu? {
    let menu = NSMenu()
    menuBarItem?.addMachines(to: menu)
    return menu.items.isEmpty ? nil : menu
  }

  private func showMachine(_ id: String) {
    guard let model, !model.closing, model.machine(id: id)?.state.status.active == true
    else { return }
    model.showDisplay(id: id)
    NSApp.activate()
  }

  func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
    guard let model else { return .terminateNow }
    if !model.closing && model.machines.contains(where: { $0.state.status.active }) {
      // The menu bar's item can ask while the app is in the background.
      NSApp.activate(ignoringOtherApps: true)
      let alert = NSAlert()
      alert.messageText = L10n.quitTitle.text
      alert.informativeText = L10n.quitWarning.text
      alert.addButton(withTitle: L10n.saveStateAndQuit.text)
      alert.addButton(withTitle: L10n.stopAndQuit.text)
      alert.addButton(withTitle: L10n.cancel.text)
      switch alert.runModal() {
      case .alertFirstButtonReturn:
        model.saveAndQuit { saved in
          sender.reply(toApplicationShouldTerminate: saved)
          if !saved {
            let error = NSAlert()
            error.messageText = L10n.errorTitle.text
            error.informativeText = model.error ?? L10n.operationFailed.text
            model.error = nil
            error.addButton(withTitle: L10n.ok.text)
            error.runModal()
          }
        }
        return .terminateLater
      case .alertSecondButtonReturn: break
      default: return .terminateCancel
      }
    }
    model.shutdown { sender.reply(toApplicationShouldTerminate: true) }
    return .terminateLater
  }
  func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }
}

private struct LibraryCommands: Commands {
  let model: AppModel
  let console: WindowView?
  @Environment(\.openWindow) private var openWindow
  var body: some Commands {
    CommandGroup(after: .newItem) {
      Button(L10n.createMenu.text) {
        openWindow(id: "library")
        model.beginCreation()
      }
      .keyboardShortcut("n")
      Button(L10n.openPackageMenu.text) { model.choosePackage() }
        .keyboardShortcut("o")
    }
    CommandGroup(after: .help) {
      Divider()
      Button(L10n.showLogs.text) { openWindow(id: "logs") }
    }
    CommandGroup(after: .windowArrangement) {
      Button(L10n.showLibrary.text) { openWindow(id: "library") }
        .keyboardShortcut("0", modifiers: .command)
      Divider()
      Button(L10n.matchGuestSize.text) { DisplayWindowView.current()?.matchGuestSize() }
        .disabled(console == nil)
      Button(L10n.matchAspectRatio.text) { DisplayWindowView.current()?.matchAspectRatio() }
        .disabled(console == nil)
    }
  }
}
