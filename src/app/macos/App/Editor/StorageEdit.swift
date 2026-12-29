import Foundation
import UniformTypeIdentifiers

enum DiskChoice { case keep, `import`, new, resize }

enum StorageDevice: Hashable {
  case disk(String)
  case image(String)
  case floppy(String)

  var entry: String {
    switch self {
    case .disk(let entry), .image(let entry), .floppy(let entry): entry
    }
  }

  init(entry: String) {
    if entry.hasPrefix("Disks/") {
      self = .disk(entry)
    } else if entry.hasPrefix("Floppies/") {
      self = .floppy(entry)
    } else {
      self = .image(entry)
    }
  }

  var name: String {
    entry.split(whereSeparator: { $0 == "/" || $0 == "\\" }).last.map(String.init) ?? entry
  }
  var externalImage: String? {
    if case .image(let path) = self, !path.hasPrefix("Images/") { return path }
    return nil
  }
  var isDisk: Bool { if case .disk = self { true } else { false } }
  var isFloppy: Bool { if case .floppy = self { true } else { false } }
  var title: String {
    switch self {
    case .disk: L10n.disk.text
    case .image: L10n.opticalDisc.text
    case .floppy: L10n.floppyDisk.text
    }
  }
  var symbol: String {
    switch self {
    case .disk: "internaldrive"
    case .image: "opticaldisc"
    case .floppy: "externaldrive"
    }
  }
}

enum MediaTypes {
  static let disk = types("qcow2", "vmdk", "vhd", "vhdx", "vdi", "img", "raw")
  static let optical = types("iso")
  static let floppy = types("img", "ima", "flp", "vfd")

  static func holds(_ url: URL) -> Bool {
    url.isFileURL
      && UTType(filenameExtension: url.pathExtension).map((optical + disk).contains) == true
  }

  private static func types(_ extensions: String...) -> [UTType] {
    extensions.compactMap { UTType(filenameExtension: $0) }
  }
}

struct EditorImage: Identifiable {
  let device: StorageDevice
  var file: SelectedFile?
  var mode: DiskChoice = .keep
  var size: Int?
  var id: StorageDevice { device }
}

struct StorageEdit {
  var images: [EditorImage]
  var importFiles: [SelectedFile] = []
  var selection: Set<StorageDevice> = []
  /// Only files owned by the package can go to the Trash on save.
  let saved: Set<String>

  init(config: VMConfig, creating: Bool, diskSize: Int?) {
    images = config.storage.media.map { entry in
      let device = StorageDevice(entry: entry)
      return creating && device.isDisk
        ? EditorImage(device: device, mode: .new, size: diskSize) : EditorImage(device: device)
    }
    selection = Set(images.prefix(1).map(\.device))
    saved =
      creating ? [] : Set(images.filter { $0.device.externalImage == nil }.map(\.device.entry))
  }
  var opticalImages: [EditorImage] {
    images.filter { if case .image = $0.device { true } else { false } }
  }
  var floppyImages: [EditorImage] { images.filter(\.device.isFloppy) }
  var disks: [EditorImage] { images.filter(\.device.isDisk) }
  var hasNewDisk: Bool { disks.contains { $0.mode == .new } }
  mutating func move(_ entries: [String], to index: Int) {
    let offsets = IndexSet(images.indices.filter { entries.contains(images[$0].device.entry) })
    images.move(fromOffsets: offsets, toOffset: index)
  }
  func canSave(diskRange: ClosedRange<Int>) -> Bool {
    disks.allSatisfy { disk in
      ![.new, .resize].contains(disk.mode) || disk.size.map { diskRange.contains($0) } == true
    }
  }

  mutating func addDisk(file: SelectedFile?, size: Int?) {
    // Keep disk filenames independent of the app's language.
    let base = file?.url.deletingPathExtension().lastPathComponent ?? "Disk"
    let taken = Set(disks.map { $0.device.entry.lowercased() })
    var name = "\(base).qcow2"
    var number = 2
    while taken.contains("disks/\(name)".lowercased()) {
      name = "\(base) \(number).qcow2"
      number += 1
    }
    let device = StorageDevice.disk("Disks/\(name)")
    images.append(
      EditorImage(device: device, file: file, mode: file == nil ? .new : .import, size: size))
    selection = [device]
  }
  var floppyRequests: [ImageSource] {
    floppyImages.map { ImageSource(name: $0.device.name, path: $0.file?.url.path) }
  }
  var diskRequests: [DiskEntry] {
    disks.map { disk in
      let source: DiskEntry.Source? =
        switch disk.mode {
        case .keep: nil
        case .new: .new(sizeMib: disk.size ?? 0)
        case .resize: .resize(sizeMib: disk.size ?? 0)
        case .import: .import(path: disk.file?.url.path ?? "")
        }
      return DiskEntry(name: disk.device.entry, disk: source)
    }
  }

  mutating func add(
    _ files: [SelectedFile], disks chosen: [Int], images optical: [MediaSelection.Image],
    floppies: [MediaSelection.Image], limit: Int
  ) -> Bool {
    var fits = true
    for disk in chosen {
      if disks.count < limit {
        addDisk(file: files[disk], size: nil)
      } else {
        fits = false
      }
    }
    let named =
      optical.map { (StorageDevice.image($0.name), $0.index) }
      + floppies.map { (StorageDevice.floppy("Floppies/\($0.name)"), $0.index) }
    for (device, index) in named {
      images.append(EditorImage(device: device, file: files[index]))
      selection = [device]
    }
    importFiles.append(contentsOf: files)
    return fits
  }

  mutating func remove(_ devices: Set<StorageDevice>) {
    images.removeAll { devices.contains($0.device) }
    selection = Set(images.prefix(1).map(\.device))
  }
}
