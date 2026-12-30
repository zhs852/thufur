import SwiftUI

/// Converts between whole MiB and GiB (shown with up to two decimals).
enum DiskSize {
  static func mib(gigabytes: Decimal) -> Int {
    let mib = round(round(gigabytes * 100, .plain) * 1024 / 100, .plain)
    return NSDecimalNumber(decimal: mib).intValue
  }

  static func gigabytes(mib: Int, atLeast: Bool = false) -> Decimal {
    let nearest = round(Decimal(mib) * 100 / 1024, .plain) / 100
    return atLeast && Self.mib(gigabytes: nearest) < mib ? nearest + Decimal(1) / 100 : nearest
  }

  static let format = Decimal.FormatStyle.number.precision(.fractionLength(0...2)).grouping(.never)

  static func label(mib: Int) -> String {
    "\(gigabytes(mib: mib).formatted(format)) GiB"
  }

  private static func round(_ value: Decimal, _ mode: NSDecimalNumber.RoundingMode) -> Decimal {
    var value = value
    var rounded = Decimal()
    NSDecimalRound(&rounded, &value, 0, mode)
    return rounded
  }
}

struct DiskSizeField: View {
  let title: String
  @Binding var size: Decimal?

  var body: some View {
    HStack {
      TextField(title, value: $size, format: DiskSize.format)
        .multilineTextAlignment(.trailing)
        .accessibilityIdentifier("disk-size")
      Text(verbatim: "GiB").foregroundStyle(.secondary)
    }
  }
}

struct DiskEditor: View {
  @ObservedObject var model: AppModel
  let id: String?
  let disk: String?
  /// The sizes it takes, in MiB.
  let range: ClosedRange<Int>
  let save: (Int) -> Void
  @Environment(\.dismiss) private var dismiss
  @State private var size: Decimal?
  @State private var info: DiskInfo?
  @State private var error: String?

  init(
    model: AppModel, id: String?, disk: String? = nil, size: Int?, range: ClosedRange<Int>,
    save: @escaping (Int) -> Void
  ) {
    self.model = model
    self.id = id
    self.disk = disk
    self.range = range
    self.save = save
    _size = State(initialValue: size.map { DiskSize.gigabytes(mib: $0) })
  }
  private var mib: Int? { size.map { DiskSize.mib(gigabytes: $0) } }
  private var valid: Bool {
    guard let mib, range.contains(mib) else {
      return false
    }
    return id == nil || info.map { UInt64(mib) << 20 >= $0.size } == true
  }
  var body: some View {
    VStack(spacing: 0) {
      Text(id == nil ? L10n.create.text : L10n.edit.text).font(.headline).padding(.top, 16)
      Form {
        DiskSizeField(title: L10n.size.text, size: $size)
        if let info {
          LabeledContent(
            L10n.usedSpace.text,
            value: ByteCountFormatter.string(
              fromByteCount: Int64(clamping: info.allocated), countStyle: .file))
        }
      }.formStyle(.grouped)
      Divider()
      HStack {
        Button(L10n.cancel.text) { dismiss() }.keyboardShortcut(.cancelAction)
        Spacer()
        Button(L10n.save.text) {
          guard let mib else { return }
          save(mib)
          dismiss()
        }
        .keyboardShortcut(.defaultAction).disabled(!valid)
      }.padding(16)
    }.frame(width: 420, height: 240)
      .errorAlert($error)
      .task {
        guard let id, let disk else { return }
        do {
          let info = try await model.diskInfo(id: id, disk: disk)
          self.info = info
          if size == nil && info.size != 0 {
            let mib = Int(clamping: (info.size + (1 << 20) - 1) >> 20)
            size = DiskSize.gigabytes(mib: mib, atLeast: true)
          }
        } catch { self.error = error.localizedDescription }
      }
  }
}
