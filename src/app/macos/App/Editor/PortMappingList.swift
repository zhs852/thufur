import SwiftUI

struct PortMappingList: View {
  @Binding var mappings: [PortMapping]
  let maximum: Int
  @State private var selected: UUID?

  var body: some View {
    VStack(spacing: 0) {
      Table($mappings, selection: $selected) {
        TableColumn(L10n.protocolLabel.text) { $mapping in
          Picker(L10n.protocolLabel.text, selection: $mapping.protocol) {
            ForEach(Transport.allCases, id: \.self) { Text($0.rawValue.uppercased()).tag($0) }
          }.labelsHidden()
        }.width(80)
        TableColumn(L10n.hostPort.text) { $mapping in
          TextField(L10n.hostPort.text, value: $mapping.hostPort, format: .number.grouping(.never))
            .labelsHidden()
        }
        TableColumn(L10n.guestPort.text) { $mapping in
          TextField(
            L10n.guestPort.text, value: $mapping.guestPort, format: .number.grouping(.never)
          )
          .labelsHidden()
        }
      }
      .tableStyle(.inset).frame(height: 150)
      .accessibilityIdentifier("ports-list")
      Divider()
      HStack {
        AddRemoveButtons(canAdd: mappings.count < maximum, canRemove: selected != nil) {
          let used = Set(mappings.map(\.hostPort))
          let port = (8080...65535).first { !used.contains($0) } ?? 8080
          let mapping = PortMapping(protocol: .tcp, hostPort: port, guestPort: 80)
          mappings.append(mapping)
          selected = mapping.id
        } remove: {
          mappings.removeAll { $0.id == selected }
          selected = nil
        }
        Spacer()
      }.padding(8)
    }
  }
}
