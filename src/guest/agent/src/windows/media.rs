use super::desktop::AGENT;
use std::{
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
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
            GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
        },
        MediaPlaybackAutoRepeatMode,
    },
    Storage::Streams::DataReader,
    Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
    core::HSTRING,
};

const POLL: Duration = Duration::from_millis(500);
const MAX_ARTWORK: u64 = 4 << 20;
/// FILETIME's epoch before Unix's, in 100-nanosecond ticks.
const EPOCH: i64 = 116_444_736_000_000_000;

static COMMANDS: OnceLock<Mutex<mpsc::Sender<MediaCommand>>> = OnceLock::new();
static RESEND: AtomicBool = AtomicBool::new(false);
static PROPERTIES: AtomicBool = AtomicBool::new(false);

pub(crate) fn resend() {
    RESEND.store(true, Ordering::SeqCst);
}

pub(crate) fn command(command: MediaCommand) {
    if let Some(sender) = COMMANDS.get() {
        let _ = sender
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .send(command);
    }
}

pub fn start() -> bool {
    let (ready, available) = mpsc::channel();
    let (sender, commands) = mpsc::channel();
    let _ = COMMANDS.set(Mutex::new(sender));
    let started = thread::Builder::new().name("media".into()).spawn(move || {
        // SAFETY: Joining the multithreaded apartment for WinRT on this thread.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let manager = Manager::RequestAsync().and_then(|operation| operation.join());
        let _ = ready.send(manager.is_ok());
        if let Ok(manager) = manager {
            run(&manager, &commands);
        }
    });
    started.is_ok() && available.recv().unwrap_or(false)
}

#[derive(PartialEq)]
struct Sent {
    player: Option<Player>,
    updated: i64,
}

struct Watched {
    session: Session,
    app: HSTRING,
    token: i64,
}

impl Watched {
    fn new(session: &Session, app: HSTRING) -> windows::core::Result<Self> {
        let token = session.MediaPropertiesChanged(&TypedEventHandler::new(|_, _| {
            PROPERTIES.store(true, Ordering::SeqCst);
            Ok(())
        }))?;
        Ok(Self {
            session: session.clone(),
            app,
            token,
        })
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        let _ = self.session.RemoveMediaPropertiesChanged(self.token);
    }
}

fn run(manager: &Manager, commands: &mpsc::Receiver<MediaCommand>) {
    let mut sent: Option<Sent> = None;
    let mut watched: Option<Watched> = None;
    let mut track: Option<(String, String, String)> = None;
    loop {
        match commands.recv_timeout(POLL) {
            Ok(command) => {
                if let Ok(session) = manager.GetCurrentSession() {
                    let _ = carry_out(&session, command);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if RESEND.swap(false, Ordering::SeqCst) {
            sent = None;
            track = None;
        }
        let session = manager.GetCurrentSession().ok();
        let app = session.as_ref().and_then(|s| s.SourceAppUserModelId().ok());
        if watched.as_ref().map(|watched| &watched.app) != app.as_ref() {
            watched = session
                .as_ref()
                .zip(app)
                .and_then(|(session, app)| Watched::new(session, app).ok());
        }
        let (mut player, updated) = match &session {
            Some(session) => read(session).unwrap_or((None, 0)),
            None => (None, 0),
        };
        let Some((shared, _)) = AGENT.get() else {
            continue;
        };
        let current = player
            .as_ref()
            .map(|p| (p.title.clone(), p.artist.clone(), p.album.clone()));
        if let (Some(session), Some(player)) = (&session, player.as_mut()) {
            let changed = PROPERTIES.swap(false, Ordering::SeqCst);
            // Some players publish the artwork after the title.
            if changed || current != track {
                track.clone_from(&current);
                let image = artwork(session);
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
            player.artwork = shared.with(|agent| {
                let state = agent.desktop().state();
                state.artwork.as_ref().map(|(offer, _)| *offer)
            });
        }
        if player.is_none() {
            track = None;
        }
        let heard = player.clone().map(|mut player| {
            player.position_us = player.position_us.map(|(position, _)| (position, 0));
            player
        });
        let next = Sent {
            player: heard,
            updated,
        };
        if sent.as_ref() != Some(&next) {
            // Age changes even when the timeline hasn't moved.
            shared.with(|agent| agent.media(player));
            sent = Some(next);
        }
    }
}

fn now() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    EPOCH + (since.as_nanos() / 100) as i64
}

fn read(session: &Session) -> windows::core::Result<(Option<Player>, i64)> {
    let properties = session.TryGetMediaPropertiesAsync()?.join()?;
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
    let micros = |ticks: i64| (ticks.max(0) / 10) as u64;
    let timed = end > start;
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
        position_us: timed.then(|| (micros(position - start), micros(now() - updated))),
        artwork: None,
    };
    Ok((Some(player), updated))
}

fn artwork(session: &Session) -> Option<(String, Vec<u8>)> {
    let properties = session.TryGetMediaPropertiesAsync().ok()?.join().ok()?;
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
