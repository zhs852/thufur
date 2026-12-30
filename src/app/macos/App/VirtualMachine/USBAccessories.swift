import AccessoryAccess
import Foundation
import IOKit
import XPC

struct USBAccessory: Identifiable, Encodable, Sendable {
  /// Registry ID; changes if the device re-enumerates (e.g. after reset).
  let id: UInt64
  let name: String
  let vendor: UInt16
  let product: UInt16
  /// `low`, `full`, `high` or `super`.
  let speed: String
  /// Stable across re-enumeration (vendor/product plus serial or port location).
  let identity: String
  /// XPC representation opened by the VM process.
  let representation: [UInt8]
  private enum CodingKeys: String, CodingKey {
    case id, name, vendor, product, speed
    case representation = "accessory"
  }
}

@MainActor
final class USBAccessories: ObservableObject {
  @Published private(set) var accessories: [USBAccessory] = [] {
    didSet { share() }
  }
  @Published private(set) var failure: String?
  @Published private(set) var problems: [UInt64: String] = [:]
  private weak var model: AppModel?
  private var listener: AnyObject?
  private var assigned: [String: String] = [:]
  /// Last seen PID per machine, to detect restarts and re-attach devices.
  private var processes: [String: Int] = [:]
  /// Serializes requests so a detach completes before a re-attach.
  private var requests: Task<Void, Never>?
  /// Serializes device list updates so an older list cannot overtake a newer one.
  private var sharing: Task<Void, Never>?

  nonisolated static var available: Bool {
    if #available(macOS 27, *) { true } else { false }
  }

  func start(model: AppModel) {
    self.model = model
    guard #available(macOS 27, *), Entitlements.usbAccessories, listener == nil else { return }
    let listener = Listener(
      connected: { [weak self] accessory in
        Task { @MainActor in self?.connected(accessory, given: true) }
      },
      disconnected: { [weak self] id in
        Task { @MainActor in self?.disconnected(id) }
      })
    self.listener = listener
    AAUSBAccessoryManager.shared.registerListener(listener, matchingCriteria: []) {
      [weak self] connected, error in
      let accessories = connected.compactMap(USBAccessory.init)
      let failure = error?.localizedDescription
      Task { @MainActor in
        guard let self else { return }
        self.failure = failure
        for accessory in accessories { self.connected(accessory, given: false) }
      }
    }
  }

  func machine(holding id: UInt64) -> Machine? {
    model?.machines.first { $0.state.usb.contains { $0.id == id } }
  }

  func attach(_ accessory: USBAccessory, to id: String) {
    attach(accessory, to: id, user: true)
  }

  func detach(_ device: UInt64, from id: String) {
    if let identity = accessories.first(where: { $0.id == device })?.identity {
      assigned[identity] = nil
    }
    request(
      .usbDetach, machine: id, fields: USBDetachRequest(device: device), device: device, user: true)
  }

  func machinesChanged(_ machines: [Machine]) {
    for machine in machines {
      for device in machine.state.usb {
        if let identity = accessories.first(where: { $0.id == device.id })?.identity {
          assigned[identity] = machine.id
        }
      }
      let pid = machine.state.status == .running ? machine.state.pid : nil
      guard let pid, processes.updateValue(pid, forKey: machine.id) != pid else { continue }
      for accessory in accessories
      where assigned[accessory.identity] == machine.id && self.machine(holding: accessory.id) == nil
      {
        attach(accessory, to: machine.id, user: false)
      }
    }
  }

  private func attach(_ accessory: USBAccessory, to id: String, user: Bool) {
    let fields = USBAttachRequest(
      device: accessory.id, name: accessory.name, accessory: accessory.representation)
    request(.usbAttach, machine: id, fields: fields, device: accessory.id, user: user)
  }

  /// User-initiated errors surface on the console; automatic attach errors stay on the device.
  private func request(
    _ operation: Operation, machine id: String, fields: some Encodable & Sendable, device: UInt64,
    user: Bool
  ) {
    let previous = requests
    requests = Task { [weak self] in
      await previous?.value
      guard let self, let model = self.model else { return }
      do {
        try await model.usb(operation, id: id, fields: fields)
        self.problems[device] = nil
      } catch {
        if user {
          model.controlErrors[id] = error.localizedDescription
        } else if operation == .usbAttach {
          self.problems[device] = error.localizedDescription
        }
      }
    }
  }

  private func connected(_ accessory: USBAccessory, given: Bool) {
    accessories = accessories.filter { $0.id != accessory.id } + [accessory]
    let running = { (id: String) in
      [.running, .paused].contains(self.model?.machine(id: id)?.state.status)
    }
    if let id = assigned[accessory.identity], running(id) {
      attach(accessory, to: id, user: false)
    } else if given, let target = target() {
      attach(accessory, to: target, user: false)
    }
  }

  private func disconnected(_ device: UInt64) {
    accessories.removeAll { $0.id == device }
    problems[device] = nil
    if let machine = machine(holding: device) {
      request(
        .usbDetach, machine: machine.id, fields: USBDetachRequest(device: device), device: device,
        user: false)
    }
  }

  private func target() -> String? {
    guard let model else { return nil }
    let running = model.machines.filter { [.running, .paused].contains($0.state.status) }
    if let id = WindowFocus.shared.console?.consoleID, running.contains(where: { $0.id == id }) {
      return id
    }
    return running.count == 1 ? running[0].id : nil
  }

  private func share() {
    let devices = USBDevicesRequest(devices: accessories)
    let previous = sharing
    sharing = Task { [weak self] in
      await previous?.value
      try? await self?.model?.usb(.usbDevices, fields: devices)
    }
  }
}

@available(macOS 27, *)
extension USBAccessory {
  init?(_ accessory: AAUSBAccessory) {
    let representation = accessory.createXPCRepresentation()
    guard let bytes = xpc_data_get_bytes_ptr(representation) else { return nil }
    self.representation = Array(
      UnsafeRawBufferPointer(start: bytes, count: xpc_data_get_length(representation)))
    id = accessory.registryID
    let descriptor = [UInt8](accessory.deviceDescriptorData)
    let word = { (at: Int) in
      descriptor.count > at + 1 ? UInt16(descriptor[at]) | UInt16(descriptor[at + 1]) << 8 : 0
    }
    (vendor, product) = (word(8), word(10))
    let service = IOServiceGetMatchingService(kIOMainPortDefault, IORegistryEntryIDMatching(id))
    defer { if service != 0 { IOObjectRelease(service) } }
    let property = { (keys: [String]) -> Any? in
      keys.lazy.compactMap {
        IORegistryEntryCreateCFProperty(service, $0 as CFString, kCFAllocatorDefault, 0)?
          .takeRetainedValue()
      }.first
    }
    let title = property(["USB Product Name", "kUSBProductString"]) as? String
    name = title.flatMap { $0.isEmpty ? nil : $0 } ?? L10n.unnamedDevice.text
    // kUSBDeviceSpeedLow through kUSBDeviceSpeedSuper and above.
    speed =
      switch (property(["Device Speed"]) as? NSNumber)?.intValue {
      case 0: "low"
      case 1: "full"
      case 2, nil: "high"
      default: "super"
      }
    let serial = property(["USB Serial Number", "kUSBSerialNumberString"]) as? String
    let location = (property(["locationID"]) as? NSNumber)?.uint32Value ?? 0
    let place = serial.flatMap { $0.isEmpty ? nil : $0 } ?? "@\(String(location, radix: 16))"
    identity = "\(String(vendor, radix: 16)):\(String(product, radix: 16)) \(place)"
  }
}

@available(macOS 27, *)
private final class Listener: NSObject, AAUSBAccessoryListener, Sendable {
  let connected: @Sendable (USBAccessory) -> Void
  let disconnected: @Sendable (UInt64) -> Void

  init(
    connected: @escaping @Sendable (USBAccessory) -> Void,
    disconnected: @escaping @Sendable (UInt64) -> Void
  ) {
    self.connected = connected
    self.disconnected = disconnected
  }

  func usbAccessoryDidConnect(_ accessory: AAUSBAccessory) {
    if let accessory = USBAccessory(accessory) { connected(accessory) }
  }

  func usbAccessoryDidDisconnect(_ accessory: AAUSBAccessory) {
    disconnected(accessory.registryID)
  }
}
