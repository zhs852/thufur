use super::desktop::AGENT;
use std::{
    sync::{OnceLock, mpsc},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};
use thufur_guest_protocol::message::{
    MediaCommand, Playback, Player, Purpose, Repeat, Representation, commands,
};
use windows::{
    Foundation::TypedEventHandler,
    Media::{
        Control::{
            GlobalSystemMediaTransportControlsSession as Session,
            GlobalSystemMediaTransportControlsSessionManager as Manager,
            GlobalSystemMediaTransportControlsSessionMediaProperties as Properties,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
        },
        MediaPlaybackAutoRepeatMode,
    },
    Storage::Streams::DataReader,
    Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
    core::RuntimeType,
};

const MAX_ARTWORK: u64 = 4 << 20;
/// FILETIME's epoch before Unix's, in 100-nanosecond ticks.
const EPOCH: i64 = 116_444_736_000_000_000;

#[derive(Clone, Copy)]
enum Event {
    Session,
    Properties,
    Changed,
    Resend,
    Command(MediaCommand),
}

static EVENTS: OnceLock<mpsc::Sender<Event>> = OnceLock::new();

fn send(event: Event) {
    if let Some(sender) = EVENTS.get() {
        let _ = sender.send(event);
    }
}

fn handler<S: RuntimeType, T: RuntimeType>(event: Event) -> TypedEventHandler<S, T> {
    TypedEventHandler::new(move |_, _| {
        send(event);
        Ok(())
    })
}

pub(crate) fn resend() {
    send(Event::Resend);
}

pub(crate) fn command(command: MediaCommand) {
    send(Event::Command(command));
}

pub fn start() -> bool {
    let (ready, available) = mpsc::channel();
    let (sender, events) = mpsc::channel();
    if EVENTS.set(sender).is_err() {
        return false;
    }
    let started = thread::Builder::new().name("media".into()).spawn(move || {
        // SAFETY: Joining the multithreaded apartment for WinRT on this thread.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let manager = listen();
        let _ = ready.send(manager.is_ok());
        if let Ok(manager) = manager {
            run(&manager, &events);
        }
    });
    started.is_ok() && available.recv().unwrap_or(false)
}

fn listen() -> windows::core::Result<Manager> {
    let manager = Manager::RequestAsync()?.join()?;
    manager.CurrentSessionChanged(&handler(Event::Session))?;
    manager.SessionsChanged(&handler(Event::Session))?;
    Ok(manager)
}

struct Watched {
    session: Session,
    media: Option<i64>,
    playback: Option<i64>,
    timeline: Option<i64>,
}

impl Watched {
    fn new(session: Session) -> Self {
        Self {
            media: session
                .MediaPropertiesChanged(&handler(Event::Properties))
                .ok(),
            playback: session.PlaybackInfoChanged(&handler(Event::Changed)).ok(),
            timeline: session
                .TimelinePropertiesChanged(&handler(Event::Changed))
                .ok(),
            session,
        }
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        if let Some(token) = self.media {
            let _ = self.session.RemoveMediaPropertiesChanged(token);
        }
        if let Some(token) = self.playback {
            let _ = self.session.RemovePlaybackInfoChanged(token);
        }
        if let Some(token) = self.timeline {
            let _ = self.session.RemoveTimelinePropertiesChanged(token);
        }
    }
}

fn run(manager: &Manager, events: &mpsc::Receiver<Event>) {
    let mut sent = None;
    let mut watched = None;
    let mut properties = None;
    for event in events {
        let mut refresh = false;
        for event in std::iter::once(event).chain(events.try_iter()) {
            match event {
                Event::Resend => {
                    sent = None;
                    refresh = true;
                }
                Event::Session => refresh = true,
                Event::Properties => properties = None,
                Event::Changed => {}
                Event::Command(command) => {
                    if let Ok(session) = manager.GetCurrentSession() {
                        let _ = carry_out(&session, command);
                    }
                }
            }
        }
        let Some((shared, guest)) = AGENT.get() else {
            continue;
        };
        if refresh {
            watched = manager.GetCurrentSession().ok().map(Watched::new);
            properties = None;
        }
        let changed = properties.is_none();
        let mut next = watched
            .as_ref()
            .and_then(|watch| read(&watch.session, &mut properties).ok());
        if let (Some(properties), Some((player, _))) = (&properties, &mut next) {
            // Some players publish the artwork after the title.
            if changed {
                let image = artwork(properties);
                shared.with(|agent| match image {
                    Some((media_type, bytes)) => {
                        let state = agent.desktop().state();
                        if state.artwork.as_ref().is_some_and(|(_, old)| *old == bytes) {
                            return;
                        }
                        drop(state);
                        let representation = Representation {
                            media_type,
                            size: Some(bytes.len() as u64),
                        };
                        let offer = agent.offer(Purpose::Artwork, vec![representation], None);
                        if let Ok(Some(offer)) = offer {
                            agent.desktop().state().artwork = Some((offer, bytes));
                        }
                    }
                    None => agent.desktop().state().artwork = None,
                });
            }
            player.artwork = guest.state().artwork.as_ref().map(|(offer, _)| *offer);
        }
        if sent.as_ref() != Some(&next) {
            sent = Some(next.clone());
            // Age changes even when the timeline hasn't moved.
            let player = next.map(|(mut player, updated)| {
                if let Some((_, age)) = &mut player.position_us {
                    *age = micros(now() - updated);
                }
                player
            });
            shared.with(|agent| agent.media(player));
        }
    }
}

fn micros(ticks: i64) -> u64 {
    (ticks.max(0) / 10) as u64
}

fn now() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    EPOCH + (since.as_nanos() / 100) as i64
}

fn read(
    session: &Session,
    properties: &mut Option<Properties>,
) -> windows::core::Result<(Player, i64)> {
    let info = session.GetPlaybackInfo()?;
    let timeline = session.GetTimelineProperties()?;
    let controls = info.Controls()?;
    let playback = match info.PlaybackStatus()? {
        Status::Playing => Some(Playback::Playing),
        Status::Paused => Some(Playback::Paused),
        Status::Stopped => Some(Playback::Stopped),
        _ => None,
    };
    let mut accepted = 0;
    for (enabled, bit) in [
        (controls.IsPlayEnabled(), commands::PLAY),
        (controls.IsPauseEnabled(), commands::PAUSE),
        (controls.IsPlayPauseToggleEnabled(), commands::TOGGLE),
        (controls.IsStopEnabled(), commands::STOP),
        (controls.IsNextEnabled(), commands::NEXT),
        (controls.IsPreviousEnabled(), commands::PREVIOUS),
        (controls.IsPlaybackPositionEnabled(), commands::SEEK),
        (controls.IsShuffleEnabled(), commands::SHUFFLE),
        (controls.IsRepeatEnabled(), commands::REPEAT),
    ] {
        if enabled.unwrap_or(false) {
            accepted |= bit;
        }
    }
    let start = timeline.StartTime()?.Duration;
    let end = timeline.EndTime()?.Duration;
    let position = timeline.Position()?.Duration;
    let updated = timeline.LastUpdatedTime()?.UniversalTime;
    let timed = end > start;
    let properties = match properties {
        Some(properties) => properties,
        None => properties.insert(session.TryGetMediaPropertiesAsync()?.join()?),
    };
    let player = Player {
        title: properties.Title()?.to_string_lossy(),
        artist: properties.Artist()?.to_string_lossy(),
        album: properties.AlbumTitle()?.to_string_lossy(),
        playback,
        rate: info
            .PlaybackRate()
            .and_then(|rate| rate.Value())
            .ok()
            .map(|rate| (rate * 1000.0).clamp(0.0, f64::from(u16::MAX)) as u16),
        shuffle: info.IsShuffleActive().and_then(|on| on.Value()).ok(),
        repeat: info
            .AutoRepeatMode()
            .and_then(|mode| mode.Value())
            .ok()
            .map(|mode| match mode {
                MediaPlaybackAutoRepeatMode::Track => Repeat::One,
                MediaPlaybackAutoRepeatMode::List => Repeat::All,
                _ => Repeat::Off,
            }),
        commands: accepted,
        duration_us: timed.then(|| micros(end - start)),
        position_us: timed.then(|| (micros(position - start), 0)),
        artwork: None,
    };
    Ok((player, updated))
}

fn artwork(properties: &Properties) -> Option<(String, Vec<u8>)> {
    let stream = properties
        .Thumbnail()
        .ok()?
        .OpenReadAsync()
        .ok()?
        .join()
        .ok()?;
    let declared = stream.ContentType().ok()?.to_string_lossy();
    let size = stream.Size().ok()?;
    if size == 0 || size > MAX_ARTWORK {
        return None;
    }
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    let loaded = reader.LoadAsync(size as u32).ok()?.join().ok()?;
    let mut bytes = vec![0; loaded as usize];
    reader.ReadBytes(&mut bytes).ok()?;
    // Browsers give their thumbnails no type, so the bytes name it.
    let media_type = match &bytes[..] {
        _ if declared.starts_with("image/") => declared,
        [0x89, b'P', b'N', b'G', ..] => "image/png".into(),
        [0xff, 0xd8, 0xff, ..] => "image/jpeg".into(),
        _ => return None,
    };
    Some((media_type, bytes))
}

fn carry_out(session: &Session, command: MediaCommand) -> windows::core::Result<bool> {
    let operation = match command {
        MediaCommand::Play => session.TryPlayAsync()?,
        MediaCommand::Pause => session.TryPauseAsync()?,
        MediaCommand::Toggle => session.TryTogglePlayPauseAsync()?,
        MediaCommand::Stop => session.TryStopAsync()?,
        MediaCommand::Next => session.TrySkipNextAsync()?,
        MediaCommand::Previous => session.TrySkipPreviousAsync()?,
        MediaCommand::Seek(micros) => {
            let start = session.GetTimelineProperties()?.StartTime()?.Duration;
            session.TryChangePlaybackPositionAsync(start + micros as i64 * 10)?
        }
        MediaCommand::Shuffle(on) => session.TryChangeShuffleActiveAsync(on)?,
        MediaCommand::Repeat(repeat) => session.TryChangeAutoRepeatModeAsync(match repeat {
            Repeat::Off => MediaPlaybackAutoRepeatMode::None,
            Repeat::One => MediaPlaybackAutoRepeatMode::Track,
            Repeat::All => MediaPlaybackAutoRepeatMode::List,
        })?,
    };
    operation.join()
}
