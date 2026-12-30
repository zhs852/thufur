import AppKit
import ThufurManager

/// Guest drag-out state: queried once while held, then promised once the guest answers.
enum DragOut {
  case none, queried, dragging
}

extension DisplayView: NSDraggingSource {
  func dragOutside(_ event: NSEvent, at point: NSPoint) -> Bool {
    guard event.type == .leftMouseDragged, toolsConnected, captured, buttons & 1 != 0,
      let vmID
    else { return false }
    let inside = pointerInsideDisplay && isInsideDisplay(point)
    switch dragOut {
    case .none:
      guard !inside, let position = headPosition(point) else { return false }
      dragOut = .queried
      model?.input(.drag, id: vmID, fields: DragRequest(event: .query(position)))
      return true
    case .queried:
      if inside {
        dragOut = .none
        return false
      }
      if let token = guestDrag {
        dragOut = .dragging
        let me = Unmanaged.passUnretained(self).toOpaque()
        let began = thufur_desktop_drag_out(
          me, Unmanaged.passUnretained(event).toOpaque(), me, token)
        if !began { releaseInput() }
      }
      return true
    case .dragging:
      return true
    }
  }

  func draggingSession(
    _ session: NSDraggingSession, sourceOperationMaskFor context: NSDraggingContext
  ) -> NSDragOperation {
    context == .outsideApplication ? .copy : []
  }

  /// The guest's drag ends where the pointer left it once the Mac's ends.
  func draggingSession(
    _ session: NSDraggingSession, endedAt screenPoint: NSPoint, operation: NSDragOperation
  ) {
    releaseInput()
  }

  override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation {
    let urls =
      sender.draggingPasteboard.readObjects(
        forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL] ?? []
    guard toolsConnected, acceptsInput, !urls.isEmpty,
      send(sender, { .enter(paths: urls.map(\.path), $0) })
    else { return [] }
    dropping = true
    return .copy
  }

  override func draggingUpdated(_ sender: NSDraggingInfo) -> NSDragOperation {
    guard dropping, send(sender, DragEvent.move) else { return [] }
    return .copy
  }

  override func draggingExited(_ sender: NSDraggingInfo?) {
    guard dropping, let vmID else { return }
    dropping = false
    model?.input(.drag, id: vmID, fields: DragRequest(event: .leave))
  }

  override func prepareForDragOperation(_ sender: NSDraggingInfo) -> Bool { dropping }

  override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
    guard dropping, let vmID else { return false }
    dropping = false
    model?.input(.drag, id: vmID, fields: DragRequest(event: .drop))
    return true
  }

  private func send(_ sender: NSDraggingInfo, _ event: (HeadPoint) -> DragEvent) -> Bool {
    guard let vmID, let position = headPosition(convert(sender.draggingLocation, from: nil))
    else { return false }
    model?.input(.drag, id: vmID, fields: DragRequest(event: event(position)))
    return true
  }
}
