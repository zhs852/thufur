import AppKit
import SwiftUI

struct NowPlayingButton: View {
  let model: AppModel
  @ObservedObject var contents: GuestContents
  let id: String
  @State private var showing = false

  var body: some View {
    Button {
      showing.toggle()
    } label: {
      Label {
        Text(L10n.nowPlaying.text)
      } icon: {
        ArtworkImage(image: contents.artworks[id], symbol: 11, plate: false)
          .frame(width: 22, height: 22)
          .clipShape(Circle())
      }
    }
    .help(L10n.nowPlaying.text)
    .popover(isPresented: $showing, arrowEdge: .bottom) {
      NowPlayingPanel(model: model, contents: contents, id: id)
    }
  }
}

private struct ArtworkImage: View {
  let image: NSImage?
  let symbol: CGFloat
  var plate = true

  var body: some View {
    if let image {
      // A guest's artwork is often many times the size shown; the default
      // filter samples too few of its pixels at that ratio and leaves it jagged.
      Image(nsImage: image).resizable().interpolation(.high).scaledToFill()
    } else {
      ZStack {
        if plate { Color.secondary.opacity(0.2) }
        Image(systemName: "music.note").font(.system(size: symbol))
      }
    }
  }
}

/// The guest's player: artwork, track, transport and timeline, as the Mac's
/// own Now Playing lays them out. A player without a track length has no
/// timeline, and its transport sits centred below the track.
private struct NowPlayingPanel: View {
  @ObservedObject var model: AppModel
  @ObservedObject var contents: GuestContents
  let id: String

  var body: some View {
    let player = model.machine(id: id)?.state.media
    HStack(spacing: 14) {
      ArtworkImage(image: contents.artworks[id], symbol: 32)
        .frame(width: 112, height: 112)
        .clipShape(.rect(cornerRadius: 10))
      VStack(alignment: .leading, spacing: 8) {
        VStack(alignment: .leading, spacing: 2) {
          Text(player?.title ?? "").font(.headline).lineLimit(1)
          Text(player?.subtitle ?? "").font(.subheadline).foregroundStyle(.secondary).lineLimit(1)
        }
        if let player, player.durationUs != nil {
          transport(player)
          NowPlayingTimeline(model: model, contents: contents, id: id, player: player)
        } else {
          transport(player).frame(maxHeight: .infinity)
        }
      }
      .frame(maxHeight: .infinity, alignment: .top)
    }
    .frame(height: 112)
    .padding(14)
    .frame(width: 360)
  }

  private func transport(_ player: GuestPlayer?) -> some View {
    let commands = player?.commands ?? 0
    let playing = player?.playback == .playing
    let wanted = playing ? GuestPlayer.pause : GuestPlayer.play
    let takes = commands & wanted != 0
    return HStack {
      Spacer()
      button("backward.fill", L10n.previousTrack, .previous, commands & GuestPlayer.previous != 0)
      Spacer()
      button(
        playing ? "pause.fill" : "play.fill", playing ? L10n.pause : L10n.mediaPlay,
        takes ? (playing ? .pause : .play) : .toggle,
        takes || commands & GuestPlayer.toggle != 0, size: 24)
      Spacer()
      button("forward.fill", L10n.nextTrack, .next, commands & GuestPlayer.next != 0)
      Spacer()
    }
  }

  private func button(
    _ symbol: String, _ title: L10n, _ command: MediaCommand, _ enabled: Bool, size: CGFloat = 17
  ) -> some View {
    Button {
      model.mediaCommand(command, id: id)
    } label: {
      Image(systemName: symbol).font(.system(size: size)).frame(width: 32, height: 32)
    }
    .buttonStyle(.plain)
    .disabled(!enabled)
    .help(title.text)
    .accessibilityLabel(title.text)
  }
}

/// The track's position, moving on from the last report with each display
/// frame while it plays, on a slider that seeks where the player allows it
/// and else, without its knob, only shows it.
private struct NowPlayingTimeline: View {
  let model: AppModel
  let contents: GuestContents
  let id: String
  let player: GuestPlayer
  @State private var dragged: Double?

  var body: some View {
    TimelineView(.animation(paused: player.playback != .playing)) { context in
      let duration = player.durationUs.map { Double($0) / 1e6 }
      let elapsed = dragged ?? contents.elapsed(player, id: id, at: context.date)
      let shown = min(elapsed ?? 0, duration ?? 0)
      let total = max(duration ?? 0, 1)
      let seeks = duration != nil && player.commands & GuestPlayer.seek != 0
      VStack(spacing: 2) {
        Slider(value: Binding(get: { shown }, set: { dragged = $0 }), in: 0...total) { editing in
          if !editing, let target = dragged {
            model.mediaSeek(to: target, id: id)
            dragged = nil
          }
        }
        .controlSize(.mini)
        .thumbHidden(!seeks)
        .allowsHitTesting(seeks)
        HStack {
          Text(time(duration == nil ? nil : elapsed))
          Spacer()
          Text(time(duration))
        }
        .font(.caption2.monospacedDigit())
        .foregroundStyle(.secondary)
      }
    }
  }

  private func time(_ seconds: Double?) -> String {
    guard let seconds else { return "--:--" }
    let whole = Int(seconds)
    return String(format: "%d:%02d", whole / 60, whole % 60)
  }
}

extension View {
  @ViewBuilder fileprivate func thumbHidden(_ hidden: Bool) -> some View {
    if #available(macOS 26, *) {
      sliderThumbVisibility(hidden ? .hidden : .automatic)
    } else {
      self
    }
  }
}
