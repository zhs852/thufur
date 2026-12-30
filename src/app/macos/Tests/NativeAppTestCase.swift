import AppKit
import SwiftUI
import XCTest

@testable import Thufur

@MainActor
class NativeAppTestCase: XCTestCase {
  func display(in view: NSView) -> DisplayView? {
    if let display = view as? DisplayView { return display }
    return view.subviews.lazy.compactMap { self.display(in: $0) }.first
  }

  final func draft(_ config: VMConfig) -> MachineDraft {
    var setup = AutomaticSetup()
    setup.enabled = false
    let storage = StorageEdit(config: config, creating: true, diskSize: 1024)
    return MachineDraft(config: config, storage: storage, setup: setup, creating: true)
  }

  final func finish(_ directory: URL, _ models: AppModel...) async throws {
    for model in models where !model.closing {
      // A firmware guest left running by a failed assertion may never answer the power button.
      for machine in model.machines where model.canForceStop(id: machine.id) {
        model.perform(.forceStop, id: machine.id)
      }
      var closed = false
      model.shutdown { closed = true }
      try await wait("shutdown") { closed }
    }
    try FileManager.default.removeItem(at: directory)
  }

  final func wait(_ phase: String, seconds: Int = 20, _ condition: @escaping @MainActor () -> Bool)
    async throws
  {
    let deadline = Date().addingTimeInterval(Double(seconds))
    while !condition() {
      if Date() >= deadline {
        throw ManagerFailure(message: "Native app test timed out: \(phase).")
      }
      try await Task.sleep(for: .milliseconds(33))
    }
  }
}
