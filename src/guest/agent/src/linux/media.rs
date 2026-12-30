//! MPRIS does not signal steady position advance, so position is queried on
//! each change and the host advances it by playback rate in between.
use super::desktop::AGENT;
use std::{
    collections::HashMap,
    fs,
    io::Read,
    process::{Command, Stdio},
    sync::{OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};
use thufur_guest_protocol::{
    MAX_ARTWORK,
    message::{MediaCommand, Playback, Player, Purpose, Repeat, Representation, commands},
};
use zbus::{
    MatchRule,
    blocking::{Connection, MessageIterator, Proxy, fdo::DBusProxy, fdo::PropertiesProxy},
    message::Type,
    names::InterfaceName,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value},
};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";

enum Event {
    Changed,
    Resend,
    Command(MediaCommand),
    /// Empty bytes signal a failed download.
    Downloaded(String, Vec<u8>),
}

static EVENTS: OnceLock<mpsc::Sender<Event>> = OnceLock::new();

fn send(event: Event) {
    if let Some(events) = EVENTS.get() {
        let _ = events.send(event);
    }
}

pub(crate) fn resend() {
    send(Event::Resend);
}

pub(crate) fn command(command: MediaCommand) {
    send(Event::Command(command));
}

pub fn start() -> bool {
    let Ok(connection) = Connection::session() else {
        return false;
    };
    let (sender, events) = mpsc::channel();
    if EVENTS.set(sender.clone()).is_err() {
        return false;
    }
    let player_signal = |interface, member| {
        MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(interface)
            .and_then(|rule| rule.member(member))
            .and_then(|rule| rule.path(PATH))
            .map(|rule| rule.build())
    };
    let rules = [
        player_signal("org.freedesktop.DBus.Properties", "PropertiesChanged"),
        player_signal(PLAYER, "Seeked"),
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender("org.freedesktop.DBus")
            .and_then(|rule| rule.interface("org.freedesktop.DBus"))
            .and_then(|rule| rule.member("NameOwnerChanged"))
            .map(|rule| rule.build()),
    ];
    for rule in rules {
        let Ok(rule) = rule else {
            return false;
        };
        let Ok(iterator) = MessageIterator::for_match_rule(rule, &connection, Some(64)) else {
            return false;
        };
        let sender = sender.clone();
        let started = thread::Builder::new()
            .name("media-signals".into())
            .spawn(move || {
                for message in iterator {
                    if message.is_err() || sender.send(Event::Changed).is_err() {
                        return;
                    }
                }
            });
        if started.is_err() {
            return false;
        }
    }
    let spawned = thread::Builder::new()
        .name("media".into())
        .spawn(move || run(&connection, &events));
    spawned.is_ok()
}

#[derive(Default)]
struct Players {
    started: HashMap<String, Instant>,
    current: Option<String>,
    artwork: Option<(String, Vec<u8>)>,
    download: Option<(String, Option<Vec<u8>>)>,
    sent: Option<Option<Player>>,
}

fn run(connection: &Connection, events: &mpsc::Receiver<Event>) {
    let mut players = Players::default();
    let _ = send_player(connection, &mut players);
    for event in events {
        for event in std::iter::once(event).chain(events.try_iter()) {
            match event {
                Event::Changed => {}
                Event::Resend => {
                    players.sent = None;
                    players.artwork = None;
                }
                Event::Downloaded(url, bytes) => {
                    if let Some((asked, done)) = &mut players.download
                        && *asked == url
                    {
                        *done = Some(bytes);
                    }
                }
                Event::Command(command) => {
                    if let Some(name) = &players.current {
                        let _ = carry_out(connection, name, command);
                    }
                }
            }
        }
        let _ = send_player(connection, &mut players);
    }
}

fn send_player(connection: &Connection, players: &mut Players) -> zbus::Result<()> {
    let names: Vec<String> = DBusProxy::new(connection)?
        .list_names()?
        .into_iter()
        .map(|name| name.to_string())
        .filter(|name| name.starts_with(PREFIX))
        .collect();
    players.started.retain(|name, _| names.contains(name));
    let mut read = HashMap::new();
    for name in &names {
        if let Ok(properties) = properties(connection, name) {
            let playing = text(&properties, "PlaybackStatus").as_deref() == Some("Playing");
            match (playing, players.started.contains_key(name)) {
                (true, false) => {
                    players.started.insert(name.clone(), Instant::now());
                }
                (false, true) => {
                    players.started.remove(name);
                }
                _ => {}
            }
            read.insert(name.clone(), properties);
        }
    }
    let latest = players
        .started
        .iter()
        .max_by_key(|(_, started)| **started)
        .map(|(name, _)| name.clone());
    players.current = latest.or_else(|| {
        players
            .current
            .clone()
            .filter(|name| read.contains_key(name))
    });
    let current = players.current.clone();
    let player = current
        .as_ref()
        .and_then(|name| read.get(name).map(|properties| (name, properties)))
        .map(|(name, properties)| player(connection, name, properties, players));
    if players.sent.as_ref() != Some(&player)
        && let Some((shared, _)) = AGENT.get()
    {
        shared.with(|agent| agent.media(player.clone()));
        players.sent = Some(player);
    }
    Ok(())
}

fn properties(connection: &Connection, name: &str) -> zbus::Result<HashMap<String, OwnedValue>> {
    let proxy = PropertiesProxy::builder(connection)
        .destination(name.to_string())?
        .path(PATH)?
        .build()?;
    Ok(proxy.get_all(InterfaceName::try_from(PLAYER)?)?)
}

fn player(
    connection: &Connection,
    name: &str,
    properties: &HashMap<String, OwnedValue>,
    players: &mut Players,
) -> Player {
    let metadata: HashMap<String, OwnedValue> = properties
        .get("Metadata")
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| HashMap::try_from(value).ok())
        .unwrap_or_default();
    let field = |key: &str| text(&metadata, key).unwrap_or_default();
    let artist = metadata
        .get("xesam:artist")
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| Vec::<String>::try_from(value).ok())
        .map(|artists| artists.join(", "))
        .unwrap_or_default();
    let flag = |key: &str| {
        properties
            .get(key)
            .and_then(|value| bool::try_from(value).ok())
            .unwrap_or(false)
    };
    let mut available = 0;
    for (key, bits) in [
        ("CanPlay", commands::PLAY | commands::TOGGLE),
        ("CanPause", commands::PAUSE | commands::TOGGLE),
        ("CanGoNext", commands::NEXT),
        ("CanGoPrevious", commands::PREVIOUS),
        ("CanSeek", commands::SEEK),
        ("CanControl", commands::STOP),
    ] {
        if flag(key) {
            available |= bits;
        }
    }
    if properties.contains_key("Shuffle") {
        available |= commands::SHUFFLE;
    }
    if properties.contains_key("LoopStatus") {
        available |= commands::REPEAT;
    }
    let duration = metadata
        .get("mpris:length")
        .and_then(number)
        .filter(|length| *length > 0);
    // The position is read now, so it was true no time ago.
    let position = Proxy::new(connection, name.to_string(), PATH, PLAYER)
        .ok()
        .and_then(|proxy| proxy.get_property::<i64>("Position").ok())
        .and_then(|position| u64::try_from(position).ok())
        .map(|position| (position, 0));
    let rate = properties
        .get("Rate")
        .and_then(|value| f64::try_from(value).ok())
        .map(|rate| (rate * 1000.0).round().clamp(0.0, f64::from(u16::MAX)) as u16);
    Player {
        title: field("xesam:title"),
        artist,
        album: field("xesam:album"),
        playback: match text(properties, "PlaybackStatus").as_deref() {
            Some("Playing") => Some(Playback::Playing),
            Some("Paused") => Some(Playback::Paused),
            Some("Stopped") => Some(Playback::Stopped),
            _ => None,
        },
        rate,
        shuffle: properties
            .get("Shuffle")
            .and_then(|value| bool::try_from(value).ok()),
        repeat: match text(properties, "LoopStatus").as_deref() {
            Some("None") => Some(Repeat::Off),
            Some("Track") => Some(Repeat::One),
            Some("Playlist") => Some(Repeat::All),
            _ => None,
        },
        commands: available,
        duration_us: duration,
        position_us: position,
        artwork: artwork(text(&metadata, "mpris:artUrl"), players),
    }
}

/// Supports `file://`, `http(s)://` (e.g. NetEase Cloud Music), and `data:`
/// (e.g. mpv MPRIS). Web artwork downloads asynchronously and re-sends the track.
fn artwork(url: Option<String>, players: &mut Players) -> Option<u32> {
    let url = url?;
    if players.artwork.as_ref().map(|(old, _)| old) != Some(&url) {
        let bytes = if let Some(path) = url.strip_prefix("file://") {
            // A file URL's host is empty or this machine's.
            let path = percent_decoded(path.strip_prefix("localhost").unwrap_or(path));
            path.starts_with('/').then(|| read_file(&path)).flatten()
        } else if url.starts_with("http://") || url.starts_with("https://") {
            downloaded(&url, players)
        } else {
            data_url(&url)
        }
        .filter(|bytes| bytes.len() <= MAX_ARTWORK)?;
        let media_type = match bytes.get(..4) {
            Some([0x89, b'P', b'N', b'G']) => "image/png",
            Some([0xff, 0xd8, ..]) => "image/jpeg",
            _ => return None,
        };
        let (shared, _) = AGENT.get()?;
        let representation = Representation {
            media_type: media_type.into(),
            size: Some(bytes.len() as u64),
        };
        let offer = shared
            .with(|agent| agent.offer(Purpose::Artwork, vec![representation], None))
            .ok()
            .flatten()?;
        shared.with(|agent| agent.desktop().state().artwork = Some((offer, bytes.clone())));
        players.artwork = Some((url, bytes));
    }
    let (shared, _) = AGENT.get()?;
    shared.with(|agent| {
        agent
            .desktop()
            .state()
            .artwork
            .as_ref()
            .map(|(offer, _)| *offer)
    })
}

/// Serializes web downloads to one at a time and caches failures so a player
/// rapidly changing URLs does not spawn unbounded downloads or retry failures.
fn downloaded(url: &str, players: &mut Players) -> Option<Vec<u8>> {
    match &players.download {
        Some((asked, done)) if asked == url => return done.clone().filter(|b| !b.is_empty()),
        Some((_, None)) => return None,
        _ => {}
    }
    players.download = Some((url.to_owned(), None));
    let url = url.to_owned();
    let spawned = thread::Builder::new()
        .name("artwork".into())
        .spawn(move || {
            let bytes = download(&url).unwrap_or_default();
            send(Event::Downloaded(url, bytes));
        });
    if spawned.is_err() {
        players.download = Some((String::new(), Some(Vec::new())));
    }
    None
}

/// Uses the guest's curl/wget so the agent needs no TLS of its own, bounding
/// protocols, redirects, size, and time because URLs come from untrusted players.
fn download(url: &str) -> Option<Vec<u8>> {
    let curl = [
        "-fsL",
        "--proto",
        "=http,https",
        "--proto-redir",
        "=http,https",
        "--max-redirs",
        "5",
        "--max-time",
        "20",
        "--",
        url,
    ];
    let wget = [
        "-q",
        "-O",
        "-",
        "--timeout=20",
        "--max-redirect=5",
        "--",
        url,
    ];
    [("curl", &curl[..]), ("wget", &wget[..])]
        .into_iter()
        .find_map(|(program, arguments)| limited(program, arguments))
}

const DOWNLOAD_TIME: Duration = Duration::from_secs(30);

fn limited(program: &str, arguments: &[&str]) -> Option<Vec<u8>> {
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    // The watchdog kills the program at the deadline; the child is reaped
    // only after the watchdog has ended, so its process ID cannot have gone
    // to another process by then.
    let pid = rustix::process::Pid::from_child(&child);
    let (finished, deadline) = mpsc::channel::<()>();
    let watchdog = thread::Builder::new()
        .name("artwork deadline".into())
        .spawn(move || {
            if deadline.recv_timeout(DOWNLOAD_TIME) == Err(mpsc::RecvTimeoutError::Timeout) {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        });
    let Ok(watchdog) = watchdog else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let mut bytes = Vec::new();
    let read = (&mut stdout)
        .take(MAX_ARTWORK as u64 + 1)
        .read_to_end(&mut bytes);
    drop(stdout);
    let _ = finished.send(());
    let _ = watchdog.join();
    let _ = child.kill();
    let status = child.wait().ok()?;
    (read.is_ok() && status.success() && !bytes.is_empty() && bytes.len() <= MAX_ARTWORK)
        .then_some(bytes)
}

/// Rejects non-regular files (devices, pipes) so an untrusted player path cannot block.
fn read_file(path: &str) -> Option<Vec<u8>> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_ARTWORK as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_ARTWORK as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_ARTWORK).then_some(bytes)
}

fn data_url(url: &str) -> Option<Vec<u8>> {
    let (header, payload) = url.strip_prefix("data:")?.split_once(',')?;
    if !header.ends_with(";base64") || payload.len() > MAX_ARTWORK.div_ceil(3) * 4 {
        return None;
    }
    use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD_INDIFFERENT};
    STANDARD_NO_PAD_INDIFFERENT.decode(payload).ok()
}

fn percent_decoded(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = bytes
            .get(index + 1..index + 3)
            .filter(|_| bytes[index] == b'%')
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        match escaped {
            Some(byte) => {
                decoded.push(byte);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn text(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let value = map.get(key)?;
    match &**value {
        Value::Str(text) => Some(text.to_string()),
        Value::ObjectPath(path) => Some(path.to_string()),
        _ => None,
    }
}

fn number(value: &OwnedValue) -> Option<u64> {
    match &**value {
        Value::I64(n) => u64::try_from(*n).ok(),
        Value::U64(n) => Some(*n),
        Value::I32(n) => u64::try_from(*n).ok(),
        Value::U32(n) => Some(u64::from(*n)),
        _ => None,
    }
}

fn carry_out(connection: &Connection, name: &str, command: MediaCommand) -> zbus::Result<()> {
    let proxy = Proxy::new(connection, name.to_string(), PATH, PLAYER)?;
    match command {
        MediaCommand::Play => proxy.call_method("Play", &())?,
        MediaCommand::Pause => proxy.call_method("Pause", &())?,
        MediaCommand::Toggle => proxy.call_method("PlayPause", &())?,
        MediaCommand::Stop => proxy.call_method("Stop", &())?,
        MediaCommand::Next => proxy.call_method("Next", &())?,
        MediaCommand::Previous => proxy.call_method("Previous", &())?,
        MediaCommand::Seek(position) => {
            let metadata: HashMap<String, OwnedValue> = proxy.get_property("Metadata")?;
            let track = metadata
                .get("mpris:trackid")
                .and_then(|value| value.try_clone().ok())
                .and_then(|value| OwnedObjectPath::try_from(value).ok())
                .unwrap_or_else(|| ObjectPath::from_static_str_unchecked("/").into());
            let position = i64::try_from(position).unwrap_or(i64::MAX);
            proxy.call_method("SetPosition", &(track, position))?
        }
        MediaCommand::Shuffle(on) => {
            proxy.set_property("Shuffle", on)?;
            return Ok(());
        }
        MediaCommand::Repeat(repeat) => {
            let status = match repeat {
                Repeat::Off => "None",
                Repeat::One => "Track",
                Repeat::All => "Playlist",
            };
            proxy.set_property("LoopStatus", status)?;
            return Ok(());
        }
    };
    Ok(())
}
