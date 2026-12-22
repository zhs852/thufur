import AppKit
import SwiftUI
import XCTest

@testable import Thufur

@MainActor
final class NativeSessionTests: NativeAppTestCase {
  func testUEFISessionsRenderSaveRestoreAndImport() async throws {
    for architecture in [Architecture.arm64, .x64] {
      let directory = FileManager.default.temporaryDirectory.appendingPathComponent(
        UUID().uuidString)
      let model = AppModel()
      model.open(
        libraryPath: directory.appendingPathComponent("Machines").path)
      let importedModel = AppModel()
      importedModel.open(
        libraryPath: directory.appendingPathComponent("Imported").path)
      do {
        try await wait("UEFI presets") {
          model.presets.count == Guest.allCases.count && !model.busy
        }
        let capabilities = try XCTUnwrap(model.presets[.windows]?.capabilities)
        XCTAssertTrue(capabilities.architectures.contains(architecture))
        var config = try XCTUnwrap(model.presets[.windows]?.config)
        config.name = "UEFI session test"
        config.hardware.memory = 512
        config.graphics.memory = 512
        config = try model.select(architecture, in: config, uefi: true)
        config.boot.secureBoot = true
        config.network.enabled = true
        let created = try await model.save(draft(config))
        let id = try XCTUnwrap(created)
        func ready(_ status: VMStatus) -> Bool {
          model.machine(id: id)?.state.status == status && !model.unavailable(id: id)
        }
        model.displayOpened(id: id)
        model.perform(.start, id: id)
        try await wait("UEFI display", seconds: 45) {
          ready(.running)
            && (model.frame(id: id)?.width ?? 0) >= 640
        }
        XCTAssertNil(model.machine(id: id)?.state.error)
        XCTAssertNil(model.machine(id: id)?.state.displayError)
        let package = URL(fileURLWithPath: try XCTUnwrap(model.machine(id: id)?.path))
        let varsName =
          architecture == .arm64
          ? "Firmware/uefi-arm64-vars.fd" : "Firmware/uefi-x86_64-vars.fd"
        let vars = package.appendingPathComponent(varsName)
        XCTAssertTrue(FileManager.default.fileExists(atPath: vars.path))
        model.perform(.pause, id: id)
        try await wait("UEFI pause") { ready(.paused) }
        model.perform(.resume, id: id)
        try await wait("UEFI resume") { ready(.running) }
        model.perform(.saveState, id: id)
        try await wait("UEFI saved", seconds: 90) { ready(.saved) }
        XCTAssertNotNil(
          PreviewImage.load(from: package.appendingPathComponent("State/preview.png")))
        model.perform(.restore, id: id)
        try await wait("UEFI restored", seconds: 45) {
          ready(.running) && model.frame(id: id) != nil
        }
        XCTAssertNil(model.machine(id: id)?.state.error)
        model.perform(.forceStop, id: id)
        try await wait("UEFI stopped") { ready(.stopped) }
        let variables = try Data(contentsOf: vars)
        let tpm = try Data(contentsOf: package.appendingPathComponent("Firmware/TPM/permall"))
        importedModel.openPackage(package)
        try await wait("UEFI imported") {
          importedModel.machines.count == 1 && !importedModel.busy
        }
        let imported = try XCTUnwrap(importedModel.machines.first)
        // Another library opens the package where it is, under its identity.
        XCTAssertEqual(imported.id, id)
        XCTAssertEqual(imported.config.hardware.architecture, architecture)
        XCTAssertTrue(imported.config.boot.secureBoot)
        XCTAssertEqual(
          try Data(
            contentsOf: URL(fileURLWithPath: imported.path).appendingPathComponent(
              "Firmware/TPM/permall")), tpm)
        XCTAssertEqual(
          try Data(
            contentsOf: URL(fileURLWithPath: imported.path).appendingPathComponent(varsName)),
          variables)
      } catch {
        try? await finish(directory, model, importedModel)
        throw error
      }
      try await finish(directory, model, importedModel)
    }
  }

  func testTwoMachinesSwitchAndRenderThenQuit() async throws {
    let application = NSApplication.shared
    application.setActivationPolicy(.regular)
    let worker = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/thufur")
    guard FileManager.default.fileExists(atPath: worker.path)
    else { throw XCTSkip("Run make build-macos first.") }
    let testDirectory = FileManager.default.temporaryDirectory.appendingPathComponent(
      UUID().uuidString)
    let library = testDirectory.appendingPathComponent("Machines")
    let model = AppModel()
    model.open(libraryPath: library.path)
    do {
      try await wait("open library") { model.presets.count == Guest.allCases.count && !model.busy }
      XCTAssertNil(model.error)
      for index in 0..<2 {
        var config = try XCTUnwrap(model.presets[.windows]?.config)
        config.name = "Swift test \(index)"
        config.hardware.memory = 1024
        config.hardware.cpus = 2
        config.audio.enabled = false
        try await model.save(draft(config))
      }
      XCTAssertEqual(model.machines.count, 2)
      let ids = model.machines.map(\.id)
      func makeWindow<V: View>(_ view: V, title: String) -> (NSHostingView<V>, NSWindow) {
        let host = NSHostingView(rootView: view)
        let window = NSWindow(
          contentRect: CGRect(x: 150, y: 150, width: 1100, height: 750),
          styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
          backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.title = title
        window.titlebarAppearsTransparent = true
        window.toolbarStyle = .unified
        window.contentView = host
        window.makeKeyAndOrderFront(nil)
        return (host, window)
      }
      let (_, window) = makeWindow(LibraryView(model: model), title: "Thufur")
      let (console, consoleWindow) = makeWindow(
        VMConsoleView(model: model, previews: model.previews, id: ids[0]), title: "Swift test 0")
      let (otherConsole, otherWindow) = makeWindow(
        VMConsoleView(model: model, previews: model.previews, id: ids[1]), title: "Swift test 1")
      application.activate()
      defer {
        for window in [window, consoleWindow, otherWindow] {
          window.contentView = nil
          window.close()
        }
      }
      model.openDisplay = { _ in }
      for id in ids {
        model.perform(.start, id: id)
        try await wait("start \(id)") {
          model.machine(id: id)?.state.status == .running && !model.busy
            && !model.unavailable(id: id)
        }
      }
      for (host, window) in [(console, consoleWindow), (otherConsole, otherWindow)] {
        window.makeKeyAndOrderFront(nil)
        try await wait("\(window.title) presents") {
          self.display(in: host)?.displayedFrame != nil
        }
        // The console shows the lease itself, in a layer fitted to the view.
        let display = try XCTUnwrap(self.display(in: host))
        XCTAssertGreaterThan(display.presentedSequence, 0)
        let picture = try XCTUnwrap(display.layer?.sublayers?.first)
        let head = try XCTUnwrap(display.displayedFrame?.heads.first)
        XCTAssertTrue(CFEqual(picture.contents as CFTypeRef, head.surface))
        XCTAssertEqual(
          picture.frame.width / picture.frame.height, Double(head.width) / Double(head.height),
          accuracy: 0.01)
        XCTAssertTrue(
          abs(picture.frame.width - display.bounds.width) <= 1
            || abs(picture.frame.height - display.bounds.height) <= 1)
      }
      window.makeKeyAndOrderFront(nil)
      for id in ids {
        model.selectedID = id
        try await wait("overview switch \(id)") {
          model.previews[id] != nil
        }
      }
      XCTAssertTrue(model.machines.allSatisfy { $0.state.status == .running })
      model.perform(.pause, id: ids[0])
      try await wait("pause") { model.machine(id: ids[0])?.state.status == .paused }
      XCTAssertEqual(model.machine(id: ids[1])?.state.status, .running)
      otherWindow.contentView = nil
      otherWindow.close()
      model.displayClosed(id: ids[1])
      XCTAssertEqual(model.machine(id: ids[1])?.state.status, .running)
      model.selectedID = ids[0]
      model.perform(.forceStop, id: ids[0])
      try await wait("stop") { model.machine(id: ids[0])?.state.status == .stopped }
      XCTAssertNil(model.machine(id: ids[0])?.state.error)
      XCTAssertEqual(model.machine(id: ids[1])?.state.status, .running)
      model.perform(.forceStop, id: ids[1])
      try await wait("cleanup stop") { model.machine(id: ids[1])?.state.status == .stopped }
    } catch {
      try? await finish(testDirectory, model)
      throw error
    }
    try await finish(testDirectory, model)
  }

}
