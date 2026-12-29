import AppKit
import Combine
import SwiftUI

struct VMConsoleView: View {
  @ObservedObject var model: AppModel
  @ObservedObject var previews: MachinePreviews
  let id: String
  @Environment(\.dismissWindow) private var dismissWindow
  @State private var confirmation: Operation?
  @State private var more = false
  @State private var sensors = false
  @State private var showingAgents = false
  @State private var agentPopoverVisible = false
  @State private var fullScreen = false
  @State private var error: String?
  @State private var presentedError: String?
  @State private var adjustingResolution = false
  @State private var holdingPointer = false
  @State private var resizeSnapshot: CGImage?
  /// What the display's signal has been for a while, as a monitor shows it.
  @State private var signal = Signal.on
  @AppStorage(AppPreference.keepAspectRatio.rawValue) private var keepAspectRatio = false
  @AppStorage(AppPreference.physicalResolution.rawValue) private var physicalResolution = true

  var body: some View {
    Group {
      if let machine = model.machine(id: id) {
        console(machine)
      } else {
        ContentUnavailableView(L10n.unavailable.text, systemImage: "desktopcomputer")
      }
    }
    .background(
      WindowBehavior(excludeFromWindowMenu: true, consoleID: id, confirmation: $confirmation)
    )
    .modifier(VMConfirmation(model: model, id: id, operation: $confirmation))
    .modifier(ConsoleToolbar())
    .onAppear { model.displayOpened(id: id) }
    .onReceive(
      NotificationCenter.default.publisher(for: NSWindow.didEnterFullScreenNotification)
        .merge(
          with: NotificationCenter.default.publisher(for: NSWindow.didExitFullScreenNotification))
    ) { notification in
      guard let window = notification.object as? NSWindow,
        WindowView.console(in: window.contentView)?.consoleID == id
      else { return }
      fullScreen = window.styleMask.contains(.fullScreen)
    }
    .onChange(of: model.machine(id: id)?.state.status) { previous, current in
      if current == .stopped, previous?.active == true,
        model.machine(id: id)?.state.error == nil
      {
        dismissWindow(id: "display", value: id)
      }
    }
    .onChange(of: model.machine(id: id)?.state.canControlVES) { _, ready in
      if ready != true {
        more = false
        sensors = false
      }
    }
    .onDisappear { model.displayClosed(id: id) }
    .task(id: model.machine(id: id)?.state.pid) {
      while !Task.isCancelled, model.machine(id: id)?.state.status.active == true {
        await model.refreshPeripherals(id: id)
        do { try await Task.sleep(for: .seconds(2)) } catch { break }
      }
    }
    .onChange(of: failure, initial: true) { _, message in
      guard message != presentedError else { return }
      presentedError = message
      error = message
    }
    .errorAlert($error)
  }

  private var failure: String? {
    model.failure(id: id)
  }

  private func subtitle(_ machine: Machine, agent: AgentConnection?) -> String {
    if holdingPointer { return L10n.pointerRelease.text }
    if machine.toolsNeedUpdate { return L10n.toolsNeedUpdate.text }
    return agent?.usage ?? ""
  }

  private func console(_ machine: Machine) -> some View {
    let agent = model.agents.agent(using: machine)
    let preview = previews[machine.id]
    let displaySize =
      model.frame(id: id).map { CGSize(width: $0.width, height: $0.height) }
      ?? preview.map { CGSize(width: $0.image.width, height: $0.image.height) }
      ?? .zero
    let autoResize = machine.config.automaticallyAdjustsResolution
    let autoResizeActive = machine.autoResizeDisplayActive
    let adjusting = autoResizeActive && adjustingResolution
    let blurRadius: CGFloat = adjusting ? 24 : 0
    let grayscale =
      [.paused, .saved].contains(machine.state.status)
      || (machine.state.status == .starting && preview != nil)
    // A machine without a display adapter has no screen; a notice says so
    // while it runs.
    let screen = machine.config.graphics.enabled
    let currentSignal = liveSignal(machine, screen: screen, resizing: adjusting)
    return VStack(spacing: 0) {
      ZStack {
        if screen && (machine.state.status.active || machine.state.status == .saved) {
          Color.black
        } else {
          Color.clear
        }
        if let preview {
          VMPreview(image: preview.image)
            .transition(.identity)
            .allowsHitTesting(false)
        } else if !machine.state.status.active {
          VMPlaceholder(machine: machine)
            .transition(.identity)
        }
        if screen && machine.state.status.active && machine.state.status != .starting {
          VMDisplay(
            model: model, machine: machine, adjustingResolution: $adjustingResolution,
            holdingPointer: $holdingPointer
          )
          .transition(.identity)
        }
      }
      .blur(radius: resizeSnapshot == nil ? blurRadius : 0, opaque: true)
      .overlay {
        GeometryReader { geometry in
          ZStack {
            if let resizeSnapshot {
              Image(decorative: resizeSnapshot, scale: 1)
                .resizable()
                .frame(width: geometry.size.width, height: geometry.size.height)
                .blur(radius: blurRadius, opaque: true)
                .transition(.opacity)
            }
          }
          .task(id: adjusting) {
            guard adjusting else { return }
            do { try await Task.sleep(for: .milliseconds(180)) } catch { return }
            resizeSnapshot = model.frame(id: id)?.snapshot(size: geometry.size)
          }
        }
        .allowsHitTesting(false)
      }
      .clipped()
      .animation(.easeInOut(duration: 0.18), value: adjusting)
      .onChange(of: adjusting) { _, changing in
        if !changing {
          withAnimation(.easeInOut(duration: 0.18)) { resizeSnapshot = nil }
        }
      }
      .saturation(grayscale ? 0 : 1)
      .animation(.default, value: grayscale)
      .overlay {
        if machine.state.status.active {
          if let activity = model.activity(id: id) {
            ConsoleNotice(message: activity)
          } else if !screen {
            ConsoleNotice(
              message: L10n.noDisplay.text,
              detail: machine.state.guestAddress,
              symbol: "display.trianglebadge.exclamationmark")
          } else {
            signalNotices(shown: signal, current: currentSignal, fill: autoResizeActive)
          }
        }
      }
      // A paused machine's picture is greyed out; a click on it resumes the
      // machine, which the hint says.
      .overlay(alignment: .bottom) {
        if machine.state.status == .paused {
          Text(L10n.pausedHint.text)
            .font(.callout)
            .foregroundStyle(.secondary)
            .padding(.bottom, 12)
            .allowsHitTesting(false)
        }
      }
      // The clock starts again with each reset, which takes the display
      // away for the firmware rather than for the guest. A machine the guest
      // put to sleep is dark at once.
      .task(
        id: SignalClock(
          signal: currentSignal, resets: machine.state.resets, asleep: machine.state.asleep)
      ) {
        guard currentSignal != .on else {
          signal = .on
          return
        }
        if !machine.state.asleep {
          do { try await Task.sleep(for: Signal.grace) } catch { return }
        }
        signal = currentSignal
      }
      .background(
        DisplayWindowSizing(
          imageSize: displaySize,
          keepAspectRatio: keepAspectRatio && !autoResizeActive,
          physicalResolution: physicalResolution,
          autoFitGuest: !autoResize))
    }
    .accessibilityIdentifier("machine-display")
    .navigationTitle(machine.config.name)
    .navigationSubtitle(subtitle(machine, agent: agent))
    .overlay(alignment: .topTrailing) {
      // Full screen has no title bar, whose subtitle says these.
      if fullScreen, holdingPointer {
        FullScreenNote(text: L10n.pointerRelease.text, symbol: "cursorarrow")
      } else if fullScreen, let agent {
        FullScreenNote(text: agent.usage, symbol: "sparkles", maxWidth: 280)
      }
    }
    .toolbar {
      ToolbarGap(flexible: true)
      if agent != nil || showingAgents || agentPopoverVisible {
        ToolbarItem(id: "console-agents", placement: .primaryAction) {
          ConsoleAgentsButton(
            model: model, agent: agent,
            showing: $showingAgents, visible: $agentPopoverVisible
          ) { error = $0 }
        }
        ToolbarGap()
      }
      if machine.state.canControlVES {
        ToolbarItem(placement: .primaryAction) {
          Button {
            sensors.toggle()
          } label: {
            Label(L10n.sensors.text, systemImage: "gyroscope")
          }
          .help(L10n.sensors.text)
          .popover(isPresented: $sensors) { VESSensors(model: model, id: id) }
        }
        ToolbarGap()
        ToolbarItemGroup(placement: .primaryAction) {
          VESButtons(
            model: model, id: id,
            buttons: VESButton.primary(for: machine.config.guest.blackberryDevice))
          Button {
            more.toggle()
          } label: {
            Label(L10n.more.text, systemImage: "ellipsis")
          }
          .help(L10n.more.text)
          .popover(isPresented: $more, arrowEdge: .bottom) {
            VESMore(model: model, id: id)
          }
        }
        ToolbarGap()
      }
      if machine.state.status == .running, let player = machine.state.media,
        player.playback != .stopped
      {
        ToolbarItem(id: "now-playing", placement: .primaryAction) {
          NowPlayingButton(model: model, contents: model.contents, id: id)
        }
        ToolbarGap()
      }
      ToolbarItemGroup(placement: .primaryAction) {
        VMControls(model: model, machine: machine, confirmation: $confirmation)
      }
    }
  }
}

private struct ConsoleAgentsButton: View {
  @ObservedObject var model: AppModel
  let agent: AgentConnection?
  @Binding var showing: Bool
  @Binding var visible: Bool
  let onError: (String) -> Void
  @State private var pendingDisconnect: UUID?

  var body: some View {
    Button {
      showing.toggle()
    } label: {
      Label(L10n.connectedAgents.text, systemImage: "sparkles")
    }
    .help(L10n.connectedAgents.text)
    .disabled(agent == nil || (visible && !showing))
    .popover(isPresented: $showing, arrowEdge: .bottom) {
      PopoverPanel(title: L10n.connectedAgents.text, width: 240) {
        if let agent {
          AgentConnectionRow(agent: agent) {
            pendingDisconnect = agent.id
            showing = false
          }
        }
      }
      .disabled(model.updatingAgents)
      .onAppear {
        visible = true
        if agent == nil { showing = false }
      }
      .onChange(of: agent == nil) { _, empty in
        if empty { showing = false }
      }
      .onDisappear {
        let disconnect = pendingDisconnect
        pendingDisconnect = nil
        // Keep the toolbar anchor until the popover has left the window.
        DispatchQueue.main.async {
          visible = false
          if let disconnect { model.disconnectAgent(disconnect, onError: onError) }
        }
      }
    }
  }
}

private struct ConsoleToolbar: ViewModifier {
  func body(content: Content) -> some View {
    if #available(macOS 15, *) {
      content.windowToolbarFullScreenVisibility(.onHover)
    } else {
      content
    }
  }
}

/// A display's signal: shown, absent from every head, or turned off on some
/// heads by the guest.
private enum Signal: Hashable {
  case on
  case none
  case off(Set<UInt32>)

  /// How long the guest's own darkness lasts before the console says so,
  /// longer than the gaps of a mode set: Windows turns visibility off for up
  /// to 170 ms around a mode commit, a vmwgfx modeset removes its head for
  /// 10 ms, and ARM64 firmware shows its first picture 250 ms after a reset.
  static let grace = Duration.seconds(1)
}

/// A signal, the reset it follows and the machine's sleep, which together
/// start the grace.
private struct SignalClock: Hashable {
  let signal: Signal
  let resets: UInt64
  let asleep: Bool
}

extension VMConsoleView {
  /// The signal the guest sends now. Only darkness the guest causes counts:
  /// none while the console shows the guest's windows on their own or a
  /// notice of its own, or while the guest takes a size the console asked
  /// for, until it has or the request lapses.
  fileprivate func liveSignal(_ machine: Machine, screen: Bool, resizing: Bool) -> Signal {
    guard screen, machine.state.status.active, model.activity(id: id) == nil,
      !model.seamlessIDs.contains(id), !resizing
    else { return .on }
    // A sleeping machine sends nothing, whatever its adapter last showed.
    guard !machine.state.asleep, let frame = model.frame(id: id) else { return .none }
    let off = Set(frame.heads.filter(\.off).map(\.id))
    return off.isEmpty ? .on : .off(off)
  }

  /// No Signal over the window while no head shows anything, or Display Off
  /// over each head the guest turned off, once it has lasted. Input still
  /// reaches the guest, which it may wake.
  fileprivate func signalNotices(shown: Signal, current: Signal, fill: Bool) -> some View {
    GeometryReader { geometry in
      if shown == .none, current == .none {
        ConsoleNotice(
          message: L10n.noSignal.text, symbol: "display.trianglebadge.exclamationmark", covers: true
        )
        .frame(width: geometry.size.width, height: geometry.size.height)
      } else if case .off(let shownHeads) = shown, case .off(let heads) = current,
        let frame = model.frame(id: id)
      {
        let rects = frame.layout(in: geometry.size, fill: fill).heads
        ForEach(Array(zip(frame.heads, rects)), id: \.0.id) { head, rect in
          if shownHeads.contains(head.id), heads.contains(head.id) {
            ConsoleNotice(
              message: L10n.displayOff.text, symbol: "display.trianglebadge.exclamationmark",
              covers: true
            )
            .frame(width: rect.width, height: rect.height)
            .position(x: rect.midX, y: rect.midY)
          }
        }
      }
    }
    .allowsHitTesting(false)
  }
}

private struct FullScreenNote: View {
  let text: String
  let symbol: String
  var maxWidth: CGFloat?
  var body: some View {
    Label(text, systemImage: symbol)
      .font(.caption)
      .lineLimit(1)
      .frame(maxWidth: maxWidth)
      .padding(.horizontal, 8)
      .padding(.vertical, 5)
      .background(.regularMaterial, in: .capsule)
      .padding(12)
      .allowsHitTesting(false)
  }
}

/// A notice over the console: what the machine is doing, with progress, or
/// what it lacks, with its symbol and a detail under it. A notice that stands
/// for the guest's picture `covers` it with the console's own backdrop, so the
/// glass reads nothing from the guest's surface; others sit over what the
/// console shows.
private struct ConsoleNotice: View {
  let message: String
  var detail: String?
  var symbol: String?
  var covers = false
  var body: some View {
    ZStack {
      if covers { Color.black }
      card
    }
  }

  private var card: some View {
    VStack(spacing: 12) {
      if let symbol {
        Image(systemName: symbol).font(.title)
      } else {
        ProgressView()
      }
      VStack(spacing: 2) {
        Text(message)
        if let detail {
          Text(detail).font(.subheadline).foregroundStyle(.secondary).textSelection(.enabled)
        }
      }
    }
    .padding(24)
    .glassBackground(in: .rect(cornerRadius: 16))
    .accessibilityIdentifier("console-progress")
  }
}
