mod drag;
mod files;
#[cfg(target_os = "macos")]
mod macos;
mod media;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(not(target_os = "macos"))]
mod unintegrated;
#[cfg(not(target_os = "macos"))]
use unintegrated as platform;

pub use drag::{DragEvent, guest_items, write_guest_item};
use std::{
    collections::HashMap,
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use thufur_guest::{
    Agent, Channel, Clip, Clipboard, Desktop, Drag, Fault, GuestTools, Policy, Sink, WeakChannel,
    image::ARTWORK_SIDE,
    protocol::{
        MAX_ARTWORK, MAX_CLIPBOARD, StreamId,
        message::{
            Answer, Application, FirmwareSetting, Hold, Item, MediaCommand, Network, Notification,
            Offer, Outcome, PNG, Player, PointerShape, Position, Purpose, Query, Representation,
            TEXT, TrayClick, TrayIcon, Window, WindowControl,
        },
        transfer::Bytes,
    },
};
#[cfg(not(target_os = "macos"))]
pub use unintegrated::{
    now_playing,
    pasteboard::{HostClipboard, supply as supply_clipboard},
};

const POLL: Duration = Duration::from_millis(250);
const FETCH: Duration = Duration::from_secs(10);
/// How long a query waits for the agent, which takes longer than a capture's
/// first frame may.
const QUERY: Duration = Duration::from_secs(8);
const TICK: Duration = Duration::from_millis(100);
/// How often at most the guest's player reaches Now Playing and the front
/// end, each time on the main thread.
const PACE: Duration = Duration::from_millis(100);

#[derive(Clone, Debug)]
pub enum Event {
    Connected(Agent),
    Disconnected,
    Faulted(Fault),
    GuestOffer(Vec<String>),
    /// Token for [`guest_items`], [`write_guest_item`], and `thufur_desktop_drag_out`; `None`
    /// once the drag ends.
    GuestDrag(Option<u64>),
    /// The guest's windows while seamless mode is on, front-most first, or
    /// none while the guest cannot list them.
    Windows(Option<Vec<Window>>),
    Pointer(PointerShape),
    PointerHeld(Option<Hold>),
    PointerPosition(Position),
    Media(Option<Player>),
    Notification(u32, Option<Notification>),
    /// The artwork of the player reported next, or none.
    Artwork(Option<Vec<u8>>),
    Applications(Vec<Application>),
    ApplicationIcon(u32, Vec<u8>),
    WindowIcon(u64, Vec<u8>),
    Tray(Vec<TrayIcon>),
    TrayImage(u32, Vec<u8>),
    GuestTools(GuestTools),
    Network(Network),
    /// Guest requested a restart with this firmware setting applied once the machine is off.
    FirmwareRestart(FirmwareSetting),
}

pub type Report = Arc<dyn Fn(Event) + Send + Sync>;

#[derive(Default)]
struct State {
    agent: Option<Agent>,
    host: Vec<&'static str>,
    guest: Option<(u32, Vec<&'static str>)>,
    written: i64,
    fetches: HashMap<StreamId, Outcome>,
    drop: Option<(u32, Arc<thufur_guest::protocol::listing::Listing>)>,
    guest_drag: Option<drag::GuestDrag>,
}

struct Shared {
    number: u32,
    state: Mutex<State>,
    done: Condvar,
    report: Option<Report>,
    /// Weak, since the channel holds this through its session's desktop.
    channel: OnceLock<WeakChannel<Pasteboard>>,
    drags: Mutex<Option<mpsc::Sender<DragEvent>>>,
    watch: Mutex<Option<platform::watch::Watch>>,
    media: Mutex<Option<Media>>,
}

struct Media {
    worker: thread::ThreadId,
    wake: mpsc::SyncSender<()>,
    /// Only the latest update matters while artwork is in transit.
    player: Option<Player>,
}

impl Media {
    fn artwork(&self) -> Option<u32> {
        self.player.as_ref()?.artwork
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn channel(&self) -> Option<Channel<Pasteboard>> {
        self.channel.get()?.upgrade()
    }

    fn media(&self) -> MutexGuard<'_, Option<Media>> {
        self.media.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn clear_media(&self) {
        platform::now_playing::update(media::Update::Gone(self.number), media_command);
        if let Some(report) = &self.report {
            report(Event::Artwork(None));
            report(Event::Media(None));
        }
    }
}

fn sessions() -> &'static Mutex<HashMap<u32, Weak<Shared>>> {
    static SESSIONS: OnceLock<Mutex<HashMap<u32, Weak<Shared>>>> = OnceLock::new();
    SESSIONS.get_or_init(Mutex::default)
}

fn session(number: u32) -> Option<Arc<Shared>> {
    let sessions = sessions().lock().unwrap_or_else(|p| p.into_inner());
    sessions.get(&number).and_then(Weak::upgrade)
}

impl Pasteboard {
    fn media(&self, player: Option<Player>) {
        if let Some(media) = self.0.media().as_mut() {
            media.player = player;
            let _ = media.wake.try_send(());
        }
    }

    fn report(&self, event: Event) {
        if let Some(report) = &self.0.report {
            report(event);
        }
    }
}

pub struct Pasteboard(Arc<Shared>);

impl Desktop for Pasteboard {
    fn connected(&mut self, agent: &Agent) {
        self.0.state().agent = Some(agent.clone());
        self.report(Event::Connected(agent.clone()));
    }

    fn disconnected(&mut self) {
        let mut state = self.0.state();
        state.agent = None;
        state.guest = None;
        state.drop = None;
        let dragging = state.guest_drag.take().is_some_and(|drag| drag.ready);
        drop(state);
        if dragging {
            self.report(Event::GuestDrag(None));
        }
        self.media(None);
        self.report(Event::Disconnected);
    }

    fn faulted(&mut self, fault: &Fault) {
        self.report(Event::Faulted(fault.clone()));
    }

    fn guest_notification(&mut self, id: u32, content: Option<Notification>) {
        self.report(Event::Notification(id, content));
    }

    fn guest_media(&mut self, player: Option<&Player>) {
        self.media(player.cloned());
    }

    fn guest_network(&mut self, network: &Network) {
        self.report(Event::Network(network.clone()));
    }

    fn guest_firmware_restart(&mut self, setting: FirmwareSetting) {
        self.report(Event::FirmwareRestart(setting));
    }

    fn guest_windows(&mut self, windows: Option<&[Window]>) {
        self.report(Event::Windows(windows.map(<[Window]>::to_vec)));
    }

    fn guest_pointer(&mut self, shape: PointerShape) {
        self.report(Event::Pointer(shape));
    }

    fn guest_pointer_held(&mut self, held: Option<Hold>) {
        self.report(Event::PointerHeld(held));
    }

    fn guest_pointer_position(&mut self, position: Position) {
        self.report(Event::PointerPosition(position));
    }

    fn guest_applications(&mut self, applications: &[Application]) {
        self.report(Event::Applications(applications.to_vec()));
    }

    fn guest_application_icon(&mut self, id: u32, png: &[u8]) {
        self.report(Event::ApplicationIcon(id, png.to_vec()));
    }

    fn guest_window_icon(&mut self, id: u64, png: &[u8]) {
        self.report(Event::WindowIcon(id, png.to_vec()));
    }

    fn guest_tray(&mut self, icons: &[TrayIcon]) {
        self.report(Event::Tray(icons.to_vec()));
    }

    fn guest_tray_image(&mut self, id: u32, png: &[u8]) {
        self.report(Event::TrayImage(id, png.to_vec()));
    }

    fn guest_tools(&mut self, tools: &GuestTools) {
        self.report(Event::GuestTools(tools.clone()));
    }

    fn guest_offer(&mut self, offer: &Offer) {
        // Artwork is fetched with the player it belongs to.
        if offer.purpose == Purpose::Artwork {
            return;
        }
        if offer.purpose == Purpose::Drag {
            let dragging = offer.tree.map(|_| drag::GuestDrag {
                offer: offer.id,
                entries: None,
                ready: false,
                listing: None,
            });
            let ended = std::mem::replace(&mut self.0.state().guest_drag, dragging);
            if ended.is_some_and(|ended| ended.ready) {
                self.report(Event::GuestDrag(None));
            }
            return;
        }
        let kinds: Vec<&'static str> = offer
            .representations
            .iter()
            .filter_map(|representation| {
                platform::pasteboard::TYPES
                    .iter()
                    .find(|(media, _)| *media == representation.media_type)
                    .map(|(_, kind)| *kind)
            })
            .collect();
        if kinds.is_empty() {
            return;
        }
        let token = u64::from(self.0.number) << 32 | u64::from(offer.id);
        let written = platform::pasteboard::offer(token, &kinds);
        let mut state = self.0.state();
        state.written = written;
        state.guest = Some((offer.id, kinds));
        drop(state);
        if let Some(report) = &self.0.report {
            let types = offer
                .representations
                .iter()
                .map(|r| r.media_type.clone())
                .collect();
            report(Event::GuestOffer(types));
        }
    }

    fn open(&mut self, offer: u32, item: Item) -> Option<Box<dyn Read + Send>> {
        let state = self.0.state();
        match item {
            Item::Representation(index) => {
                let kind = *state.host.get(usize::from(index))?;
                drop(state);
                // The session calls this holding itself, and a read of its own
                // offer would ask it for the bytes from inside AppKit: the
                // session would wait on itself, holding the pasteboard's lock.
                if holds_own(&self.0) {
                    return None;
                }
                Some(Box::new(Cursor::new(read_type(&self.0, kind)?)))
            }
            Item::File(index) => {
                let (dropped, listing) = state.drop.as_ref()?;
                (*dropped == offer).then(|| listing.open(index)).flatten()
            }
            Item::Tree => None,
        }
    }

    fn guest_drag(&mut self, event: Drag) {
        match event {
            Drag::Enter(entered) => drag::entered(&self.0, entered.offer),
            Drag::Leave => {
                let mut state = self.0.state();
                let ended = state.guest_drag.as_mut().filter(|drag| drag.ready);
                let ended = ended.map(|drag| drag.ready = false).is_some();
                drop(state);
                if ended {
                    self.report(Event::GuestDrag(None));
                }
            }
            Drag::Move(_) | Drag::Drop => {}
        }
    }

    fn fetched(&mut self, stream: StreamId, outcome: Outcome) {
        self.0.state().fetches.insert(stream, outcome);
        self.0.done.notify_all();
    }
}

fn offered() -> (Vec<Representation>, Vec<&'static str>) {
    let present = platform::pasteboard::types();
    platform::pasteboard::TYPES
        .iter()
        .filter(|(_, kind)| present.iter().any(|present| present == kind))
        .map(|(media, kind)| {
            let representation = Representation {
                media_type: (*media).into(),
                size: None,
            };
            (representation, *kind)
        })
        .unzip()
}

/// Fetches `kind` for offer `token` from the guest; blocks, so call off the main thread.
pub fn provide(token: u64, kind: &str) -> Option<Vec<u8>> {
    let shared = session((token >> 32) as u32)?;
    fetch(&shared, token as u32, kind)
}

fn fetch(shared: &Shared, offer: u32, kind: &str) -> Option<Vec<u8>> {
    let index = {
        let state = shared.state();
        let (current, kinds) = state.guest.as_ref()?;
        if *current != offer {
            return None;
        }
        kinds.iter().position(|known| *known == kind)? as u16
    };
    fetch_representation(shared, offer, index, MAX_CLIPBOARD)
}

fn fetch_representation(shared: &Shared, offer: u32, index: u16, limit: usize) -> Option<Vec<u8>> {
    let sink = Bytes::new(limit);
    let item = Item::Representation(index);
    let deadline = Instant::now() + FETCH;
    let outcome = fetch_into(shared, offer, item, Box::new(sink.clone()), || {
        Instant::now() < deadline
    });
    (outcome == Some(Outcome::Complete)).then(|| sink.take())
}

/// The pasteboard's `kind`. Another session's guest offer is fetched from
/// that session, not through the pasteboard, which would ask for it from
/// inside AppKit under the lock every session's pasteboard access takes.
fn read_type(own: &Shared, kind: &str) -> Option<Vec<u8>> {
    let count = platform::pasteboard::change_count();
    let holder = sessions()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .values()
        .filter_map(Weak::upgrade)
        .filter(|shared| !std::ptr::eq(&**shared, own))
        .find_map(|shared| {
            let state = shared.state();
            let offer = state.guest.as_ref()?.0;
            let holds = state.written == count;
            drop(state);
            holds.then_some((shared, offer))
        });
    match holder {
        Some((shared, offer)) => fetch(&shared, offer, kind),
        None => platform::pasteboard::read(kind),
    }
}

fn fetch_into(
    shared: &Shared,
    offer: u32,
    item: Item,
    sink: Sink,
    mut go_on: impl FnMut() -> bool,
) -> Option<Outcome> {
    let channel = shared.channel()?;
    // The session's reader reports outcomes holding the session, so the
    // state is taken only after it; an outcome may already be there.
    let stream = channel.with(|session| session.fetch(offer, item, sink))?;
    let mut state = shared.state();
    let outcome = loop {
        if let Some(outcome) = state.fetches.remove(&stream) {
            break Some(outcome);
        }
        if !go_on() {
            break None;
        }
        state = shared
            .done
            .wait_timeout(state, TICK)
            .unwrap_or_else(|p| p.into_inner())
            .0;
    };
    drop(state);
    if outcome.is_none() {
        channel.with(|session| session.cancel(stream));
    }
    outcome
}

pub struct Tools {
    shared: Arc<Shared>,
    channel: Channel<Pasteboard>,
    /// Dropping this ends the pasteboard thread.
    announce: mpsc::Sender<()>,
}

impl Tools {
    pub fn start(socket: &Path, policy: Policy, report: Option<Report>) -> io::Result<Self> {
        static NUMBER: AtomicU32 = AtomicU32::new(1);
        let shared = Arc::new(Shared {
            number: NUMBER.fetch_add(1, Ordering::Relaxed),
            state: Mutex::default(),
            done: Condvar::new(),
            report,
            channel: OnceLock::new(),
            drags: Mutex::default(),
            watch: Mutex::default(),
            media: Mutex::default(),
        });
        let channel = Channel::listen(socket, Pasteboard(Arc::clone(&shared)), policy)?;
        let _ = shared.channel.set(channel.downgrade());
        sessions()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(shared.number, Arc::downgrade(&shared));
        let (drags, events) = mpsc::channel();
        *shared.drags.lock().unwrap_or_else(|p| p.into_inner()) = Some(drags);
        let served = Arc::downgrade(&shared);
        thread::Builder::new()
            .name("drags".into())
            .spawn(move || drag::serve(served, events))?;
        let (announce, announcing) = mpsc::channel();
        let watched = Arc::downgrade(&shared);
        thread::Builder::new()
            .name("pasteboard".into())
            .spawn(move || watch(&watched, &announcing))?;
        Ok(Self {
            shared,
            channel,
            announce,
        })
    }

    fn channel(&self) -> &Channel<Pasteboard> {
        &self.channel
    }

    /// Dispatches pasteboard announcement to the pasteboard thread on focus, since reading it
    /// may block on another guest.
    pub fn focus(&self, focused: bool) {
        self.channel().with(|session| session.set_focus(focused));
        if focused {
            let _ = self.announce.send(());
        }
    }

    pub fn serve_vmport(&self, socket: &Path) -> io::Result<()> {
        self.channel().serve_vmport(socket)
    }

    pub fn serve_files(&self, socket: &Path) -> io::Result<()> {
        self.channel().serve_files(socket)
    }

    pub fn guest_tools(&self) -> GuestTools {
        self.channel().with(|session| session.guest_tools())
    }

    pub fn guest_power(&self, restart: bool) -> bool {
        self.channel().with(|session| session.guest_power(restart))
    }

    pub fn guest_topology(&self, heads: &[(u32, u32)]) -> bool {
        self.channel().with(|session| session.guest_topology(heads))
    }

    pub fn policy(&self) -> Policy {
        self.channel().with(|session| session.policy())
    }

    pub fn set_policy(&self, policy: Policy) {
        self.channel().with(|session| session.set_policy(policy));
    }

    pub fn share(&self, items: Vec<thufur_guest::folders::Item>) {
        let mut watch = self.shared.watch.lock().unwrap_or_else(|p| p.into_inner());
        *watch = None;
        let roots: Vec<(String, PathBuf)> = items
            .iter()
            .filter_map(|item| Some((item.name.clone(), item.path.canonicalize().ok()?)))
            .collect();
        let shared = Arc::downgrade(&self.shared);
        let report = Box::new(move |paths: Vec<PathBuf>| {
            let Some(shared) = shared.upgrade() else {
                return;
            };
            let mut changed: Vec<String> = paths
                .iter()
                .filter_map(|path| relative(&roots, path))
                .collect();
            changed.sort();
            changed.dedup();
            if let (Some(channel), false) = (shared.channel(), changed.is_empty()) {
                channel.with(|session| session.changed(changed));
            }
        });
        let paths: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
        *watch = match paths.is_empty() {
            true => None,
            false => platform::watch::Watch::start(&paths, report),
        };
        let server = (!items.is_empty()).then(|| thufur_guest::folders::Server::new(items));
        self.channel().with(|session| session.share(server));
    }

    pub fn set_media(&self, on: bool) {
        let mut media = self.shared.media();
        match (on, media.is_some()) {
            (true, false) => {
                let (wake, wakes) = mpsc::sync_channel(1);
                let shared = Arc::downgrade(&self.shared);
                if let Ok(worker) = thread::Builder::new()
                    .name("media".into())
                    .spawn(move || media_players(&shared, &wakes))
                {
                    *media = Some(Media {
                        worker: worker.thread().id(),
                        wake,
                        player: None,
                    });
                }
            }
            (false, true) => {
                *media = None;
                self.shared.clear_media();
            }
            _ => {}
        }
    }

    pub fn media_command(&self, command: MediaCommand) {
        self.channel()
            .with(|session| session.media_command(command));
    }

    pub fn set_seamless(&self, on: bool) {
        self.channel().with(|session| session.seamless(on));
    }

    pub fn launch(&self, id: u32) {
        self.channel().with(|session| session.launch(id));
    }

    pub fn tray_click(&self, id: u32, click: TrayClick, at: Position) {
        self.channel()
            .with(|session| session.tray_click(id, click, at));
    }

    pub fn tray_dismiss(&self) {
        self.channel().with(|session| session.tray_dismiss());
    }

    pub fn window_control(&self, id: u64, control: WindowControl) {
        self.channel()
            .with(|session| session.window_control(id, control));
    }

    pub fn drag(&self, event: DragEvent) {
        let drags = self.shared.drags.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(drags) = drags.as_ref() {
            let _ = drags.send(event);
        }
    }

    pub fn query(&self, query: Query) -> Result<Answer, String> {
        self.channel().query(query, QUERY)
    }

    pub fn run(
        &self,
        program: &str,
        arguments: &[String],
        directory: Option<&str>,
        limit: Duration,
    ) -> Result<thufur_guest::Ran, String> {
        self.channel().run(program, arguments, directory, limit)
    }

    pub fn put_file(
        &self,
        path: &str,
        source: Box<dyn Read + Send>,
        size: u64,
        limit: Duration,
    ) -> Result<u64, String> {
        self.channel().put_file(path, source, size, limit)
    }

    pub fn get_file(&self, path: &str, sink: Sink, limit: Duration) -> Result<u64, String> {
        self.channel().get_file(path, sink, limit)
    }

    /// Leaves the host's pasteboard alone.
    pub fn write_clipboard(&self, text: &str) -> Result<(), String> {
        let written = self.channel().with(|session| session.write_clipboard(text));
        written.map_err(Into::into)
    }

    pub fn read_clipboard(&self) -> Result<Clipboard, String> {
        self.channel().read_clipboard(FETCH)
    }

    pub fn agent(&self) -> Option<Agent> {
        self.shared.state().agent.clone()
    }
}

impl Drop for Tools {
    fn drop(&mut self) {
        self.set_media(false);
        self.shared
            .drags
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        sessions()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.shared.number);
    }
}

fn media_players(shared: &Weak<Shared>, wakes: &mpsc::Receiver<()>) {
    use media::Update;
    use platform::now_playing::update;
    let mut shown = None;
    let mut artwork = None;
    let mut next = Instant::now();
    let worker = thread::current().id();
    for () in wakes {
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            thread::sleep(wait);
        }
        next = Instant::now() + PACE;
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let mut active = shared.media();
        let Some(media) = active.as_ref().filter(|m| m.worker == worker) else {
            return;
        };
        let offer = media.artwork();
        if offer != shown {
            drop(active);
            let image = offer
                .and_then(|id| fetch_representation(&shared, id, 0, MAX_ARTWORK))
                .filter(|image| thufur_guest::image::fits(image, ARTWORK_SIDE));
            let data = image.as_deref().map(Arc::from);
            // A pause can retire this worker while the artwork is in transit.
            active = shared.media();
            let Some(media) = active.as_ref().filter(|m| m.worker == worker) else {
                return;
            };
            if media.artwork() != offer {
                continue;
            }
            shown = offer;
            artwork = data;
            if media.player.is_some()
                && let Some(report) = &shared.report
            {
                report(Event::Artwork(image));
            }
        }
        // The latest player includes any update that woke us during the wait.
        let _ = wakes.try_recv();
        let Some(player) = active.as_mut().and_then(|m| m.player.take()) else {
            shared.clear_media();
            continue;
        };
        if let Some(report) = &shared.report {
            report(Event::Media(Some(player.clone())));
        }
        update(
            Update::Player(shared.number, player, artwork.clone()),
            media_command,
        );
    }
}

fn media_command(number: u32, command: MediaCommand) {
    if let Some(channel) = session(number).as_ref().and_then(|shared| shared.channel()) {
        channel.with(|session| session.media_command(command));
    }
}

fn relative(roots: &[(String, PathBuf)], path: &Path) -> Option<String> {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    roots.iter().find_map(|(name, root)| {
        // FSEvents reports a shared file's change as its folder's.
        if root.is_file() && root.parent() == Some(path.as_path()) {
            return Some(String::new());
        }
        let rest = path.strip_prefix(root).ok()?;
        let mut relative = name.clone();
        for component in rest.components() {
            relative.push('/');
            relative.push_str(component.as_os_str().to_str()?);
        }
        Some(relative)
    })
}

/// Reads pasteboard content outside the session lock for VMware copy-paste, since reading a
/// guest offer calls back into the session.
fn announce(shared: &Shared) {
    // The guest already holds what it offered, which only it can serve.
    if holds_own(shared) {
        return;
    }
    let (representations, kinds) = offered();
    if representations.is_empty() {
        return;
    }
    shared.state().host = kinds;
    let Some(channel) = shared.channel() else {
        return;
    };
    let copy_paste = channel.with(|session| {
        let _ = session.announce(representations);
        session.copy_paste_to_guest()
    });
    if copy_paste && shared.state().written != platform::pasteboard::change_count() {
        let read = |media: &str| {
            let (_, kind) = platform::pasteboard::TYPES
                .iter()
                .find(|(known, _)| *known == media)?;
            read_type(shared, kind)
        };
        let clip = Clip {
            text: read(TEXT).and_then(|bytes| String::from_utf8(bytes).ok()),
            png: read(PNG),
        };
        channel.with(|session| session.push_clipboard(&clip));
    }
}

/// Takes the pasteboard lock after releasing `state`, because a pasteboard provider called under
/// it acquires `state`.
fn holds_own(shared: &Shared) -> bool {
    let written = {
        let state = shared.state();
        state.guest.as_ref().map(|_| state.written)
    };
    written == Some(platform::pasteboard::change_count())
}

fn watch(shared: &Weak<Shared>, focused: &mpsc::Receiver<()>) {
    let mut seen = platform::pasteboard::change_count();
    loop {
        let asked = match focused.recv_timeout(POLL) {
            Ok(()) => true,
            Err(mpsc::RecvTimeoutError::Timeout) => false,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        let count = platform::pasteboard::change_count();
        if count == seen && !asked {
            continue;
        }
        seen = count;
        let Some(shared) = shared.upgrade() else {
            return;
        };
        if asked || shared.state().written != count {
            announce(&shared);
        }
    }
}
