import CoreGraphics
import IOSurface
import ThufurManager

struct DisplayHead {
  let id: UInt32
  let surface: IOSurfaceRef
  let width: Int
  let height: Int
  let x: Int64
  let y: Int64
  let primary: Bool
  /// The guest turned the head off: its black picture is no signal.
  let off: Bool
  let sequence: UInt64

  /// Whether the picture shows anything at `point`, in the unit square from
  /// its top-left corner.
  func covers(_ point: CGPoint) -> Bool {
    alpha(column: Int(point.x * Double(width)), row: Int(point.y * Double(height))) != 0
  }

  /// Whether the picture reaches its lower edge, rather than leaving a margin
  /// for a shadow of its own.
  var fillsFrame: Bool { alpha(column: width / 2, row: height - 3) > 127 }

  private func alpha(column: Int, row: Int) -> UInt8 {
    guard width > 0, height > 0, IOSurfaceLock(surface, .readOnly, nil) == kIOReturnSuccess
    else { return .max }
    defer { IOSurfaceUnlock(surface, .readOnly, nil) }
    let offset =
      row.clamped(to: 0...height - 1) * IOSurfaceGetBytesPerRow(surface)
      + column.clamped(to: 0...width - 1) * 4 + 3
    return IOSurfaceGetBaseAddress(surface).load(fromByteOffset: offset, as: UInt8.self)
  }
}

/// The guest's pointer: its premultiplied image, its hot spot in the image's
/// pixels, and whether the guest shows it.
struct DisplayPointer {
  let surface: IOSurfaceRef
  let width: Int
  let height: Int
  let hotX: Int
  let hotY: Int
  let visible: Bool
  let sequence: UInt64

  /// A copy of the image, which the surface need not outlive.
  func image() -> CGImage? {
    guard IOSurfaceLock(surface, .readOnly, nil) == kIOReturnSuccess else { return nil }
    defer { IOSurfaceUnlock(surface, .readOnly, nil) }
    let stride = IOSurfaceGetBytesPerRow(surface)
    let data = Data(bytes: IOSurfaceGetBaseAddress(surface), count: stride * height)
    guard let provider = CGDataProvider(data: data as CFData) else { return nil }
    return CGImage(
      width: width, height: height, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: stride,
      space: CGColorSpaceCreateDeviceRGB(),
      bitmapInfo: CGBitmapInfo(
        rawValue: CGBitmapInfo.byteOrder32Little.rawValue
          | CGImageAlphaInfo.premultipliedFirst.rawValue),
      provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent)
  }
}

/// A desktop lease retains each independent surface until Metal completes.
final class DisplayFrame: @unchecked Sendable {
  private let handle: UnsafeMutablePointer<ThufurFrameSet>
  let heads: [DisplayHead]
  /// Heads that each show one guest window, apart from what covers it.
  let windows: [DisplayHead]
  let x: Int64
  let y: Int64
  let width: Int
  let height: Int
  let sequence: UInt64
  let pointer: DisplayPointer?

  init(_ handle: UnsafeMutablePointer<ThufurFrameSet>) {
    self.handle = handle
    let head = { (head: ThufurFrameHead) -> DisplayHead in
      DisplayHead(
        id: head.id, surface: thufur_surface_iosurface(head.image.surface).takeUnretainedValue(),
        width: Int(head.image.width),
        height: Int(head.image.height), x: Int64(head.x), y: Int64(head.y),
        primary: head.primary != 0, off: head.off != 0,
        sequence: head.image.sequence)
    }
    heads = UnsafeBufferPointer(start: handle.pointee.heads, count: handle.pointee.count)
      .map(head)
      .sorted { !$0.primary && $1.primary }
    windows = UnsafeBufferPointer(
      start: handle.pointee.windows, count: handle.pointee.window_count
    ).map(head)
    x = handle.pointee.x
    y = handle.pointee.y
    width = Int(handle.pointee.width)
    height = Int(handle.pointee.height)
    sequence = handle.pointee.sequence
    pointer = handle.pointee.pointer.map { pointer in
      let head = pointer.pointee
      return DisplayPointer(
        surface: thufur_surface_iosurface(head.image.surface).takeUnretainedValue(),
        width: Int(head.image.width),
        height: Int(head.image.height), hotX: Int(head.x), hotY: Int(head.y),
        visible: head.primary != 0, sequence: head.image.sequence)
    }
  }

  deinit { thufur_frame_free(handle) }

  /// Where the desktop and each of its heads lie in a view of `size`, from
  /// its top-left corner: the desktop scaled to fit and centered, or
  /// stretched to fill the view.
  func layout(in size: CGSize, fill: Bool) -> (desktop: CGRect, heads: [CGRect]) {
    let scale = min(size.width / Double(width), size.height / Double(height))
    let w = fill ? size.width : Double(width) * scale
    let h = fill ? size.height : Double(height) * scale
    let scaleX = w / Double(width)
    let scaleY = h / Double(height)
    let desktop = CGRect(x: (size.width - w) / 2, y: (size.height - h) / 2, width: w, height: h)
    let rects = heads.map { head in
      CGRect(
        x: desktop.minX + Double(head.x - x) * scaleX,
        y: desktop.minY + Double(head.y - y) * scaleY,
        width: Double(head.width) * scaleX, height: Double(head.height) * scaleY)
    }
    return (desktop, rects)
  }

  /// Copy the viewport once so a frozen resize image never pins a scanout slot.
  func snapshot(size: CGSize) -> CGImage? {
    let colorSpace = CGColorSpaceCreateDeviceRGB()
    guard size.width >= 1, size.height >= 1,
      let context = CGContext(
        data: nil, width: Int(size.width), height: Int(size.height), bitsPerComponent: 8,
        bytesPerRow: 0, space: colorSpace,
        bitmapInfo: CGBitmapInfo.byteOrder32Little.rawValue
          | CGImageAlphaInfo.noneSkipFirst.rawValue)
    else { return nil }
    context.setFillColor(CGColor(gray: 0, alpha: 1))
    context.fill(CGRect(origin: .zero, size: size))
    let scaleX = size.width / Double(width)
    let scaleY = size.height / Double(height)
    for head in heads {
      guard IOSurfaceLock(head.surface, .readOnly, nil) == kIOReturnSuccess else { return nil }
      defer { IOSurfaceUnlock(head.surface, .readOnly, nil) }
      let stride = IOSurfaceGetBytesPerRow(head.surface)
      let pixels = IOSurfaceGetBaseAddress(head.surface)
      guard
        let provider = CGDataProvider(
          dataInfo: nil, data: pixels, size: stride * head.height, releaseData: { _, _, _ in }),
        let image = CGImage(
          width: head.width, height: head.height, bitsPerComponent: 8, bitsPerPixel: 32,
          bytesPerRow: stride, space: colorSpace, bitmapInfo: context.bitmapInfo,
          provider: provider, decode: nil, shouldInterpolate: true, intent: .defaultIntent)
      else { return nil }
      context.draw(
        image,
        in: CGRect(
          x: Double(head.x - x) * scaleX,
          y: size.height - Double(head.y - y + Int64(head.height)) * scaleY,
          width: Double(head.width) * scaleX, height: Double(head.height) * scaleY))
    }
    return context.makeImage()
  }
}
