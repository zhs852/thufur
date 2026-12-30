import CoreTransferable
import Foundation
import UniformTypeIdentifiers

/// Requests a redacted copy on share without altering the stored log.
struct SharedLog: Transferable {
  let model: AppModel
  let id: String?
  let session: String
  var name: String { "thufur-\(session).jsonl" }

  static var transferRepresentation: some TransferRepresentation {
    DataRepresentation(
      exportedContentType: UTType(filenameExtension: "jsonl", conformingTo: .utf8PlainText)
        ?? .utf8PlainText
    ) { log in
      Data(try await log.model.exportLog(id: log.id, session: log.session).utf8)
    }
    .suggestedFileName { $0.name }
  }
}

struct LogRecord: Identifiable, Equatable {
  let id: String
  let text: String
  let summary: String
  let detail: String
  let timestamp: Date?
  let count: Int

  static func parse(_ text: String, session: String) -> [Self] {
    text.split(separator: "\n").enumerated().map { index, line in
      let raw = String(line)
      let object = (try? JSONSerialization.jsonObject(with: Data(line.utf8))) as? [String: Any]
      let message = object?["message"] as? String ?? raw
      let context = ["request", "state"].compactMap { key in
        object?[key].flatMap {
          try? JSONSerialization.data(withJSONObject: $0, options: [.prettyPrinted, .sortedKeys])
        }.map { "\(key): " + String(decoding: $0, as: UTF8.self) }
      }
      let detail = ([message] + [object?["detail"] as? String].compactMap { $0 } + context)
        .joined(separator: "\n\n")
      return Self(
        id: "\(session):\(index)", text: raw,
        summary: String(message.prefix(while: { !$0.isNewline }).prefix(512)), detail: detail,
        timestamp: (object?["first_timestamp"] as? Double ?? object?["timestamp"] as? Double)
          .map { Date(timeIntervalSince1970: $0 / 1000) },
        count: object?["count"] as? Int ?? 1)
    }
  }
}
