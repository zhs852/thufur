//! Control messages on stream 0: a little-endian `u16` kind, then the body's
//! postcard encoding with nothing left over. A side answers a kind it does
//! not know with [`Message::Unsupported`], since an agent outlasts host
//! updates; a known kind that does not decode or breaks a bound is a
//! protocol error.
use crate::{Error, StreamId, frame};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Bytes in a name, version or media type.
pub const MAX_TEXT: usize = 128;
/// Bytes in a protocol error's reason.
pub const MAX_REASON: usize = 512;
pub const MAX_CAPABILITIES: usize = 64;
pub const MAX_REPRESENTATIONS: usize = 32;
/// Items one machine shares.
pub const MAX_SHARED: usize = 512;
/// Directories one change notice names; more become the whole folder.
pub const MAX_CHANGED: usize = 256;
/// Windows one list holds; a guest with more lists the front-most.
pub const MAX_WINDOWS: usize = 512;
/// Applications in a list, and the bytes of one's icon.
pub const MAX_APPLICATIONS: usize = 256;
pub const MAX_ICON: usize = 60 * 1024;
/// The most icons the guest's notification area lists at once.
pub const MAX_TRAY: usize = 128;
/// Addresses one network report holds.
pub const MAX_ADDRESSES: usize = 32;
/// Arguments one program takes, and the bytes of each, of its program and
/// directory.
pub const MAX_ARGUMENTS: usize = 256;
pub const MAX_ARGUMENT: usize = 4096;
/// The bytes a receiver takes of a program's output, and of its errors.
pub const MAX_OUTPUT: usize = 16 << 20;

/// The neutral model's plain text and image representations.
pub const TEXT: &str = "text/plain;charset=utf-8";
pub const PNG: &str = "image/png";

/// A feature, by number, so that a side reads a newer side's list and
/// skips what it does not know.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Feature(pub u16);

impl Feature {
    pub const CLIPBOARD: Self = Self(1);
    pub const DRAG: Self = Self(2);
    pub const FOLDERS: Self = Self(3);
    pub const MEDIA: Self = Self(4);
    pub const WINDOW_LIST: Self = Self(5);
    pub const WINDOW_CONTROL: Self = Self(6);
    pub const APPLICATIONS: Self = Self(7);
    /// Asking for the windows and applications once, without seamless mode.
    pub const QUERIES: Self = Self(8);
    /// Showing one window on a head of its own, without seamless mode.
    pub const WINDOW_CAPTURE: Self = Self(9);
    /// Saying when a guest program holds the pointer inside part of the
    /// desktop, as a game does, so the host holds its own pointer too.
    pub const POINTER_HOLD: Self = Self(10);
    /// Running a program the host asks for, as the guest's signed-in user,
    /// and returning its output and how it ended; and writing or reading a
    /// file the host names, as that user.
    pub const EXEC: Self = Self(11);
    /// Setting each head to the mode its display driver prefers whenever the
    /// driver reports a new one, which follows the host's window.
    pub const RESOLUTION: Self = Self(12);
    /// Shutting the guest down or restarting it as its user would, when the
    /// host asks.
    pub const POWER: Self = Self(13);
    /// Shutting the guest down, changing a setting of its firmware while it
    /// is off and starting it again, when the agent asks, as an installer
    /// that changes the guest's boot policy does.
    pub const FIRMWARE: Self = Self(14);
    /// The icons of the guest's notification area while the host shows the
    /// guest's windows, which the host clicks as the taskbar would.
    pub const TRAY: Self = Self(15);
}

/// A feature at the highest version a side supports.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Capability {
    pub feature: Feature,
    pub version: u16,
}

/// The first message of each side after a reset.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Hello {
    pub major: u16,
    /// A display string: the side's product or system.
    pub name: String,
    /// The side's version, which the host compares with the agent it carries.
    pub version: String,
    pub capabilities: Vec<Capability>,
}

/// A program the host asks the guest to run, as its signed-in user, with
/// no input. The host opens `output` and `errors`, on which the agent sends
/// what the program wrote to each, at most [`MAX_OUTPUT`] bytes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Run {
    pub program: String,
    pub arguments: Vec<String>,
    /// Where it runs; the user's home when none.
    pub directory: Option<String>,
    pub output: StreamId,
    pub errors: StreamId,
}

/// How a program the host asked for ended.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Exit {
    Code(i32),
    /// Ended by this signal, on a system that has signals.
    Signal(i32),
    /// It could not start, or the guest refused it, for this reason.
    Failed(String),
}

/// A file the host writes in the guest, as the signed-in user, sending its
/// `size` bytes on `stream`, which it opens. A relative path is in the
/// user's home; missing directories are made, and the file takes its place
/// only once whole.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PutFile {
    pub path: String,
    pub size: u64,
    pub stream: StreamId,
}

/// A file the host reads from the guest, whose bytes the agent sends on
/// `stream`, which the host opens.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GetFile {
    pub path: String,
    pub stream: StreamId,
}

/// How the agent answered a file request: the file's size, or why not.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FileResult {
    Done(u64),
    Failed(String),
}

/// The guest's names on its network.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Network {
    pub host_name: String,
    /// Its addresses others can reach it at, IPv4 before IPv6.
    pub addresses: Vec<String>,
}

/// What an offer is for. An offer replaces the sender's previous one of the
/// same purpose.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Purpose {
    Clipboard,
    Drag,
    /// The guest player's artwork, whose representation is the image.
    Artwork,
}

/// Content one side holds for the other, fetched only when used.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Offer {
    pub id: u32,
    pub purpose: Purpose,
    pub representations: Vec<Representation>,
    /// A file tree, whose listing is [`Item::Tree`] and whose files are
    /// [`Item::File`] by their place in it.
    pub tree: Option<Tree>,
}

/// A file tree's size, for progress before its listing arrives.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Tree {
    pub entries: u32,
    pub bytes: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Representation {
    /// Such as `text/plain;charset=utf-8` or `image/png`.
    pub media_type: String,
    /// The size in bytes, when the sender knows it.
    pub size: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Item {
    Representation(u16),
    /// The offer's file tree as a [`crate::tree`] listing.
    Tree,
    /// A file of the offer's tree by its place in the listing.
    File(u32),
}

/// A drag entering the other side's head at a position in its pixels, with
/// the offer it carries.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Drag {
    pub offer: u32,
    pub head: u32,
    pub x: u32,
    pub y: u32,
}

/// A place on a head, in its pixels, as where a drag is.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Position {
    pub head: u32,
    pub x: u32,
    pub y: u32,
}

/// A host item a machine shares, at the top of the guest's shared folder,
/// where paths start with its name.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Shared {
    pub name: String,
    pub directory: bool,
    pub writable: bool,
}

/// What the agent reads from the shared folder on `stream`, which it opens
/// and the host closes: a directory's entries as a [`crate::tree`] listing
/// of single names, or a range of a file's bytes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FolderRead {
    pub stream: StreamId,
    pub path: String,
    pub range: Option<(u64, u64)>,
}

/// A file the agent writes to the shared folder, sending its bytes on
/// `stream`, which it opens; the host answers `id` once they are in place.
/// `base` is the host's time of the version the guest changed, by which
/// the host finds a conflict.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FolderWrite {
    pub id: u32,
    pub stream: StreamId,
    pub path: String,
    pub size: u64,
    pub modified: Option<u64>,
    pub base: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FolderChange {
    MakeDirectory(String),
    Rename {
        from: String,
        to: String,
    },
    Delete(String),
    /// A rename that replaces what `to` names, as a POSIX rename does.
    Replace {
        from: String,
        to: String,
    },
}

/// How the host answered a write or change.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FolderAnswer {
    /// Done; a write reports the time the host gave the file.
    Done(Option<u64>),
    /// The host's file changed too, so the guest's version went beside it
    /// at this path, on both sides.
    Conflict(String),
    NotFound,
    Exists,
    ReadOnly,
    Failed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Playback {
    Playing,
    Paused,
    Stopped,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Repeat {
    Off,
    One,
    All,
}

/// The commands a player takes, as bits of [`Player::commands`].
pub mod commands {
    pub const PLAY: u16 = 1;
    pub const PAUSE: u16 = 1 << 1;
    pub const TOGGLE: u16 = 1 << 2;
    pub const STOP: u16 = 1 << 3;
    pub const NEXT: u16 = 1 << 4;
    pub const PREVIOUS: u16 = 1 << 5;
    pub const SEEK: u16 = 1 << 6;
    pub const SHUFFLE: u16 = 1 << 7;
    pub const REPEAT: u16 = 1 << 8;
}

/// The guest's player, the one its system names as the user's. Every
/// property may be absent, and all are display strings only.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Player {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub playback: Option<Playback>,
    /// The playback rate in thousandths, 1000 at normal speed.
    pub rate: Option<u16>,
    pub shuffle: Option<bool>,
    pub repeat: Option<Repeat>,
    pub commands: u16,
    pub duration_us: Option<u64>,
    /// The position in microseconds and how long ago it was true, since
    /// the two sides' clocks differ.
    pub position_us: Option<(u64, u64)>,
    /// The guest's artwork offer, which the host fetches.
    pub artwork: Option<u32>,
}

/// What the host asks of the guest's player.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum MediaCommand {
    Play,
    Pause,
    Toggle,
    Stop,
    Next,
    Previous,
    /// To a position in microseconds.
    Seek(u64),
    Shuffle(bool),
    Repeat(Repeat),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Power {
    Off,
    Restart,
}

/// A setting of the machine's firmware, which the host changes only while
/// the machine is off.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FirmwareSetting {
    SecureBoot(bool),
    /// Thufur's display adapter in place of a PC's VGA adapter, with Secure
    /// Boot as given.
    ThufurDisplay {
        secure_boot: bool,
    },
}

/// A rectangle in a head's pixels, from its top-left corner.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Where a guest program holds the pointer, as a game does with `ClipCursor`:
/// the head and the part of it the pointer cannot leave.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Hold {
    pub head: u32,
    pub frame: Rect,
}

/// What a guest window is for, which decides how the host treats it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum WindowKind {
    /// A window the user works in, which can take focus.
    Normal,
    /// A window shown over others for a moment, such as a dropdown.
    Popup,
    Menu,
    Tooltip,
    /// A window the pointer passes through, which shows only as a capture.
    Overlay,
}

/// A guest window as the host shows it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Window {
    /// The window's identity while it exists; the agent may reuse one only
    /// after a list without it.
    pub id: u64,
    /// The head it is on, the one holding most of it, or any while minimized.
    pub head: u32,
    /// Its visible frame on that head, without the guest's shadow; empty while
    /// minimized.
    pub frame: Rect,
    /// The radius of its rounded corners, in the head's pixels.
    pub radius: u16,
    pub kind: WindowKind,
    /// The window it belongs to, which it stays in front of.
    pub owner: Option<u64>,
    /// A display string only.
    pub title: String,
    pub maximized: bool,
    /// Whether it is minimized, which only a list of what is running shows.
    pub minimized: bool,
    pub resizable: bool,
    /// Whether it stays in front of every window that does not, as an
    /// always-on-top window does.
    pub topmost: bool,
    pub focused: bool,
    /// The head showing only this window: a window head with its capture,
    /// apart from what covers it, or its own head while it holds that in
    /// exclusive full screen. A window without one shows as a crop of its
    /// head.
    pub surface: Option<u32>,
}

/// An application the guest can open, as its Start menu names it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Application {
    pub id: u32,
    pub name: String,
}

/// A program's icon in the guest's notification area.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TrayIcon {
    /// The icon's identity while it is listed, which its image and clicks
    /// name.
    pub id: u32,
    /// Its tooltip, whose lines break at `\n`.
    pub tip: String,
    /// Whether Windows shows it on the taskbar itself rather than among the
    /// hidden icons, as the user chose.
    pub promoted: bool,
}

/// A click on a notification-area icon, as the taskbar sends it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum TrayClick {
    Left,
    Right,
    /// The second click of a double click, after a [`TrayClick::Left`].
    Double,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum WindowControl {
    /// Bring it to the front with the keyboard focus.
    Activate,
    /// Move or resize it to this visible frame on its head.
    Frame(Rect),
    Minimize,
    /// Ask it to close, as its close button does.
    Close,
}

/// What the host asks the agent once, which an [`Answer`] with its id answers.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Query {
    /// The guest's windows now, front-most first.
    Windows,
    /// What the guest can open now, which [`Message::Launch`] names by id.
    Applications,
    /// Show this window on a head of its own, apart from what covers it.
    Capture(u64),
    /// Stop what [`Query::Capture`] started.
    EndCapture,
}

/// How the agent answered a [`Query`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Answer {
    /// The windows, or none while the guest cannot list them.
    Windows(Option<Vec<Window>>),
    Applications(Vec<Application>),
    /// The head showing the window, or none when it cannot show there.
    Captured(Option<u32>),
}

/// The guest pointer's shape, for a host that shows its own pointer over
/// the guest's windows. A shape of the guest's own arrives as the arrow.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum PointerShape {
    #[default]
    Arrow,
    Text,
    Hand,
    Cross,
    Wait,
    NotAllowed,
    Move,
    ResizeVertical,
    ResizeHorizontal,
    /// Along the diagonal from top left to bottom right.
    ResizeDown,
    /// Along the diagonal from bottom left to top right.
    ResizeUp,
    /// No pointer: the window under it hides the system's and may draw its own.
    Hidden,
}

/// Opens `stream`, on which the other side sends the item and then closes it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Fetch {
    pub stream: StreamId,
    pub offer: u32,
    pub item: Item,
}

/// How a stream ended.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Outcome {
    Complete,
    Cancelled,
    /// The sender could not read the item.
    Failed,
    /// The offer was replaced or the item does not exist.
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Message {
    Hello(Hello),
    /// The host's features in use: those both sides support that the
    /// user's settings allow, at the lower version.
    Allowed(Vec<Capability>),
    /// The answer to a kind the receiver does not know.
    Unsupported(u16),
    /// The sender's last message before its side resets the channel.
    ProtocolError(String),
    /// The receiver of `stream` takes `bytes` more.
    Credit {
        stream: StreamId,
        bytes: u32,
    },
    Close {
        stream: StreamId,
        outcome: Outcome,
    },
    /// The receiver of `stream` no longer wants it; the sender closes it.
    Cancel(StreamId),
    Offer(Offer),
    Fetch(Fetch),
    /// The sender's drag entered the receiver's side.
    DragEnter(Drag),
    DragMove(Position),
    /// The drag ended over the receiver, which may now fetch its offer.
    DragDrop,
    /// The drag left or was cancelled.
    DragLeave,
    /// From the host: its pointer left the guest's head at this position
    /// with a button held. A guest drag under way answers with a drag offer
    /// and [`Message::DragEnter`]; otherwise nothing follows.
    DragQuery(Position),
    /// From the host: the items shared from now on, replacing the last.
    Share(Vec<Shared>),
    /// From the host: directories whose entries changed on its side.
    Changed(Vec<String>),
    FolderRead(FolderRead),
    FolderWrite(FolderWrite),
    FolderChange {
        id: u32,
        change: FolderChange,
    },
    FolderAnswer {
        id: u32,
        answer: FolderAnswer,
    },
    /// From the agent: the guest's player, or none.
    Media(Option<Player>),
    /// From the host: a command for the guest's player.
    MediaCommand(MediaCommand),
    /// From the host: list the guest's windows from now on, or stop.
    Seamless(bool),
    /// From the agent: the guest's windows, front-most first, or none while
    /// it cannot list them, as on a secure desktop.
    Windows(Option<Vec<Window>>),
    /// From the host: a request for one of the guest's windows.
    WindowControl {
        id: u64,
        control: WindowControl,
    },
    /// From the agent, while the host shows the guest's windows: the
    /// pointer's shape.
    Pointer(PointerShape),
    /// From the agent: where a guest program holds the pointer inside part of
    /// the desktop, or none, sent as it changes and again while it lasts.
    PointerHeld(Option<Hold>),
    /// From the agent while a program holds the pointer, and as it lets go:
    /// where the pointer is, which a host that moved it by motion meanwhile
    /// takes up again.
    PointerPosition(Position),
    /// From the agent, while the host shows the guest's windows: what it can
    /// open, whose icons follow.
    Applications(Vec<Application>),
    /// From the agent: an application's icon, as a PNG.
    ApplicationIcon {
        id: u32,
        png: Vec<u8>,
    },
    /// From the host: opens an application.
    Launch(u32),
    /// From the host: shut the guest down or restart it, as its user would,
    /// so that its programs may still ask to keep their work.
    Power(Power),
    /// From the agent: shut the guest down as [`Message::Power`] does,
    /// change this firmware setting while it is off and start it again. The
    /// host answers with [`Message::Power`] itself.
    FirmwareRestart(FirmwareSetting),
    /// From the agent, for the launcher: the icon of what a listed window
    /// belongs to, as a PNG.
    WindowIcon {
        id: u64,
        png: Vec<u8>,
    },
    /// From the agent while the host shows the guest's windows: the icons
    /// of the notification area in the taskbar's order, sent as they change,
    /// whose images follow.
    TrayIcons(Vec<TrayIcon>),
    /// From the agent: a listed notification-area icon's image, as a PNG.
    TrayImage {
        id: u32,
        png: Vec<u8>,
    },
    /// From the host: a click on a listed notification-area icon, whose
    /// program shows what it opens, such as its menu, at `at`.
    TrayClick {
        id: u32,
        click: TrayClick,
        at: Position,
    },
    /// From the host: close the menu the last secondary click opened, if
    /// it is still open, as a click elsewhere in the guest would.
    TrayDismiss,
    /// From the host: a question the agent answers once.
    Query {
        id: u32,
        query: Query,
    },
    /// From the agent: the answer to the query of that id.
    Answer {
        id: u32,
        answer: Answer,
    },
    /// From the agent after its Hello, and as it changes: the guest's names
    /// on its network.
    Network(Network),
    /// From the host: run a program, which [`Message::Exited`] answers by
    /// `id` once its output has gone.
    Run {
        id: u32,
        run: Run,
    },
    /// From the agent: how the program of that id ended.
    Exited {
        id: u32,
        exit: Exit,
    },
    /// From the host: end the program of that id, which still answers.
    Kill(u32),
    /// From the host: write a file, which [`Message::Filed`] answers by
    /// `id` once it is in place.
    PutFile {
        id: u32,
        put: PutFile,
    },
    /// From the host: read a file, which [`Message::Filed`] answers by `id`
    /// as its bytes start.
    GetFile {
        id: u32,
        get: GetFile,
    },
    /// From the agent: how the file request of that id went.
    Filed {
        id: u32,
        result: FileResult,
    },
}

/// A control frame's payload: a message, or the kind of one this side does
/// not know.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Decoded {
    Message(Message),
    Unknown(u16),
}

fn text(value: &str, limit: usize) -> Result<(), Error> {
    match value.len() <= limit && !value.chars().any(char::is_control) {
        true => Ok(()),
        false => Err(Error::Limit),
    }
}

fn bounded<T>(items: &[T], limit: usize) -> Result<(), Error> {
    match items.len() <= limit {
        true => Ok(()),
        false => Err(Error::Limit),
    }
}

fn windows(windows: &[Window]) -> Result<(), Error> {
    bounded(windows, MAX_WINDOWS)?;
    windows
        .iter()
        .try_for_each(|window| text(&window.title, MAX_REASON))
}

fn tray(icons: &[TrayIcon]) -> Result<(), Error> {
    bounded(icons, MAX_TRAY)?;
    // A tooltip may break its lines, and nothing else of its own.
    let line = |c: char| c.is_control() && c != '\n';
    match icons
        .iter()
        .all(|icon| icon.tip.len() <= MAX_REASON && !icon.tip.contains(line))
    {
        true => Ok(()),
        false => Err(Error::Limit),
    }
}

fn applications(applications: &[Application]) -> Result<(), Error> {
    bounded(applications, MAX_APPLICATIONS)?;
    applications
        .iter()
        .try_for_each(|application| text(&application.name, MAX_TEXT))
}

/// A path in the shared folder, `""` for its top only where `top` allows.
fn folder_path(path: &str, top: bool) -> Result<(), Error> {
    match (path.is_empty() && top) || crate::tree::relative(path) {
        true => Ok(()),
        false => Err(Error::Malformed),
    }
}

/// A guest file's path: not empty, bounded, with no control character.
fn file_path(path: &str) -> Result<(), Error> {
    match path.is_empty() {
        true => Err(Error::Malformed),
        false => text(path, MAX_ARGUMENT),
    }
}

fn transfer(stream: StreamId) -> Result<(), Error> {
    match stream == StreamId::CONTROL {
        true => Err(Error::Malformed),
        false => Ok(()),
    }
}

fn body<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Error> {
    match postcard::take_from_bytes(bytes) {
        Ok((value, [])) => Ok(value),
        _ => Err(Error::Malformed),
    }
}

impl Message {
    fn kind(&self) -> u16 {
        match self {
            Self::Hello(_) => 1,
            Self::Allowed(_) => 2,
            Self::Unsupported(_) => 3,
            Self::ProtocolError(_) => 4,
            Self::Credit { .. } => 5,
            Self::Close { .. } => 6,
            Self::Cancel(_) => 7,
            Self::Offer(_) => 8,
            Self::Fetch(_) => 9,
            Self::DragEnter(_) => 10,
            Self::DragMove(_) => 11,
            Self::DragDrop => 12,
            Self::DragLeave => 13,
            Self::DragQuery(_) => 14,
            Self::Share(_) => 15,
            Self::Changed(_) => 16,
            Self::FolderRead(_) => 17,
            Self::FolderWrite(_) => 18,
            Self::FolderChange { .. } => 19,
            Self::FolderAnswer { .. } => 20,
            Self::Media(_) => 21,
            Self::MediaCommand(_) => 22,
            Self::Seamless(_) => 23,
            Self::Windows(_) => 24,
            Self::WindowControl { .. } => 25,
            Self::Pointer(_) => 26,
            Self::Applications(_) => 27,
            Self::ApplicationIcon { .. } => 28,
            Self::Launch(_) => 29,
            Self::Query { .. } => 30,
            Self::Answer { .. } => 31,
            Self::WindowIcon { .. } => 32,
            Self::PointerHeld(_) => 33,
            Self::PointerPosition(_) => 34,
            Self::Network(_) => 35,
            Self::Run { .. } => 36,
            Self::Exited { .. } => 37,
            Self::Kill(_) => 38,
            Self::PutFile { .. } => 39,
            Self::GetFile { .. } => 40,
            Self::Filed { .. } => 41,
            Self::Power(_) => 42,
            Self::FirmwareRestart(_) => 43,
            Self::TrayIcons(_) => 44,
            Self::TrayImage { .. } => 45,
            Self::TrayClick { .. } => 46,
            Self::TrayDismiss => 47,
        }
    }

    /// Checks the bounds a receiver enforces, so that a sender never sends
    /// what its peer must refuse.
    pub fn validate(&self) -> Result<(), Error> {
        match self {
            Self::Hello(hello) => {
                text(&hello.name, MAX_TEXT)?;
                text(&hello.version, MAX_TEXT)?;
                bounded(&hello.capabilities, MAX_CAPABILITIES)
            }
            Self::Allowed(capabilities) => bounded(capabilities, MAX_CAPABILITIES),
            Self::Unsupported(_) => Ok(()),
            Self::ProtocolError(reason) => text(reason, MAX_REASON),
            Self::Credit { stream, .. } | Self::Close { stream, .. } | Self::Cancel(stream) => {
                transfer(*stream)
            }
            Self::Offer(offer) => {
                bounded(&offer.representations, MAX_REPRESENTATIONS)?;
                offer.representations.iter().try_for_each(|representation| {
                    text(&representation.media_type, MAX_TEXT)?;
                    match representation.media_type.contains('/') {
                        true => Ok(()),
                        false => Err(Error::Malformed),
                    }
                })
            }
            Self::Fetch(fetch) => transfer(fetch.stream),
            Self::DragEnter(_)
            | Self::DragMove(_)
            | Self::DragDrop
            | Self::DragLeave
            | Self::DragQuery(_) => Ok(()),
            Self::Share(items) => {
                bounded(items, MAX_SHARED)?;
                items
                    .iter()
                    .try_for_each(|item| match crate::tree::name(&item.name) {
                        true => Ok(()),
                        false => Err(Error::Malformed),
                    })
            }
            Self::Changed(paths) => {
                bounded(paths, MAX_CHANGED)?;
                paths.iter().try_for_each(|path| folder_path(path, true))
            }
            Self::FolderRead(read) => {
                transfer(read.stream)?;
                folder_path(&read.path, read.range.is_none())
            }
            Self::FolderWrite(write) => {
                transfer(write.stream)?;
                folder_path(&write.path, false)
            }
            Self::FolderChange { change, .. } => match change {
                FolderChange::MakeDirectory(path) | FolderChange::Delete(path) => {
                    folder_path(path, false)
                }
                FolderChange::Rename { from, to } | FolderChange::Replace { from, to } => {
                    folder_path(from, false)?;
                    folder_path(to, false)
                }
            },
            Self::FolderAnswer { answer, .. } => match answer {
                FolderAnswer::Conflict(path) => folder_path(path, false),
                _ => Ok(()),
            },
            Self::Media(player) => player.as_ref().map_or(Ok(()), |player| {
                [&player.title, &player.artist, &player.album]
                    .into_iter()
                    .try_for_each(|text| self::text(text, MAX_REASON))
            }),
            Self::Windows(list) => list.as_deref().map_or(Ok(()), windows),
            Self::PointerHeld(Some(hold)) if hold.frame.width == 0 || hold.frame.height == 0 => {
                Err(Error::Malformed)
            }
            Self::PointerHeld(_) | Self::PointerPosition(_) => Ok(()),
            Self::Applications(list) => applications(list),
            Self::Answer { answer, .. } => match answer {
                Answer::Windows(list) => list.as_deref().map_or(Ok(()), windows),
                Answer::Applications(list) => applications(list),
                Answer::Captured(_) => Ok(()),
            },
            Self::ApplicationIcon { png, .. }
            | Self::WindowIcon { png, .. }
            | Self::TrayImage { png, .. } => bounded(png, MAX_ICON),
            Self::TrayIcons(icons) => tray(icons),
            Self::Run { run, .. } => {
                transfer(run.output)?;
                transfer(run.errors)?;
                if run.output == run.errors || run.program.is_empty() {
                    return Err(Error::Malformed);
                }
                bounded(&run.arguments, MAX_ARGUMENTS)?;
                [&run.program]
                    .into_iter()
                    .chain(&run.arguments)
                    .chain(&run.directory)
                    .try_for_each(|text| bounded(text.as_bytes(), MAX_ARGUMENT))
            }
            Self::Exited { exit, .. } => match exit {
                Exit::Failed(reason) => text(reason, MAX_REASON),
                Exit::Code(_) | Exit::Signal(_) => Ok(()),
            },
            Self::Kill(_) => Ok(()),
            Self::PutFile { put, .. } => {
                transfer(put.stream)?;
                file_path(&put.path)
            }
            Self::GetFile { get, .. } => {
                transfer(get.stream)?;
                file_path(&get.path)
            }
            Self::Filed { result, .. } => match result {
                FileResult::Failed(reason) => text(reason, MAX_REASON),
                FileResult::Done(_) => Ok(()),
            },
            Self::Network(network) => {
                text(&network.host_name, MAX_TEXT)?;
                bounded(&network.addresses, MAX_ADDRESSES)?;
                network
                    .addresses
                    .iter()
                    .try_for_each(|address| text(address, MAX_TEXT))
            }
            Self::MediaCommand(_)
            | Self::Seamless(_)
            | Self::WindowControl { .. }
            | Self::Pointer(_)
            | Self::Launch(_)
            | Self::Power(_)
            | Self::FirmwareRestart(_)
            | Self::TrayClick { .. }
            | Self::TrayDismiss
            | Self::Query { .. } => Ok(()),
        }
    }

    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        self.validate()?;
        let mut payload = Vec::from(self.kind().to_le_bytes());
        let encoded = match self {
            Self::Hello(hello) => postcard::to_extend(hello, payload),
            Self::Allowed(capabilities) => postcard::to_extend(capabilities, payload),
            Self::Unsupported(kind) => postcard::to_extend(kind, payload),
            Self::ProtocolError(reason) => postcard::to_extend(reason, payload),
            Self::Credit { stream, bytes } => postcard::to_extend(&(stream, bytes), payload),
            Self::Close { stream, outcome } => postcard::to_extend(&(stream, outcome), payload),
            Self::Cancel(stream) => postcard::to_extend(stream, payload),
            Self::Offer(offer) => postcard::to_extend(offer, payload),
            Self::Fetch(fetch) => postcard::to_extend(fetch, payload),
            Self::DragEnter(drag) => postcard::to_extend(drag, payload),
            Self::DragMove(position) | Self::DragQuery(position) => {
                postcard::to_extend(position, payload)
            }
            Self::Share(items) => postcard::to_extend(items, payload),
            Self::Changed(paths) => postcard::to_extend(paths, payload),
            Self::FolderRead(read) => postcard::to_extend(read, payload),
            Self::FolderWrite(write) => postcard::to_extend(write, payload),
            Self::FolderChange { id, change } => postcard::to_extend(&(id, change), payload),
            Self::FolderAnswer { id, answer } => postcard::to_extend(&(id, answer), payload),
            Self::Media(player) => postcard::to_extend(player, payload),
            Self::MediaCommand(command) => postcard::to_extend(command, payload),
            Self::Seamless(on) => postcard::to_extend(on, payload),
            Self::Windows(windows) => postcard::to_extend(windows, payload),
            Self::WindowControl { id, control } => postcard::to_extend(&(id, control), payload),
            Self::Pointer(shape) => postcard::to_extend(shape, payload),
            Self::PointerHeld(held) => postcard::to_extend(held, payload),
            Self::PointerPosition(position) => postcard::to_extend(position, payload),
            Self::Applications(applications) => postcard::to_extend(applications, payload),
            Self::ApplicationIcon { id, png } => postcard::to_extend(&(id, png), payload),
            Self::Launch(id) => postcard::to_extend(id, payload),
            Self::Power(power) => postcard::to_extend(power, payload),
            Self::FirmwareRestart(setting) => postcard::to_extend(setting, payload),
            Self::WindowIcon { id, png } => postcard::to_extend(&(id, png), payload),
            Self::TrayIcons(icons) => postcard::to_extend(icons, payload),
            Self::TrayImage { id, png } => postcard::to_extend(&(id, png), payload),
            Self::TrayClick { id, click, at } => postcard::to_extend(&(id, click, at), payload),
            Self::Query { id, query } => postcard::to_extend(&(id, query), payload),
            Self::Answer { id, answer } => postcard::to_extend(&(id, answer), payload),
            Self::Network(network) => postcard::to_extend(network, payload),
            Self::Run { id, run } => postcard::to_extend(&(id, run), payload),
            Self::Exited { id, exit } => postcard::to_extend(&(id, exit), payload),
            Self::Kill(id) => postcard::to_extend(id, payload),
            Self::PutFile { id, put } => postcard::to_extend(&(id, put), payload),
            Self::GetFile { id, get } => postcard::to_extend(&(id, get), payload),
            Self::Filed { id, result } => postcard::to_extend(&(id, result), payload),
            Self::DragDrop | Self::DragLeave | Self::TrayDismiss => Ok(payload),
        };
        payload = encoded.map_err(|_| Error::Malformed)?;
        frame::encode(StreamId::CONTROL, &payload, out)
    }

    /// Decodes a control frame's payload and checks its bounds.
    pub fn decode(payload: &[u8]) -> Result<Decoded, Error> {
        let (kind, rest) = match payload {
            [low, high, rest @ ..] => (u16::from_le_bytes([*low, *high]), rest),
            _ => return Err(Error::Malformed),
        };
        let message = match kind {
            1 => Self::Hello(body(rest)?),
            2 => Self::Allowed(body(rest)?),
            3 => Self::Unsupported(body(rest)?),
            4 => Self::ProtocolError(body(rest)?),
            5 => {
                let (stream, bytes) = body(rest)?;
                Self::Credit { stream, bytes }
            }
            6 => {
                let (stream, outcome) = body(rest)?;
                Self::Close { stream, outcome }
            }
            7 => Self::Cancel(body(rest)?),
            8 => Self::Offer(body(rest)?),
            9 => Self::Fetch(body(rest)?),
            10 => Self::DragEnter(body(rest)?),
            11 => Self::DragMove(body(rest)?),
            12 | 13 | 47 if !rest.is_empty() => return Err(Error::Malformed),
            12 => Self::DragDrop,
            13 => Self::DragLeave,
            14 => Self::DragQuery(body(rest)?),
            15 => Self::Share(body(rest)?),
            16 => Self::Changed(body(rest)?),
            17 => Self::FolderRead(body(rest)?),
            18 => Self::FolderWrite(body(rest)?),
            19 => {
                let (id, change) = body(rest)?;
                Self::FolderChange { id, change }
            }
            20 => {
                let (id, answer) = body(rest)?;
                Self::FolderAnswer { id, answer }
            }
            21 => Self::Media(body(rest)?),
            22 => Self::MediaCommand(body(rest)?),
            23 => Self::Seamless(body(rest)?),
            24 => Self::Windows(body(rest)?),
            25 => {
                let (id, control) = body(rest)?;
                Self::WindowControl { id, control }
            }
            26 => Self::Pointer(body(rest)?),
            33 => Self::PointerHeld(body(rest)?),
            34 => Self::PointerPosition(body(rest)?),
            27 => Self::Applications(body(rest)?),
            28 => {
                let (id, png) = body(rest)?;
                Self::ApplicationIcon { id, png }
            }
            29 => Self::Launch(body(rest)?),
            30 => {
                let (id, query) = body(rest)?;
                Self::Query { id, query }
            }
            31 => {
                let (id, answer) = body(rest)?;
                Self::Answer { id, answer }
            }
            32 => {
                let (id, png) = body(rest)?;
                Self::WindowIcon { id, png }
            }
            35 => Self::Network(body(rest)?),
            36 => {
                let (id, run) = body(rest)?;
                Self::Run { id, run }
            }
            37 => {
                let (id, exit) = body(rest)?;
                Self::Exited { id, exit }
            }
            38 => Self::Kill(body(rest)?),
            39 => {
                let (id, put) = body(rest)?;
                Self::PutFile { id, put }
            }
            40 => {
                let (id, get) = body(rest)?;
                Self::GetFile { id, get }
            }
            41 => {
                let (id, result) = body(rest)?;
                Self::Filed { id, result }
            }
            42 => Self::Power(body(rest)?),
            43 => Self::FirmwareRestart(body(rest)?),
            44 => Self::TrayIcons(body(rest)?),
            45 => {
                let (id, png) = body(rest)?;
                Self::TrayImage { id, png }
            }
            46 => {
                let (id, click, at) = body(rest)?;
                Self::TrayClick { id, click, at }
            }
            47 => Self::TrayDismiss,
            _ => return Ok(Decoded::Unknown(kind)),
        };
        message.validate()?;
        Ok(Decoded::Message(message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_kinds_survive() {
        assert_eq!(
            Message::decode(&[0x34, 0x12, 1, 2]),
            Ok(Decoded::Unknown(0x1234))
        );
    }

    #[test]
    fn bounds_and_leftovers_are_refused() {
        let mut out = Vec::new();
        let long = Message::ProtocolError("x".repeat(MAX_REASON + 1));
        assert_eq!(long.encode(&mut out), Err(Error::Limit));
        assert_eq!(
            Message::Cancel(StreamId::CONTROL).encode(&mut out),
            Err(Error::Malformed)
        );
        let tab = Message::TrayIcons(vec![TrayIcon {
            id: 1,
            tip: "a\tb".into(),
            promoted: false,
        }]);
        assert_eq!(tab.encode(&mut out), Err(Error::Limit));
        // Cancel of stream 1 with a byte left over.
        assert_eq!(Message::decode(&[7, 0, 1, 0]), Err(Error::Malformed));
        assert_eq!(Message::decode(&[7]), Err(Error::Malformed));
    }
}
