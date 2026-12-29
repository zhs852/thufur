import Foundation
import ThufurManager

private final class ManagerHandle: @unchecked Sendable {
  let pointer: OpaquePointer
  private let wakeups: ManagerWakeups

  init(
    _ pointer: OpaquePointer,
    frameChanged: @escaping @MainActor @Sendable () -> Void,
    stateChanged: @escaping @MainActor @Sendable () -> Void,
    desktopChanged: @escaping @MainActor @Sendable () -> Void
  ) {
    self.pointer = pointer
    wakeups = ManagerWakeups(
      frameChanged: frameChanged, stateChanged: stateChanged, desktopChanged: desktopChanged)
    thufur_manager_set_callbacks(
      pointer,
      { context in
        guard let context else { return }
        Unmanaged<ManagerWakeups>.fromOpaque(context).takeUnretainedValue().frames.add(data: 1)
      },
      { context in
        guard let context else { return }
        Unmanaged<ManagerWakeups>.fromOpaque(context).takeUnretainedValue().state.add(data: 1)
      },
      { context in
        guard let context else { return }
        Unmanaged<ManagerWakeups>.fromOpaque(context).takeUnretainedValue().desktop.add(data: 1)
      }, Unmanaged.passUnretained(wakeups).toOpaque())
  }
  deinit {
    thufur_manager_set_callbacks(pointer, nil, nil, nil, nil)
    wakeups.frames.cancel()
    wakeups.state.cancel()
    wakeups.desktop.cancel()
    thufur_manager_free(pointer)
  }
}

/// Thread-safe sources coalesce notifications before entering the main actor.
private final class ManagerWakeups: @unchecked Sendable {
  let frames = DispatchSource.makeUserDataAddSource(queue: .main)
  let state = DispatchSource.makeUserDataAddSource(queue: .main)
  let desktop = DispatchSource.makeUserDataAddSource(queue: .main)

  init(
    frameChanged: @escaping @MainActor @Sendable () -> Void,
    stateChanged: @escaping @MainActor @Sendable () -> Void,
    desktopChanged: @escaping @MainActor @Sendable () -> Void
  ) {
    frames.setEventHandler { MainActor.assumeIsolated { frameChanged() } }
    state.setEventHandler { MainActor.assumeIsolated { stateChanged() } }
    desktop.setEventHandler { MainActor.assumeIsolated { desktopChanged() } }
    frames.activate()
    state.activate()
    desktop.activate()
  }
}

actor ManagerClient {
  private let handle: ManagerHandle

  static var libraryPath: String {
    FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
      .appendingPathComponent(Bundle.main.bundleIdentifier!)
      .appendingPathComponent("Machines").path
  }

  init(
    libraryPath: String? = nil,
    frameChanged: @escaping @MainActor @Sendable () -> Void = {},
    stateChanged: @escaping @MainActor @Sendable () -> Void = {},
    desktopChanged: @escaping @MainActor @Sendable () -> Void = {}
  ) throws {
    let root = libraryPath ?? Self.libraryPath
    var paths = [
      "vmm": Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/thufur").path,
      "firmware": Bundle.main.resourceURL!.appendingPathComponent("Firmware").path,
      "backend": Bundle.main.privateFrameworksURL!
        .appendingPathComponent("libthufur_render_metal.dylib").path,
    ]
    paths["tools"] = Bundle.main.url(forResource: "Thufur Tools", withExtension: "iso")?.path
    let data = try JSONSerialization.data(withJSONObject: paths)
    let json = String(decoding: data, as: UTF8.self)
    var error: UnsafeMutablePointer<CChar>?
    let manager = root.withCString { root in
      json.withCString { resources in thufur_manager_open(root, resources, &error) }
    }
    guard let manager else {
      let message = error.map { String(cString: $0) } ?? L10n.cannotOpenLibrary.text
      thufur_string_free(error)
      throw ManagerFailure(message: message)
    }
    handle = ManagerHandle(
      manager, frameChanged: frameChanged, stateChanged: stateChanged,
      desktopChanged: desktopChanged)
  }

  // Per-VM serialization lets other machines respond during a disk import.
  nonisolated func request(_ data: Data) async throws -> Data {
    try await Task.detached { try self.performRequest(data) }.value
  }

  nonisolated func compute<T: Decodable>(_ data: Data, as type: T.Type) throws -> T {
    try Codec.decode(type, from: performRequest(data))
  }

  // Input goes to a bounded queue independent of lifecycle requests.
  nonisolated func input(_ data: Data) throws {
    _ = try performRequest(data)
  }

  func waitSaved(ids: [String]) async throws {
    let data = try Codec.encode(
      ManagerRequest(operation: .waitSaved, fields: WaitSavedRequest(ids: ids)))
    try await Task.detached { _ = try self.performRequest(data) }.value
  }

  private nonisolated func performRequest(_ data: Data) throws -> Data {
    let json = String(decoding: data, as: UTF8.self)
    guard let response = json.withCString({ thufur_manager_request(handle.pointer, $0) }) else {
      throw ManagerFailure(message: L10n.noCoreResponse.text)
    }
    defer { thufur_string_free(response) }
    let data = Data(String(cString: response).utf8)
    let envelope = try JSONSerialization.jsonObject(with: data) as? [String: Any]
    guard envelope?["ok"] as? Bool == true, let result = envelope?["data"] else {
      throw ManagerFailure(message: envelope?["error"] as? String ?? L10n.operationFailed.text)
    }
    return try JSONSerialization.data(withJSONObject: result, options: [.fragmentsAllowed])
  }

  func frame(id: String, after: UInt64) -> DisplayFrame? {
    guard let frame = id.withCString({ thufur_frame_acquire(handle.pointer, $0, after) }) else {
      return nil
    }
    return DisplayFrame(frame)
  }

  func preview(id: String) -> PreviewImage? {
    guard let handle = id.withCString({ thufur_preview_acquire(self.handle.pointer, $0) }) else {
      return nil
    }
    defer { thufur_preview_free(handle) }
    return PreviewImage(frame: handle.pointee)
  }
}
