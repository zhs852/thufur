import Foundation
import ImageIO
import XCTest

@testable import Thufur

@MainActor final class SavedStateTests: NativeAppTestCase {
  func testSaveRestoreAndQuit() async throws {
    let worker = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/thufur")
    guard FileManager.default.fileExists(atPath: worker.path)
    else { throw XCTSkip("Run make build-macos first.") }
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    let library = directory.appendingPathComponent("Machines")
    let model = AppModel()
    model.open(libraryPath: library.path)
    do {
      try await wait("library") { !model.busy && model.presets.count == Guest.allCases.count }
      var config = try XCTUnwrap(model.presets[.windows]?.config)
      config.name = "Saved state test"
      config.hardware.memory = 256
      config.hardware.cpus = 1
      config.audio.enabled = true
      config.network.enabled = false
      let shared = directory.appendingPathComponent("Shared.txt")
      try Data("host data".utf8).write(to: shared)
      config.sharing = SharingConfig(
        enabled: true, entries: [SharedEntry(path: shared.path, writable: true)])
      let created = try await model.save(draft(config))
      let id = try XCTUnwrap(created)
      model.displayOpened(id: id)
      model.perform(.start, id: id)
      try await wait("display") {
        model.machine(id: id)?.state.status == .running && !model.unavailable(id: id)
          && model.frame(id: id) != nil
      }
      let package = URL(fileURLWithPath: try XCTUnwrap(model.machine(id: id)?.path))
      let state = package.appendingPathComponent("State/run.vmstate")
      let image = package.appendingPathComponent("State/preview.png")
      let hardware = package.appendingPathComponent("State/hardware.json")
      model.perform(.saveState, id: id)
      try await wait("save", seconds: 180) {
        model.machine(id: id)?.state.status == .saved || model.machine(id: id)?.state.error != nil
          || model.controlErrors[id] != nil
      }
      XCTAssertEqual(model.machine(id: id)?.state.status, .saved)
      XCTAssertNil(model.machine(id: id)?.state.error)
      XCTAssertNil(model.controlErrors[id])
      XCTAssertNil(model.machine(id: id)?.state.pid)
      XCTAssertNotNil(CGImageSourceCreateWithURL(image as CFURL, nil))
      let bytes = try Data(contentsOf: state)
      let hardwareBytes = try Data(contentsOf: hardware)
      XCTAssertNotNil(model.previews[id])
      let imported = try ManagerClient(
        libraryPath: directory.appendingPathComponent("Imported").path)
      func send<T: Decodable>(
        _ operation: Thufur.Operation, id: String? = nil, _ fields: some Encodable = NoFields(),
        as: T.Type
      ) async throws -> T {
        let request = ManagerRequest(operation: operation, id: id, fields: fields)
        return try Codec.decode(T.self, from: await imported.request(Codec.encode(request)))
      }
      let opened = try await send(.open, OpenRequest(path: package.path), as: OpenedPackage.self)
      let duplicated = try await send(
        .duplicate, id: try XCTUnwrap(opened.id), DuplicateRequest(name: "Imported"),
        as: Identity.self)
      let importedLibrary = try await send(.list, as: Library.self)
      let copy = try XCTUnwrap(importedLibrary.machines.first { $0.id == duplicated.id })
      XCTAssertNotEqual(copy.id, id)
      XCTAssertEqual(copy.state.status, .saved)
      XCTAssertEqual(copy.config.sharing, config.sharing)
      XCTAssertEqual(
        try Data(
          contentsOf: URL(fileURLWithPath: copy.path).appendingPathComponent("State/run.vmstate")),
        bytes)
      XCTAssertEqual(
        try Data(
          contentsOf: URL(fileURLWithPath: copy.path).appendingPathComponent("State/hardware.json")),
        hardwareBytes)
      XCTAssertNotNil(
        PreviewImage.load(
          from: URL(fileURLWithPath: copy.path).appendingPathComponent("State/preview.png")))
      model.perform(.restore, id: id)
      try await wait("restore") {
        model.machine(id: id)?.state.status == .running && model.machine(id: id)?.state.error == nil
      }
      XCTAssertFalse(FileManager.default.fileExists(atPath: state.path))
      XCTAssertFalse(FileManager.default.fileExists(atPath: image.path))
      XCTAssertFalse(FileManager.default.fileExists(atPath: hardware.path))
      try await wait("restored display") { model.frame(id: id) != nil }
      try await model.changeSnapshots(
        .createSnapshot, id: id, SnapshotRequest(name: "While running"))
      let preview = try await model.snapshots(id: id).first?.preview
      XCTAssertNotNil(PreviewImage.load(from: URL(fileURLWithPath: try XCTUnwrap(preview))))
      var quitResult: Bool?
      model.saveAndQuit { quitResult = $0 }
      try await wait("save and quit", seconds: 180) { quitResult != nil }
      XCTAssertEqual(quitResult, true)
      XCTAssertTrue(model.closing)
      XCTAssertTrue(FileManager.default.fileExists(atPath: state.path))
      XCTAssertNotNil(PreviewImage.load(from: image))
    } catch {
      try? await finish(directory, model)
      throw error
    }
    try await finish(directory, model)
  }
}
