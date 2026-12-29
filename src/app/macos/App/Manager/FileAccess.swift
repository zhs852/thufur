import Foundation

/// Keep the security scope open while the manager uses the file.
@MainActor final class SelectedFile {
  let url: URL
  var path: String { url.resolvingSymlinksInPath().path }
  private let scoped: Bool

  init(url: URL) {
    self.url = url
    scoped = url.startAccessingSecurityScopedResource()
  }

  deinit {
    if scoped { url.stopAccessingSecurityScopedResource() }
  }
}

/// Keep machine-specific bookmarks out of portable packages.
@MainActor final class FileAccess {
  private let defaults: UserDefaults
  private var bookmarks: [String: [String: Data]]
  private var readOnly: [String: [String]]
  private var scopes: [String: [String: SelectedFile]] = [:]
  /// Keep package bookmarks while their volume is offline.
  private var packages: [String: Data]
  private var packageScopes: [String: SelectedFile] = [:]
  private static let bookmarksKey = "fileAccessBookmarks"
  private static let readOnlyKey = "readOnlyFilePaths"
  private static let packagesKey = "packageBookmarks"

  init(defaults: UserDefaults = .standard) {
    self.defaults = defaults
    packages = defaults.dictionary(forKey: Self.packagesKey) as? [String: Data] ?? [:]
    bookmarks =
      defaults.dictionary(forKey: Self.bookmarksKey) as? [String: [String: Data]] ?? [:]
    readOnly = defaults.dictionary(forKey: Self.readOnlyKey) as? [String: [String]] ?? [:]
    resolveFiles()
  }

  private static func resolve(
    _ data: Data
  ) throws -> (file: SelectedFile, stale: Bool) {
    var stale = false
    let url = try URL(
      resolvingBookmarkData: data, options: [.withSecurityScope, .withoutUI],
      relativeTo: nil, bookmarkDataIsStale: &stale)
    return (SelectedFile(url: url), stale)
  }

  func resolveFiles() {
    for (id, files) in bookmarks {
      for (path, data) in files {
        let resolved = try? Self.resolve(data)
        scopes[id, default: [:]][path] = resolved?.file
        if let (file, stale) = resolved, stale,
          let renewed = try? Self.bookmark(file.url, readOnly: readOnly[id]?.contains(path) == true)
        {
          bookmarks[id]?[path] = renewed
          saveBookmarks()
        }
      }
    }
  }

  typealias Grant = (file: SelectedFile, data: Data, readOnly: Bool)

  func prepare(_ files: [SelectedFile], paths: Set<String>, readOnly: Bool = false) throws
    -> [Grant]
  {
    try files.filter { paths.contains($0.path) }.map {
      ($0, try Self.bookmark($0.url, readOnly: readOnly), readOnly)
    }
  }

  func retain(_ grants: [Grant], id: String, sharing: SharingConfig) {
    guard !grants.isEmpty else { return }
    var paths = Set(readOnly[id] ?? [])
    for (file, data, restricted) in grants {
      let path = file.path
      if restricted, !paths.contains(path),
        sharing.entries.contains(where: { $0.writable && $0.path == path }),
        scopes[id]?[path]?.path == path
      {
        continue
      }
      if restricted { paths.insert(path) } else { paths.remove(path) }
      bookmarks[id, default: [:]][path] = data
      scopes[id, default: [:]][path] = file
    }
    readOnly[id] = Array(paths)
    saveBookmarks()
  }

  func prune(id: String, paths: Set<String>) {
    guard let files = bookmarks[id], files.keys.contains(where: { !paths.contains($0) }) else {
      return
    }
    readOnly[id] = readOnly[id]?.filter(paths.contains)
    bookmarks[id] = files.filter { paths.contains($0.key) }
    scopes[id] = scopes[id]?.filter { paths.contains($0.key) }
    saveBookmarks()
  }

  func duplicate(_ id: String, to copy: String) {
    guard let files = bookmarks[id] else { return }
    readOnly[copy] = readOnly[id]
    bookmarks[copy] = files
    scopes[copy] = scopes[id]
    saveBookmarks()
  }

  func forget(id: String) {
    scopes[id] = nil
    readOnly[id] = nil
    bookmarks[id] = nil
    saveBookmarks()
    unlink(id: id)
  }

  func resolvePackages() -> [String: String] {
    for (id, data) in packages {
      let resolved = try? Self.resolve(data)
      packageScopes[id] = resolved?.file
      if let (file, stale) = resolved, stale, let renewed = try? Self.bookmark(file.url) {
        packages[id] = renewed
        savePackages()
      }
    }
    return packageScopes.mapValues(\.path)
  }

  func link(_ url: URL, id: String) throws {
    packages[id] = try Self.bookmark(url)
    savePackages()
    _ = resolvePackages()
  }

  func unlink(id: String) {
    guard packages[id] != nil else { return }
    packages[id] = nil
    packageScopes[id] = nil
    savePackages()
  }

  private static func bookmark(_ url: URL, readOnly: Bool = false) throws -> Data {
    try url.bookmarkData(
      options: readOnly
        ? [.withSecurityScope, .securityScopeAllowOnlyReadAccess] : .withSecurityScope,
      includingResourceValuesForKeys: nil, relativeTo: nil)
  }

  private func saveBookmarks() {
    defaults.set(bookmarks, forKey: Self.bookmarksKey)
    defaults.set(readOnly, forKey: Self.readOnlyKey)
  }
  private func savePackages() { defaults.set(packages, forKey: Self.packagesKey) }
}
