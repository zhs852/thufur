//! The main thread owns one MPRIS bus name while a guest holds the controls.
use gtk::{gio, glib, prelude::*};
use std::{cell::RefCell, path::PathBuf, sync::Arc, time::Instant};
use thufur_manager::desktop::{
    self,
    now_playing::{
        Commands, MediaCommand, NowPlaying, Playback, Player, Players, Repeat, Update, commands,
        position_us, rate,
    },
};

const PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT: &str = "org.mpris.MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const INTERFACES: &str = r#"<node>
  <interface name="org.mpris.MediaPlayer2">
    <method name="Raise"/>
    <method name="Quit"/>
    <property name="CanQuit" type="b" access="read"/>
    <property name="CanRaise" type="b" access="read"/>
    <property name="HasTrackList" type="b" access="read"/>
    <property name="Identity" type="s" access="read"/>
    <property name="DesktopEntry" type="s" access="read"/>
    <property name="SupportedUriSchemes" type="as" access="read"/>
    <property name="SupportedMimeTypes" type="as" access="read"/>
  </interface>
  <interface name="org.mpris.MediaPlayer2.Player">
    <method name="Next"/>
    <method name="Previous"/>
    <method name="Pause"/>
    <method name="PlayPause"/>
    <method name="Stop"/>
    <method name="Play"/>
    <method name="Seek"><arg name="Offset" type="x" direction="in"/></method>
    <method name="SetPosition">
      <arg name="TrackId" type="o" direction="in"/>
      <arg name="Position" type="x" direction="in"/>
    </method>
    <method name="OpenUri"><arg name="Uri" type="s" direction="in"/></method>
    <signal name="Seeked"><arg name="Position" type="x"/></signal>
    <property name="PlaybackStatus" type="s" access="read"/>
    <property name="LoopStatus" type="s" access="readwrite"/>
    <property name="Rate" type="d" access="read"/>
    <property name="Shuffle" type="b" access="readwrite"/>
    <property name="Metadata" type="a{sv}" access="read"/>
    <property name="Volume" type="d" access="read"/>
    <property name="Position" type="x" access="read"/>
    <property name="MinimumRate" type="d" access="read"/>
    <property name="MaximumRate" type="d" access="read"/>
    <property name="CanGoNext" type="b" access="read"/>
    <property name="CanGoPrevious" type="b" access="read"/>
    <property name="CanPlay" type="b" access="read"/>
    <property name="CanPause" type="b" access="read"/>
    <property name="CanSeek" type="b" access="read"/>
    <property name="CanControl" type="b" access="read"/>
  </interface>
</node>"#;
/// The player properties a change announces; Position is read when asked.
const ANNOUNCED: [&str; 11] = [
    "PlaybackStatus",
    "LoopStatus",
    "Rate",
    "Shuffle",
    "Metadata",
    "CanGoNext",
    "CanGoPrevious",
    "CanPlay",
    "CanPause",
    "CanSeek",
    "CanControl",
];

pub fn supply() {
    desktop::now_playing::supply(Box::new(Host));
}

struct Host;

impl NowPlaying for Host {
    fn update(&self, update: Update, commands: Commands) {
        // Queued even from the main thread, which may be inside a call
        // from the bus holding the state.
        glib::MainContext::default().spawn(async move {
            STATE.with_borrow_mut(|state| state.apply(update, commands));
        });
    }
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
    player: Player,
    at: Instant,
    artwork: Option<(Arc<[u8]>, PathBuf)>,
    commands: Commands,
    bus: Bus,
}

struct Bus {
    owner: Option<gio::OwnerId>,
    connection: RefCell<Option<(gio::DBusConnection, Vec<gio::RegistrationId>)>>,
}

impl Drop for Bus {
    fn drop(&mut self) {
        if let Some((connection, registrations)) = self.connection.take() {
            for registration in registrations {
                let _ = connection.unregister_object(registration);
            }
        }
        if let Some(owner) = self.owner.take() {
            gio::bus_unown_name(owner);
        }
    }
}

impl State {
    fn apply(&mut self, update: Update, commands: Commands) {
        let current = self.holder.as_ref().map(|holder| holder.number);
        let Some(update) = self.players.select(current, update) else {
            return;
        };
        let Update::Player(number, player, artwork) = update else {
            self.holder = None;
            return;
        };
        let holder = match &mut self.holder {
            Some(holder) => {
                holder.number = number;
                holder.player = player;
                holder.at = Instant::now();
                holder.commands = commands;
                holder
            }
            None => self.holder.insert(Holder {
                number,
                player,
                at: Instant::now(),
                artwork: None,
                commands,
                bus: own(),
            }),
        };
        holder.show_artwork(artwork);
        announce(holder);
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        self.show_artwork(None);
    }
}

impl Holder {
    /// Keeps the artwork in a file, which MPRIS names by URL.
    fn show_artwork(&mut self, artwork: Option<Arc<[u8]>>) {
        let same = match (&self.artwork, &artwork) {
            (Some((shown, _)), Some(new)) => Arc::ptr_eq(shown, new),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        if let Some((_, path)) = self.artwork.take() {
            let _ = std::fs::remove_file(path);
        }
        let Some(bytes) = artwork else {
            return;
        };
        let folder = glib::user_runtime_dir().join(crate::app::ID);
        static WRITTEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let serial = WRITTEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // A new name for new artwork, which a player shown elsewhere would
        // otherwise keep from its cache.
        let path = folder.join(format!("artwork-{serial}.{}", extension(&bytes)));
        if std::fs::create_dir_all(&folder).is_ok() && std::fs::write(&path, &bytes).is_ok() {
            self.artwork = Some((bytes, path));
        }
    }

    fn position(&self) -> i64 {
        position_us(&self.player, self.at.elapsed()).unwrap_or_default() as i64
    }

    fn can(&self, bits: u16) -> bool {
        self.player.commands & bits != 0
    }

    fn property(&self, name: &str) -> Option<glib::Variant> {
        let player = &self.player;
        Some(match name {
            "PlaybackStatus" => match player.playback {
                Some(Playback::Playing) => "Playing",
                Some(Playback::Paused) => "Paused",
                Some(Playback::Stopped) | None => "Stopped",
            }
            .to_variant(),
            "LoopStatus" => match player.repeat {
                Some(Repeat::One) => "Track",
                Some(Repeat::All) => "Playlist",
                Some(Repeat::Off) | None => "None",
            }
            .to_variant(),
            "Rate" => rate(player).to_variant(),
            "Shuffle" => player.shuffle.unwrap_or(false).to_variant(),
            "Metadata" => self.metadata(),
            "Volume" | "MinimumRate" | "MaximumRate" => 1.0f64.to_variant(),
            "Position" => self.position().to_variant(),
            "CanGoNext" => self.can(commands::NEXT).to_variant(),
            "CanGoPrevious" => self.can(commands::PREVIOUS).to_variant(),
            "CanPlay" => self.can(commands::PLAY | commands::TOGGLE).to_variant(),
            "CanPause" => self.can(commands::PAUSE | commands::TOGGLE).to_variant(),
            "CanSeek" => self.can(commands::SEEK).to_variant(),
            "CanControl" => true.to_variant(),
            _ => return None,
        })
    }

    fn metadata(&self) -> glib::Variant {
        let player = &self.player;
        let metadata = glib::VariantDict::new(None);
        metadata.insert_value("mpris:trackid", &track(self.number).to_variant());
        metadata.insert_value("xesam:title", &player.title.to_variant());
        if !player.artist.is_empty() {
            metadata.insert_value("xesam:artist", &vec![player.artist.clone()].to_variant());
        }
        if !player.album.is_empty() {
            metadata.insert_value("xesam:album", &player.album.to_variant());
        }
        if let Some(duration) = player.duration_us {
            let length = i64::try_from(duration).unwrap_or(i64::MAX);
            metadata.insert_value("mpris:length", &length.to_variant());
        }
        if let Some((_, path)) = &self.artwork {
            let url = gio::File::for_path(path).uri();
            metadata.insert_value("mpris:artUrl", &url.to_variant());
        }
        metadata.end()
    }

    fn command(&self, method: &str, parameters: &glib::Variant) -> Option<MediaCommand> {
        let toggle = |bit, command| self.can(bit).then_some(command);
        match method {
            "Play" => toggle(commands::PLAY, MediaCommand::Play)
                .or_else(|| toggle(commands::TOGGLE, MediaCommand::Toggle)),
            "Pause" => toggle(commands::PAUSE, MediaCommand::Pause)
                .or_else(|| toggle(commands::TOGGLE, MediaCommand::Toggle)),
            "PlayPause" => toggle(commands::TOGGLE, MediaCommand::Toggle),
            "Stop" => toggle(commands::STOP, MediaCommand::Stop),
            "Next" => toggle(commands::NEXT, MediaCommand::Next),
            "Previous" => toggle(commands::PREVIOUS, MediaCommand::Previous),
            "Seek" => {
                let (offset,) = parameters.get::<(i64,)>()?;
                let to = self.position().saturating_add(offset).max(0) as u64;
                toggle(commands::SEEK, MediaCommand::Seek(to))
            }
            "SetPosition" => {
                let (_, to) = parameters.get::<(glib::variant::ObjectPath, i64)>()?;
                toggle(commands::SEEK, MediaCommand::Seek(u64::try_from(to).ok()?))
            }
            _ => None,
        }
    }

    fn set(&self, name: &str, value: &glib::Variant) -> Option<MediaCommand> {
        match name {
            "Shuffle" if self.can(commands::SHUFFLE) => Some(MediaCommand::Shuffle(value.get()?)),
            "LoopStatus" if self.can(commands::REPEAT) => {
                Some(MediaCommand::Repeat(match value.str()? {
                    "Track" => Repeat::One,
                    "Playlist" => Repeat::All,
                    _ => Repeat::Off,
                }))
            }
            _ => None,
        }
    }
}

fn track(number: u32) -> glib::variant::ObjectPath {
    glib::variant::ObjectPath::try_from(format!("/moe/zhs/Thufur/Session{number}"))
        .expect("a valid object path")
}

fn extension(bytes: &[u8]) -> &'static str {
    match bytes {
        [0xff, 0xd8, ..] => "jpg",
        [b'R', b'I', b'F', b'F', ..] => "webp",
        [b'B', b'M', ..] => "bmp",
        _ => "png",
    }
}

fn own() -> Bus {
    let name = format!("{ROOT}.Thufur.instance{}", std::process::id());
    let owner = gio::bus_own_name(
        gio::BusType::Session,
        &name,
        gio::BusNameOwnerFlags::NONE,
        |connection, _| {
            STATE.with_borrow(|state| {
                if let Some(holder) = &state.holder {
                    let registrations = register(&connection);
                    holder
                        .bus
                        .connection
                        .replace(Some((connection, registrations)));
                }
            });
        },
        |_, _| {},
        |_, _| {},
    );
    Bus {
        owner: Some(owner),
        connection: RefCell::default(),
    }
}

fn register(connection: &gio::DBusConnection) -> Vec<gio::RegistrationId> {
    let Ok(node) = gio::DBusNodeInfo::for_xml(INTERFACES) else {
        return Vec::new();
    };
    [ROOT, PLAYER]
        .into_iter()
        .filter_map(|name| node.lookup_interface(name))
        .filter_map(|interface| {
            connection
                .register_object(PATH, &interface)
                .method_call(|_, _, _, _, method, parameters, invocation| {
                    STATE.with_borrow(|state| {
                        if let Some(holder) = &state.holder
                            && let Some(command) = holder.command(method, &parameters)
                        {
                            (holder.commands)(holder.number, command);
                        }
                    });
                    invocation.return_value(None);
                })
                .property(|_, _, _, interface, name| {
                    STATE.with_borrow(|state| {
                        let holder = state.holder.as_ref();
                        let value = if interface == ROOT {
                            root_property(name)
                        } else {
                            holder.and_then(|holder| holder.property(name))
                        };
                        value.unwrap_or_else(|| false.to_variant())
                    })
                })
                .set_property(|_, _, _, _, name, value| {
                    STATE.with_borrow(|state| {
                        let Some(holder) = &state.holder else {
                            return false;
                        };
                        let command = holder.set(name, &value);
                        if let Some(command) = command {
                            (holder.commands)(holder.number, command);
                        }
                        command.is_some()
                    })
                })
                .build()
                .ok()
        })
        .collect()
}

fn root_property(name: &str) -> Option<glib::Variant> {
    Some(match name {
        "CanQuit" | "CanRaise" | "HasTrackList" => false.to_variant(),
        "Identity" => "Thufur".to_variant(),
        "DesktopEntry" => crate::app::ID.to_variant(),
        "SupportedUriSchemes" | "SupportedMimeTypes" => Vec::<String>::new().to_variant(),
        _ => return None,
    })
}

fn announce(holder: &Holder) {
    let connection = holder.bus.connection.borrow();
    let Some((connection, _)) = connection.as_ref() else {
        return;
    };
    let changed = glib::VariantDict::new(None);
    for name in ANNOUNCED {
        if let Some(value) = holder.property(name) {
            changed.insert_value(name, &value);
        }
    }
    let arguments = glib::Variant::tuple_from_iter([
        PLAYER.to_variant(),
        changed.end(),
        Vec::<String>::new().to_variant(),
    ]);
    let _ = connection.emit_signal(
        None,
        PATH,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        Some(&arguments),
    );
}

#[test]
fn media_controls_follow_playback_transitions() {
    use Playback::{Paused, Playing};
    STATE.with_borrow_mut(|state| {
        // Keep the test off the desktop's real session bus.
        state.holder = Some(Holder {
            number: 1,
            player: Player::default(),
            at: Instant::now(),
            artwork: None,
            commands: |_, _| {},
            bus: Bus {
                owner: None,
                connection: RefCell::default(),
            },
        });
        let mut apply = |update| {
            state.apply(update, |_, _| {});
            state.holder.as_ref().map(|holder| holder.number)
        };
        let player = |number, playback| {
            let player = Player {
                playback: Some(playback),
                ..Player::default()
            };
            Update::Player(number, player, None)
        };
        assert_eq!(apply(player(1, Playing)), Some(1));
        assert_eq!(apply(player(2, Playing)), Some(2));
        assert_eq!(apply(player(1, Playing)), Some(2));
        assert_eq!(apply(player(2, Paused)), Some(2));
        assert_eq!(apply(player(1, Paused)), Some(2));
        assert_eq!(apply(player(1, Playing)), Some(1));
        assert_eq!(apply(Update::Gone(2)), Some(1));
        assert_eq!(apply(Update::Gone(1)), None);
    });
}
