import CoreServices
import Foundation

/// Watches unreadable packages so ones fixed outside the app reload automatically.
@MainActor
final class PackageWatcher {
  private nonisolated(unsafe) var stream: FSEventStreamRef?
  private var paths: [String] = []
  private let changed: @MainActor ([String]) -> Void

  init(changed: @escaping @MainActor ([String]) -> Void) {
    self.changed = changed
  }

  deinit {
    if let stream {
      FSEventStreamStop(stream)
      FSEventStreamInvalidate(stream)
      FSEventStreamRelease(stream)
    }
  }

  func watch(_ paths: [String]) {
    guard paths != self.paths else { return }
    if let stream {
      FSEventStreamStop(stream)
      FSEventStreamInvalidate(stream)
      FSEventStreamRelease(stream)
      self.stream = nil
    }
    self.paths = paths
    guard !paths.isEmpty else { return }
    var context = FSEventStreamContext(
      version: 0, info: Unmanaged.passUnretained(self).toOpaque(), retain: nil, release: nil,
      copyDescription: nil)
    let callback: FSEventStreamCallback = { _, info, _, events, _, _ in
      guard let info else { return }
      let watcher = Unmanaged<PackageWatcher>.fromOpaque(info).takeUnretainedValue()
      let events = Unmanaged<CFArray>.fromOpaque(events).takeUnretainedValue() as? [String] ?? []
      // The stream delivers on the main queue.
      MainActor.assumeIsolated { watcher.report(events) }
    }
    guard
      let stream = FSEventStreamCreate(
        nil, callback, &context, paths as CFArray,
        FSEventStreamEventId(kFSEventStreamEventIdSinceNow), 1,
        FSEventStreamCreateFlags(
          kFSEventStreamCreateFlagUseCFTypes | kFSEventStreamCreateFlagWatchRoot))
    else { return }
    FSEventStreamSetDispatchQueue(stream, .main)
    FSEventStreamStart(stream)
    self.stream = stream
  }

  private func report(_ events: [String]) {
    let packages = paths.filter { path in
      events.contains { $0 == path || $0.hasPrefix(path + "/") }
    }
    if !packages.isEmpty { changed(packages) }
  }
}
