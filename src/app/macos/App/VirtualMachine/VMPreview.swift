import AppKit
import SwiftUI

struct VMPreview: View {
  let image: CGImage
  @AppStorage(AppPreference.smoothScaling.rawValue) private var smoothScaling = true
  var body: some View {
    Image(decorative: image, scale: 1)
      .resizable().interpolation(smoothScaling ? .medium : .none)
      .aspectRatio(CGFloat(image.width) / CGFloat(image.height), contentMode: .fit)
      .frame(maxWidth: .infinity, maxHeight: .infinity)
  }
}

struct PreviewVisibility: NSViewRepresentable {
  let model: AppModel
  func makeNSView(context: Context) -> VisibilityView { VisibilityView(model: model) }
  func updateNSView(_ view: VisibilityView, context: Context) { view.updateVisibility() }
  static func dismantleNSView(_ view: VisibilityView, coordinator: ()) {
    view.model?.previews.setVisible(false)
  }

  @MainActor final class VisibilityView: NSView {
    weak var model: AppModel?
    private var observer: NSObjectProtocol?
    init(model: AppModel) {
      self.model = model
      super.init(frame: .zero)
    }
    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }
    override func viewDidMoveToWindow() {
      super.viewDidMoveToWindow()
      if let observer { NotificationCenter.default.removeObserver(observer) }
      observer = nil
      if let window {
        observer = NotificationCenter.default.addObserver(
          forName: NSWindow.didChangeOcclusionStateNotification,
          object: window, queue: .main
        ) { [weak self] _ in
          MainActor.assumeIsolated { self?.updateVisibility() }
        }
      }
      updateVisibility()
    }
    func updateVisibility() {
      model?.previews.setVisible(
        window?.occlusionState.contains(.visible) == true && !isHiddenOrHasHiddenAncestor)
    }
    isolated deinit { if let observer { NotificationCenter.default.removeObserver(observer) } }
  }
}
