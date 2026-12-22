//! The guests' player in Windows' media controls, which the machine that
//! last began to play holds.
use std::{
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use thufur_manager::desktop::{
    self,
    now_playing::{
        Commands, MediaCommand, NowPlaying, Playback, Player, Players, Repeat, Update, commands,
        position_us, rate,
    },
};
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Media::{
        AutoRepeatModeChangeRequestedEventArgs, MediaPlaybackAutoRepeatMode, MediaPlaybackStatus,
        MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
        ShuffleEnabledChangeRequestedEventArgs, SystemMediaTransportControls,
        SystemMediaTransportControlsButton as Button,
        SystemMediaTransportControlsButtonPressedEventArgs,
        SystemMediaTransportControlsTimelineProperties,
    },
    Storage::Streams::{DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference},
    Win32::{Foundation::HWND, System::WinRT::ISystemMediaTransportControlsInterop},
    core::{HSTRING, Ref, Result, factory},
};

/// Lets the sessions reach the media controls, which Windows ties to one of
/// the app's windows.
pub fn supply(window: usize) {
    if let Ok(controls) = controls(window) {
        desktop::now_playing::supply(Box::new(controls));
    }
}

struct Controls {
    controls: SystemMediaTransportControls,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    players: Players,
    holder: Option<Holder>,
    artwork: Option<Arc<[u8]>>,
}

struct Holder {
    number: u32,
    player: Player,
    /// When the last report of its position arrived.
    at: Instant,
    commands: Commands,
}

fn controls(window: usize) -> Result<Controls> {
    // SAFETY: The window is the app's own.
    let controls: SystemMediaTransportControls = unsafe {
        factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?
            .GetForWindow(HWND(window as *mut _))?
    };
    controls.SetIsEnabled(false)?;
    let state = Arc::<Mutex<State>>::default();
    let held = Arc::clone(&state);
    controls.ButtonPressed(&TypedEventHandler::new(
        move |_, pressed: Ref<SystemMediaTransportControlsButtonPressedEventArgs>| {
            if let Some(pressed) = pressed.as_ref() {
                let button = pressed.Button()?;
                command(&held, |player| pressed_command(player, button));
            }
            Ok(())
        },
    ))?;
    let held = Arc::clone(&state);
    controls.PlaybackPositionChangeRequested(&TypedEventHandler::new(
        move |_, request: Ref<PlaybackPositionChangeRequestedEventArgs>| {
            if let Some(request) = request.as_ref() {
                let position = request.RequestedPlaybackPosition()?.Duration / 10;
                command(&held, |player| {
                    let position = u64::try_from(position).ok()?;
                    can(player, commands::SEEK).then_some(MediaCommand::Seek(position))
                });
            }
            Ok(())
        },
    ))?;
    let held = Arc::clone(&state);
    controls.ShuffleEnabledChangeRequested(&TypedEventHandler::new(
        move |_, request: Ref<ShuffleEnabledChangeRequestedEventArgs>| {
            if let Some(request) = request.as_ref() {
                let on = request.RequestedShuffleEnabled()?;
                command(&held, |player| {
                    can(player, commands::SHUFFLE).then_some(MediaCommand::Shuffle(on))
                });
            }
            Ok(())
        },
    ))?;
    let held = Arc::clone(&state);
    controls.AutoRepeatModeChangeRequested(&TypedEventHandler::new(
        move |_, request: Ref<AutoRepeatModeChangeRequestedEventArgs>| {
            if let Some(request) = request.as_ref() {
                let repeat = match request.RequestedAutoRepeatMode()? {
                    MediaPlaybackAutoRepeatMode::Track => Repeat::One,
                    MediaPlaybackAutoRepeatMode::List => Repeat::All,
                    _ => Repeat::Off,
                };
                command(&held, |player| {
                    can(player, commands::REPEAT).then_some(MediaCommand::Repeat(repeat))
                });
            }
            Ok(())
        },
    ))?;
    Ok(Controls { controls, state })
}

fn can(player: &Player, bits: u16) -> bool {
    player.commands & bits != 0
}

fn pressed_command(player: &Player, button: Button) -> Option<MediaCommand> {
    let (bits, command) = match button {
        Button::Play => (commands::PLAY, MediaCommand::Play),
        Button::Pause => (commands::PAUSE, MediaCommand::Pause),
        Button::Stop => (commands::STOP, MediaCommand::Stop),
        Button::Next => (commands::NEXT, MediaCommand::Next),
        Button::Previous => (commands::PREVIOUS, MediaCommand::Previous),
        _ => return None,
    };
    let toggles = matches!(button, Button::Play | Button::Pause) && can(player, commands::TOGGLE);
    can(player, bits)
        .then_some(command)
        .or(toggles.then_some(MediaCommand::Toggle))
}

/// Sends the holder's machine what `choose` makes of its player.
fn command(state: &Mutex<State>, choose: impl FnOnce(&Player) -> Option<MediaCommand>) {
    let state = state.lock().unwrap_or_else(PoisonError::into_inner);
    let chosen = state.holder.as_ref().and_then(|holder| {
        let command = choose(&holder.player)?;
        Some((holder.commands, holder.number, command))
    });
    // The session it goes to may be waiting to update the controls.
    drop(state);
    if let Some((commands, number, command)) = chosen {
        commands(number, command);
    }
}

impl NowPlaying for Controls {
    fn update(&self, update: Update, commands: Commands) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = &mut *state;
        let current = state.holder.as_ref().map(|holder| holder.number);
        let Some(update) = state.players.select(current, update) else {
            return;
        };
        let Update::Player(number, player, artwork) = update else {
            state.holder = None;
            state.artwork = None;
            let _ = (self.controls.DisplayUpdater()).and_then(|display| display.ClearAll());
            let _ = self.controls.SetIsEnabled(false);
            return;
        };
        let same = match (&state.artwork, &artwork) {
            (Some(shown), Some(new)) => Arc::ptr_eq(shown, new),
            (None, None) => true,
            _ => false,
        };
        state.artwork = artwork;
        let holder = state.holder.insert(Holder {
            number,
            player,
            at: Instant::now(),
            commands,
        });
        let _ = self.show(holder, state.artwork.as_deref(), !same);
    }
}

impl Controls {
    fn show(&self, holder: &Holder, artwork: Option<&[u8]>, changed: bool) -> Result<()> {
        let (controls, player) = (&self.controls, &holder.player);
        controls.SetIsEnabled(true)?;
        controls.SetIsPlayEnabled(can(player, commands::PLAY | commands::TOGGLE))?;
        controls.SetIsPauseEnabled(can(player, commands::PAUSE | commands::TOGGLE))?;
        controls.SetIsStopEnabled(can(player, commands::STOP))?;
        controls.SetIsNextEnabled(can(player, commands::NEXT))?;
        controls.SetIsPreviousEnabled(can(player, commands::PREVIOUS))?;
        controls.SetPlaybackStatus(match player.playback {
            Some(Playback::Playing) => MediaPlaybackStatus::Playing,
            Some(Playback::Paused) => MediaPlaybackStatus::Paused,
            Some(Playback::Stopped) | None => MediaPlaybackStatus::Stopped,
        })?;
        controls.SetPlaybackRate(rate(player))?;
        controls.SetShuffleEnabled(player.shuffle.unwrap_or(false))?;
        controls.SetAutoRepeatMode(match player.repeat {
            Some(Repeat::One) => MediaPlaybackAutoRepeatMode::Track,
            Some(Repeat::All) => MediaPlaybackAutoRepeatMode::List,
            Some(Repeat::Off) | None => MediaPlaybackAutoRepeatMode::None,
        })?;
        let display = controls.DisplayUpdater()?;
        display.SetType(MediaPlaybackType::Music)?;
        let music = display.MusicProperties()?;
        music.SetTitle(&HSTRING::from(&player.title))?;
        music.SetArtist(&HSTRING::from(&player.artist))?;
        music.SetAlbumTitle(&HSTRING::from(&player.album))?;
        if changed {
            let thumbnail = artwork.map(thumbnail).transpose()?;
            display.SetThumbnail(thumbnail.as_ref())?;
        }
        display.Update()?;
        let timeline = SystemMediaTransportControlsTimelineProperties::new()?;
        if let (Some(position), Some(duration)) =
            (position_us(player, holder.at.elapsed()), player.duration_us)
        {
            let end = TimeSpan::from(Duration::from_micros(duration));
            timeline.SetEndTime(end)?;
            timeline.SetMaxSeekTime(end)?;
            timeline.SetPosition(TimeSpan::from(Duration::from_micros(position as u64)))?;
        }
        controls.UpdateTimelineProperties(&timeline)
    }
}

fn thumbnail(bytes: &[u8]) -> Result<RandomAccessStreamReference> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    writer.DetachStream()?;
    RandomAccessStreamReference::CreateFromStream(&stream)
}
