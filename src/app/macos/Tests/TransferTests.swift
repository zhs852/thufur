import XCTest

@testable import Thufur

@MainActor
final class TransferTests: NativeAppTestCase {
  func testAStoppedImportLeavesNoMachine() async throws {
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(
      UUID().uuidString)
    let model = AppModel()
    model.open(libraryPath: directory.appendingPathComponent("Machines").path)
    try await wait("presets") { model.presets.count == Guest.allCases.count && !model.busy }
    var config = try XCTUnwrap(model.presets[.windows]?.config)
    config.name = "Import test"
    // A hole reads fast and writes nothing, so the import lasts without filling the disk.
    let image = directory.appendingPathComponent("sparse.raw")
    XCTAssertTrue(FileManager.default.createFile(atPath: image.path, contents: nil))
    let file = try FileHandle(forWritingTo: image)
    try file.truncate(atOffset: 64 << 30)
    try file.close()
    var machine = draft(config)
    machine.storage.remove(Set(machine.storage.disks.map(\.device)))
    XCTAssertTrue(
      machine.storage.add(
        [SelectedFile(url: image)], disks: [0], images: [], floppies: [], limit: 1))
    let saving = Task { try await model.save(machine) }
    try await wait("import progress") { (model.transfers[config.id]?.done ?? 0) > 0 }
    XCTAssertTrue(model.canCancelTransfer(id: config.id))
    model.cancelTransfer(id: config.id)
    do {
      _ = try await saving.value
      XCTFail("The import was not stopped.")
    } catch is CancellationError {}
    try await wait("the transfer's end") { model.transfers.isEmpty && !model.busy }
    XCTAssertTrue(model.machines.isEmpty)
    XCTAssertNil(model.error)
    try await finish(directory, model)
  }
}
