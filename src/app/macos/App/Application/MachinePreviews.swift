import Foundation

/// The latest picture of each machine, which the library shows and a console
/// starts from.
@MainActor
final class MachinePreviews: ObservableObject {
  @Published private var images: [String: PreviewImage] = [:]
  private weak var model: AppModel?
  private var visible = false
  private var task: Task<Void, Never>?
  private var pending: Set<String> = []

  init(model: AppModel) { self.model = model }

  subscript(id: String) -> PreviewImage? { images[id] }

  func setVisible(_ visible: Bool) {
    guard self.visible != visible else { return }
    self.visible = visible
    stop()
    guard visible else { return }
    refreshSelected()
    task = Task { [weak self] in
      while !Task.isCancelled {
        do { try await Task.sleep(for: .seconds(60)) } catch { break }
        guard let self, self.visible else { break }
        self.refreshSelected()
      }
    }
  }

  func stop() {
    task?.cancel()
    task = nil
  }

  private func refreshSelected() {
    if let id = model?.selectedID { refresh(id: id) }
  }

  func refreshMissing() {
    if visible, let id = model?.selectedID, images[id] == nil { refresh(id: id) }
  }

  func refresh(id: String) {
    guard let model, !model.closing, !pending.contains(id),
      let state = model.machine(id: id)?.state,
      [.running, .paused].contains(state.status)
    else { return }
    pending.insert(id)
    Task { [weak self] in
      let preview = await model.manager?.preview(id: id)
      guard let self else { return }
      self.pending.remove(id)
      guard let current = model.machine(id: id)?.state,
        current.pid == state.pid, current.status == state.status
      else {
        if model.machine(id: id)?.state.status == .paused { self.refresh(id: id) }
        return
      }
      if current.status.active, let preview { self.images[id] = preview }
    }
  }

  /// Follows `machine`, whose state was `old` before.
  func update(_ machine: Machine, from old: VMState?) {
    let id = machine.id
    let state = machine.state
    if state.status.active, old?.pid != state.pid || old?.status != state.status,
      state.status == .paused || (visible && model?.selectedID == id)
    {
      refresh(id: id)
    }
    if state.status == .stopped { forget(id: id) }
    if state.status == .saved, old?.status != .saved || images[id] == nil {
      images[id] = PreviewImage.load(
        from: URL(fileURLWithPath: machine.path).appendingPathComponent("State/preview.png"))
    }
  }

  func forget(id: String) {
    if images[id] != nil { images[id] = nil }
  }
}
