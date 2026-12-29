import SwiftUI

/// How long a machine may sit untouched before it pauses itself: the
/// machine's own setting, or the default it leaves to the app.
struct IdlePauseSection: View {
  /// The machine's own setting in minutes; `nil` follows `defaultMinutes`.
  @Binding var minutes: Int?
  /// What the machine does when it leaves the setting unset: `0` keeps it
  /// running, any other value pauses it after that many minutes.
  let defaultMinutes: Int
  @State private var custom: Bool

  /// The pause a machine follows while agents may not use it.
  static let unsetMinutes = 1
  private static let presets = [1, 5, 10, 15, 30, 60, 120]
  private static let customTag = -1
  private static let limit = 1440

  init(minutes: Binding<Int?>, defaultMinutes: Int) {
    _minutes = minutes
    self.defaultMinutes = defaultMinutes
    let value = minutes.wrappedValue ?? defaultMinutes
    _custom = State(initialValue: value > 0 && !Self.presets.contains(value))
  }

  /// What the machine does now: its own setting, or the default.
  private var effective: Int { minutes ?? defaultMinutes }

  var body: some View {
    Section {
      Toggle(
        L10n.pauseWhenIdle.text,
        isOn: Binding(
          get: { effective > 0 },
          set: { on in
            if on {
              let value = effective > 0 ? effective : Self.unsetMinutes
              minutes = value
              custom = !Self.presets.contains(value)
            } else {
              minutes = 0
            }
          })
      )
      .toggleStyle(.switch)
      .accessibilityIdentifier("idle-pause-toggle")
      if effective > 0 {
        Picker(L10n.idleTime.text, selection: choice) {
          ForEach(Self.presets, id: \.self) { preset in
            Text(VMFormat.idleTime(preset)).tag(preset)
          }
          Text(L10n.custom.text).tag(Self.customTag)
        }
        .accessibilityIdentifier("idle-pause-time")
        if custom {
          LabeledContent(L10n.customIdleTime.text) {
            HStack(spacing: 6) {
              TextField(
                L10n.customIdleTime.text, value: clamped, format: .number.grouping(.never)
              )
              .labelsHidden()
              .multilineTextAlignment(.trailing)
              .frame(width: 56)
              .accessibilityIdentifier("idle-pause-minutes")
              Stepper(L10n.customIdleTime.text, value: clamped, in: 1...Self.limit)
                .labelsHidden()
              Text(L10n.minutesUnit.text).foregroundStyle(.secondary)
            }
          }
        }
      }
    } header: {
      Text(L10n.idlePause.text)
    } footer: {
      VStack(alignment: .leading, spacing: 6) {
        Text(L10n.pauseWhenIdleDescription.text)
        Text(L10n.pauseWhenIdleDefault.text)
        if minutes != nil {
          Button(L10n.useDefault.text) {
            minutes = nil
            custom = false
          }
        }
      }
    }
  }

  private var choice: Binding<Int> {
    Binding(
      get: { custom ? Self.customTag : effective },
      set: { value in
        if value == Self.customTag {
          custom = true
          if effective == 0 { minutes = Self.unsetMinutes }
        } else {
          custom = false
          minutes = value
        }
      })
  }

  private var clamped: Binding<Int> {
    Binding(
      get: { min(max(effective, 1), Self.limit) },
      set: { minutes = min(max($0, 1), Self.limit) })
  }
}
