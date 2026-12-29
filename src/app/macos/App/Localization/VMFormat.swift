import Foundation

enum VMFormat {
  static func memory(_ mebibytes: Int) -> String {
    Measurement(value: Double(mebibytes), unit: UnitInformationStorage.mebibytes)
      .formatted(
        .measurement(
          width: .abbreviated, usage: .asProvided,
          numberFormatStyle: .number.precision(.fractionLength(0))))
  }

  static func angle(_ degrees: Int) -> String {
    Measurement(value: Double(degrees), unit: UnitAngle.degrees)
      .formatted(
        .measurement(
          width: .narrow, usage: .asProvided,
          numberFormatStyle: .number.precision(.fractionLength(0))))
  }

  /// A stretch of idle time in whole hours or minutes: "15 minutes", "1 hour".
  static func idleTime(_ minutes: Int) -> String {
    Duration.seconds(minutes * 60).formatted(
      .units(allowed: [.hours, .minutes], width: .wide, maximumUnitCount: 1))
  }
}
