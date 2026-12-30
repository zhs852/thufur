import SwiftUI

struct ProcessorsAndMemory: View {
  @Binding var hardware: HardwareConfig
  let preset: Preset

  var body: some View {
    IntegerSlider(L10n.cpu.text, value: $hardware.cpus, range: 1...preset.cpuMax)
    IntegerSlider(
      L10n.memory.text,
      value: Binding(
        get: { hardware.memory }, set: { hardware.memory = ($0 + 128) / 256 * 256 }),
      range: preset.memoryMin...preset.memoryMax, step: nil, format: VMFormat.memory)
  }
}

struct IntegerSlider: View {
  let title: String
  @Binding var value: Int
  let range: ClosedRange<Int>
  var step: Int? = 1
  var format: (Int) -> String = { $0.formatted() }
  var zeroLabel: String?

  init(
    _ title: String, value: Binding<Int>, range: ClosedRange<Int>, step: Int? = 1,
    format: @escaping (Int) -> String = { $0.formatted() },
    zeroLabel: String? = nil
  ) {
    self.title = title
    _value = value
    self.range = range
    self.step = step
    self.format = format
    self.zeroLabel = zeroLabel
  }

  private var formattedValue: String {
    if value == 0, let zeroLabel { return zeroLabel }
    return format(value)
  }

  var body: some View {
    VStack(alignment: .leading) {
      LabeledContent(title) {
        Text(formattedValue).monospacedDigit()
      }
      Group {
        if range.lowerBound == range.upperBound {
          // SwiftUI cannot normalize an empty interval, even when disabled.
          Slider(value: .constant(1), in: 0...1).disabled(true)
        } else if let step {
          Slider(
            value: Binding(get: { Double(value) }, set: { value = Int($0.rounded()) }),
            in: Double(range.lowerBound)...Double(range.upperBound), step: Double(step))
        } else {
          Slider(
            value: Binding(get: { Double(value) }, set: { value = Int($0.rounded()) }),
            in: Double(range.lowerBound)...Double(range.upperBound))
        }
      }
      .accessibilityLabel(title)
      .accessibilityValue(formattedValue)
    }
  }
}
