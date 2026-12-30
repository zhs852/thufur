//! MediaPlayer's command center must be configured on the main thread; from a worker thread
//! without a run loop, Control Center omits next/previous track.
use crate::media::{Commands, Players, Update, position_us, rate};
use block2::RcBlock;
use objc2::{AnyThread, rc::Retained, runtime::AnyObject};
use objc2_app_kit::NSImage;
use objc2_foundation::{NSData, NSMutableDictionary, NSNumber, NSOperationQueue, NSSize, NSString};
use objc2_media_player::{
    MPChangePlaybackPositionCommandEvent, MPMediaItemArtwork, MPMediaItemPropertyAlbumTitle,
    MPMediaItemPropertyArtist, MPMediaItemPropertyArtwork, MPMediaItemPropertyPlaybackDuration,
    MPMediaItemPropertyTitle, MPNowPlayingInfoCenter, MPNowPlayingInfoPropertyElapsedPlaybackTime,
    MPNowPlayingInfoPropertyPlaybackRate, MPNowPlayingPlaybackState, MPRemoteCommand,
    MPRemoteCommandCenter, MPRemoteCommandEvent, MPRemoteCommandHandlerStatus,
};
use std::{
    cell::{Cell, RefCell},
    ptr::NonNull,
    time::Duration,
};
use thufur_guest::protocol::message::{MediaCommand, Playback, Player, commands};

pub(crate) fn update(update: Update, commands: Commands) {
    let update = Cell::new(Some(update));
    let block = RcBlock::new(move || {
        if let Some(update) = update.take() {
            STATE.with_borrow_mut(|state| state.apply(update, commands));
        }
    });
    // SAFETY: The main queue, which runs the block once on the main thread.
    unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&block) };
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

#[derive(Default)]
struct State {
    holder: Option<Holder>,
    players: Players,
}

struct Holder {
    number: u32,
    targets: Vec<(Retained<MPRemoteCommand>, Retained<AnyObject>)>,
}

impl State {
    fn apply(&mut self, update: Update, sink: Commands) {
        let current = self.holder.as_ref().map(|holder| holder.number);
        let Some(update) = self.players.select(current, update) else {
            return;
        };
        match update {
            Update::Player(number, player, artwork) => {
                if current != Some(number)
                    && let Some(old) = self.holder.take()
                {
                    release(old);
                }
                let holder = self.holder.get_or_insert_with(|| Holder {
                    number,
                    targets: Vec::new(),
                });
                publish(holder, &player, artwork.as_deref(), sink);
            }
            Update::Gone(_) => {
                if let Some(old) = self.holder.take() {
                    release(old);
                }
            }
        }
    }
}

fn command_for(center: &MPRemoteCommandCenter, bit: u16) -> Retained<MPRemoteCommand> {
    // SAFETY: The shared command center's own commands.
    unsafe {
        match bit {
            commands::PLAY => center.playCommand(),
            commands::PAUSE => center.pauseCommand(),
            commands::TOGGLE => center.togglePlayPauseCommand(),
            commands::STOP => center.stopCommand(),
            commands::NEXT => center.nextTrackCommand(),
            commands::PREVIOUS => center.previousTrackCommand(),
            _ => Retained::into_super(center.changePlaybackPositionCommand()),
        }
    }
}

const BITS: [u16; 7] = [
    commands::PLAY,
    commands::PAUSE,
    commands::TOGGLE,
    commands::STOP,
    commands::NEXT,
    commands::PREVIOUS,
    commands::SEEK,
];

fn command(bit: u16, event: &MPRemoteCommandEvent) -> MediaCommand {
    match bit {
        commands::PLAY => MediaCommand::Play,
        commands::PAUSE => MediaCommand::Pause,
        commands::TOGGLE => MediaCommand::Toggle,
        commands::STOP => MediaCommand::Stop,
        commands::NEXT => MediaCommand::Next,
        commands::PREVIOUS => MediaCommand::Previous,
        _ => {
            // SAFETY: The position command's events are position events.
            let event = unsafe {
                &*(event as *const MPRemoteCommandEvent)
                    .cast::<MPChangePlaybackPositionCommandEvent>()
            };
            // SAFETY: Reading the event's position.
            let seconds = unsafe { event.positionTime() };
            MediaCommand::Seek((seconds.max(0.0) * 1e6) as u64)
        }
    }
}

fn publish(holder: &mut Holder, player: &Player, artwork: Option<&[u8]>, sink: Commands) {
    // SAFETY: The shared command center and Now Playing center, their
    // commands and targets, and handlers that live as long as the targets.
    unsafe {
        let center = MPRemoteCommandCenter::sharedCommandCenter();
        if holder.targets.is_empty() {
            let number = holder.number;
            for bit in BITS {
                let target = command_for(&center, bit);
                let handler = RcBlock::new(move |event: NonNull<MPRemoteCommandEvent>| {
                    sink(number, command(bit, event.as_ref()));
                    MPRemoteCommandHandlerStatus::Success
                });
                let registration = target.addTargetWithHandler(&handler);
                holder.targets.push((target, registration));
            }
        }
        for bit in BITS {
            command_for(&center, bit).setEnabled(player.commands & bit != 0);
        }
        let info = NSMutableDictionary::<NSString, AnyObject>::new();
        let set = |key: &NSString, value: &AnyObject| info.insert(key, value);
        // An empty string would show as an empty part of the Mac's line.
        for (key, text) in [
            (MPMediaItemPropertyTitle, &player.title),
            (MPMediaItemPropertyArtist, &player.artist),
            (MPMediaItemPropertyAlbumTitle, &player.album),
        ] {
            if !text.is_empty() {
                set(key, &NSString::from_str(text));
            }
        }
        let playing = player.playback == Some(Playback::Playing);
        set(
            MPNowPlayingInfoPropertyPlaybackRate,
            &NSNumber::new_f64(if playing { rate(player) } else { 0.0 }),
        );
        if let Some(duration) = player.duration_us {
            let seconds = duration as f64 / 1e6;
            set(
                MPMediaItemPropertyPlaybackDuration,
                &NSNumber::new_f64(seconds),
            );
        }
        if let Some(position) = position_us(player, Duration::ZERO) {
            set(
                MPNowPlayingInfoPropertyElapsedPlaybackTime,
                &NSNumber::new_f64(position / 1e6),
            );
        }
        if let Some(image) = artwork
            .and_then(|bytes| NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(bytes)))
        {
            let size = image.size();
            let handler = RcBlock::new(move |_: NSSize| NonNull::from(&*image));
            let artwork = MPMediaItemArtwork::initWithBoundsSize_requestHandler(
                MPMediaItemArtwork::alloc(),
                size,
                &handler,
            );
            set(MPMediaItemPropertyArtwork, &artwork);
        }
        let now_playing = MPNowPlayingInfoCenter::defaultCenter();
        now_playing.setNowPlayingInfo(Some(&info));
        now_playing.setPlaybackState(match player.playback {
            Some(Playback::Playing) => MPNowPlayingPlaybackState::Playing,
            Some(Playback::Paused) => MPNowPlayingPlaybackState::Paused,
            Some(Playback::Stopped) => MPNowPlayingPlaybackState::Stopped,
            None => MPNowPlayingPlaybackState::Unknown,
        });
    }
}

/// Gives Now Playing up: clearing it alone would keep the media keys.
fn release(holder: Holder) {
    // SAFETY: The targets this holder registered on the shared commands.
    unsafe {
        for (command, target) in holder.targets {
            command.removeTarget(Some(&target));
            command.setEnabled(false);
        }
        let now_playing = MPNowPlayingInfoCenter::defaultCenter();
        now_playing.setNowPlayingInfo(None);
        now_playing.setPlaybackState(MPNowPlayingPlaybackState::Stopped);
    }
}
