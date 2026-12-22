import AppKit

/// What Thufur Tools reports of each running guest's applications, window and
/// notification area icons and player, which the launcher and Now Playing show.
@MainActor
final class GuestContents: ObservableObject {
  @Published private(set) var applications: [String: [GuestApplication]] = [:]
  @Published private(set) var windowIcons: [String: [UInt64: NSImage]] = [:]
  @Published private(set) var trayIcons: [String: [GuestTrayIcon]] = [:]
  @Published private(set) var artworks: [String: NSImage] = [:]
  private var positions: [String: (seconds: Double, at: Date)] = [:]
  private weak var model: AppModel?
  /// The latest fetch of each machine's applications, window icons and artwork: a newer one
  /// cancels only its own kind's on the same machine, whose answer then no longer applies.
  private var fetches: [Fetch: Task<Void, Never>] = [:]
  private struct Fetch: Hashable {
    let kind: Operation
    let id: String
  }

  init(model: AppModel) { self.model = model }

  /// Follows `machine`, whose state was `old` before.
  func update(_ machine: Machine, from old: VMState?) {
    let state = machine.state
    if old?.media != state.media { reportPosition(state.media, id: machine.id) }
    if old?.artwork != state.artwork { refreshArtwork(id: machine.id) }
    if old?.applications != state.applications { refreshApplications(id: machine.id) }
    if old?.windowIcons != state.windowIcons { refreshWindowIcons(id: machine.id) }
    if old?.tray != state.tray { refreshTray(id: machine.id) }
  }

  func refreshApplications(id: String) {
    fetch(.applications, id: id, after: .milliseconds(200), as: [GuestApplication].self) {
      [weak self] list in
      if let list { self?.applications[id] = list }
    }
  }

  private func refreshWindowIcons(id: String) {
    fetch(.windowIcons, id: id, as: [GuestWindowIcon].self) { [weak self] list in
      guard let list else { return }
      self?.windowIcons[id] = Dictionary(list.map { ($0.window, $0.icon.image) }) { _, last in last
      }
    }
  }

  private func refreshTray(id: String) {
    fetch(.tray, id: id, as: [GuestTrayIcon].self) { [weak self] list in
      if let list { self?.trayIcons[id] = list }
    }
  }

  private func refreshArtwork(id: String) {
    fetch(.artwork, id: id, as: [UInt8]?.self) { [weak self] bytes in
      self?.artworks[id] = bytes.flatMap { $0 }.flatMap { NSImage(data: Data($0)) }
    }
  }

  private func fetch<T: Decodable>(
    _ kind: Operation, id: String, after delay: Duration? = nil, as type: T.Type,
    apply: @escaping (T?) -> Void
  ) {
    let key = Fetch(kind: kind, id: id)
    fetches[key]?.cancel()
    fetches[key] = Task { [weak model] in
      if let delay {
        do { try await Task.sleep(for: delay) } catch { return }
      }
      let value = try? await model?.send(kind, id: id, as: T.self)
      guard !Task.isCancelled else { return }
      apply(value)
    }
  }

  private func reportPosition(_ player: GuestPlayer?, id: String) {
    guard let player, let position = player.positionUs, position.count == 2 else {
      positions[id] = nil
      return
    }
    let moved = player.playback == .playing ? Double(position[1]) * player.speed : 0
    positions[id] = ((Double(position[0]) + moved) / 1e6, Date())
  }

  /// The position of machine `id`'s `player` in seconds at `date`, moved on while it plays.
  func elapsed(_ player: GuestPlayer, id: String, at date: Date) -> Double? {
    guard let position = positions[id] else { return nil }
    guard player.playback == .playing else { return position.seconds }
    return position.seconds + date.timeIntervalSince(position.at) * player.speed
  }
}
