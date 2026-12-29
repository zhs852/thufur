import AppKit
import SwiftUI

struct AppSettingsView: View {
  @ObservedObject var model: AppModel
  @AppStorage(AppPreference.keepAspectRatio.rawValue) private var keepAspectRatio = false
  @AppStorage(AppPreference.smoothScaling.rawValue) private var smoothScaling = true
  @AppStorage(AppPreference.physicalResolution.rawValue) private var physicalResolution = true
  @AppStorage(AppPreference.menuBarIcon.rawValue) private var menuBarIcon = MenuBarIcon.seamless
  @State private var navigation = SettingsNavigation()
  @State private var language = AppLanguage.current()
  @State private var notice: Notice?
  @State private var locationError: String?
  @State private var showingConnection = false

  var body: some View {
    NavigationSplitView {
      List(
        SettingsSection.allCases,
        selection: Binding(get: { navigation.section }, set: { navigation.select($0) })
      ) { section in
        Label(section.label, systemImage: section.symbol).tag(section)
      }
      .listStyle(.sidebar)
      .toolbar(removing: .sidebarToggle)
      .navigationSplitViewColumnWidth(170)
    } detail: {
      Form {
        switch navigation.section {
        case .display:
          Section(L10n.scaling.text) {
            Toggle(L10n.physicalResolution.text, isOn: $physicalResolution)
            Toggle(L10n.keepAspectRatio.text, isOn: $keepAspectRatio)
            Toggle(L10n.smoothScaling.text, isOn: $smoothScaling)
          }
        case .general:
          Section {
            Picker(L10n.language.text, selection: $language) {
              Text(AppLanguage.system.label).tag(AppLanguage.system)
              Divider()
              ForEach(AppLanguage.allCases.filter { $0 != .system }) { Text($0.label).tag($0) }
            }
          } header: {
            Text(L10n.userInterface.text)
          } footer: {
            Text(L10n.languageRestart.text)
          }
          Section {
            Picker(L10n.menuBarIcon.text, selection: $menuBarIcon) {
              ForEach(MenuBarIcon.allCases) { Text($0.label).tag($0) }
            }
          }
          Section {
            let path = model.defaultLocation ?? ManagerClient.libraryPath
            Text(path).lineLimit(1).truncationMode(.middle).help(path)
            HStack {
              Button(L10n.changeLocation.text) {
                if let url = AppModel.chooseFolder() { setLocation(url) }
              }
              Button(L10n.restoreDefault.text) { setLocation(nil) }
                .disabled(model.defaultLocation == nil)
            }
          } header: {
            Text(L10n.machineLocation.text)
          } footer: {
            Text(L10n.locationHint.text)
          }
        case .intelligence:
          Section {
            Picker(
              L10n.allowAgents.text,
              selection: Binding(get: { model.agentAccess }, set: model.setAgentAccess)
            ) {
              ForEach(AgentAccess.allCases) { Text($0.label).tag($0) }
            }
            .pickerStyle(.menu)
            .disabled(model.busy || model.updatingAgents)
          } header: {
            Text(L10n.modelContextProtocol.text)
          } footer: {
            Text(L10n.allowAgentsFooter.text)
          }
          if model.agents.enabled && !model.agents.connected.isEmpty {
            Section(L10n.connectedAgents.text) {
              ForEach(model.agents.connected) { agent in
                let names = model.machines.filter { agent.machines.contains($0.id) }
                  .map(\.config.name)
                AgentConnectionRow(
                  agent: agent, detail: names.isEmpty ? nil : AppLanguage.formatList(names)
                ) {
                  model.disconnectAgent(agent.id)
                }
              }
            }
            .disabled(model.updatingAgents)
          }
        case .about:
          Section("Thufur") {
            LabeledContent(L10n.version.text, value: Self.version)
            LabeledContent(L10n.author.text, value: "Akarin")
          }
        }
      }
      .formStyle(.grouped)
      .contentMargins(.top, 0, for: .scrollContent)
      .navigationTitle(navigation.section.label)
      .toolbar {
        if #available(macOS 26, *) {
          ToolbarItemGroup(placement: .navigation) {
            backButton.overlay(alignment: .trailing) {
              Rectangle()
                .fill(Color(nsColor: .separatorColor))
                .frame(width: 1, height: 20)
                .allowsHitTesting(false)
                .accessibilityHidden(true)
            }
            forwardButton
          }
        } else {
          ToolbarItem(placement: .navigation) {
            ControlGroup {
              backButton
              forwardButton
            }
            .labelStyle(.iconOnly)
            .controlGroupStyle(.navigation)
          }
        }
        ToolbarGap(flexible: true)
        if navigation.section == .intelligence && model.agentAccess != .never {
          ToolbarItem(placement: .primaryAction) {
            Button {
              showingConnection = true
            } label: {
              Label(L10n.connectAgent.text, systemImage: "terminal")
            }
            .popover(isPresented: $showingConnection, arrowEdge: .bottom) {
              AgentConnectionGuide()
            }
          }
        }
        if navigation.section == .about {
          ToolbarItem(placement: .primaryAction) {
            Menu {
              Button(L10n.licenses.text) { notice = .licenses }
              Button(L10n.privacyPolicy.text) { notice = .privacyPolicy }
            } label: {
              Label(L10n.legal.text, systemImage: "doc.text")
            }
            .menuIndicator(.hidden)
          }
          ToolbarGap()
          ToolbarItem(placement: .primaryAction) {
            Menu {
              Button(L10n.thufurWebsite.text) {
                NSWorkspace.shared.open(URL(string: "https://thufur.zhs.moe")!)
              }
              Button(L10n.developerWebsite.text) {
                NSWorkspace.shared.open(URL(string: "https://zhs.moe")!)
              }
            } label: {
              Label(L10n.website.text, systemImage: "globe")
            }
            .menuIndicator(.hidden)
          }
        }
      }
    }
    .frame(width: 660, height: 360)
    .background(WindowBehavior())
    .sheet(item: $notice) { NoticeView(resource: $0.rawValue) }
    .onChange(of: language) { _, language in language.save() }
    .onChange(of: model.agentAccess) { old, new in
      // Wait for the toolbar button before anchoring the setup popover.
      if old == .never && new != .never {
        DispatchQueue.main.async { showingConnection = true }
      }
    }
    .errorAlert($model.agentError)
    .errorAlert($locationError)
  }

  private func setLocation(_ url: URL?) {
    Task {
      do { try await model.setDefaultLocation(url) } catch {
        locationError = error.localizedDescription
      }
    }
  }

  private var backButton: some View {
    Button {
      navigation.goBack()
    } label: {
      Label(L10n.goBack.text, systemImage: "chevron.backward")
    }
    .help(L10n.goBack.text)
    .disabled(!navigation.canGoBack)
  }

  private var forwardButton: some View {
    Button {
      navigation.goForward()
    } label: {
      Label(L10n.goForward.text, systemImage: "chevron.forward")
    }
    .help(L10n.goForward.text)
    .disabled(!navigation.canGoForward)
  }

  static var version: String {
    let info = Bundle.main.infoDictionary ?? [:]
    let version = info["CFBundleShortVersionString"] as? String ?? "—"
    if let build = info["CFBundleVersion"] as? String { return "\(version) (\(build))" }
    return version
  }
}

private struct SettingsNavigation {
  private var history: [SettingsSection] = [.general]
  private var index = 0

  var section: SettingsSection { history[index] }
  var canGoBack: Bool { index > 0 }
  var canGoForward: Bool { index + 1 < history.count }

  mutating func select(_ section: SettingsSection?) {
    guard let section, section != self.section else { return }
    history.replaceSubrange((index + 1)..., with: [section])
    index += 1
  }

  mutating func goBack() {
    if canGoBack { index -= 1 }
  }

  mutating func goForward() {
    if canGoForward { index += 1 }
  }
}

private enum SettingsSection: CaseIterable, Identifiable {
  case general, display, intelligence, about
  var id: Self { self }
  var label: String {
    switch self {
    case .general: L10n.general.text
    case .display: L10n.display.text
    case .intelligence: L10n.intelligence.text
    case .about: L10n.about.text
    }
  }
  var symbol: String {
    switch self {
    case .general: "gearshape"
    case .display: "display"
    case .intelligence: "sparkles"
    case .about: "info.circle"
    }
  }
}

private enum Notice: String, Identifiable {
  case licenses = "Licenses"
  case privacyPolicy = "PrivacyPolicy"
  var id: Self { self }
}

private struct AgentConnectionGuide: View {
  var body: some View {
    PopoverPanel(title: L10n.connectAgent.text, width: 340) {
      Text(L10n.connectAgentDetail.text).font(.callout).foregroundStyle(.secondary)
      HStack {
        Text(AgentAccess.command)
          .font(.callout.monospaced())
          .lineLimit(1)
          .truncationMode(.middle)
          .textSelection(.enabled)
          .help(AgentAccess.command)
          .frame(maxWidth: .infinity, alignment: .leading)
          .padding(.horizontal, 8)
          .padding(.vertical, 5)
          .background(.fill.secondary, in: .rect(cornerRadius: 6))
        Button {
          NSPasteboard.general.copy(AgentAccess.prompt)
        } label: {
          Label(L10n.copySetupPrompt.text, systemImage: "doc.on.doc")
        }
        .labelStyle(.iconOnly)
        .buttonStyle(.borderless)
        .help(L10n.copySetupPrompt.text)
      }
    }
  }
}
