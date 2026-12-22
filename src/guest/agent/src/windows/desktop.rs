//! The guest desktop on Windows as the agent sees it: the state the
//! clipboard's window and the drags' window share with the agent, and the
//! fetches they wait on, through the runtime's waits.
use super::{
    Shared, applications, clipboard::Format, drag, media, ole, resolution, seamless, sync, tray,
};
use crate::{Desktop, Drag, runtime::Waits};
use std::{
    collections::VecDeque,
    io::{Cursor, Read},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::Duration,
};
use thufur_guest_protocol::{
    StreamId,
    listing::Listing,
    message::{
        self, Capability, Feature, FolderAnswer, Item, Offer, Outcome, Position, Purpose,
        Shared as Item_,
    },
    transfer::Sink,
};

/// The agent and its desktop, for the windows' procedures.
pub(crate) static AGENT: OnceLock<(Arc<Shared>, Guest)> = OnceLock::new();

/// What the drags' window has to do: start a drag of the host's files,
/// find whether the guest is dragging, or forget both as the channel ends.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DragEvent {
    Enter(message::Drag),
    Query(Position),
    Reset,
}

#[derive(Default)]
pub(crate) struct State {
    /// The clipboard's window, the guest's clipboard formats by index, the
    /// host's offer and the formats rendered from it.
    pub clipboard_window: usize,
    pub guest: Vec<Format>,
    pub host: Option<Offer>,
    pub rendering: Vec<(u32, Format, u16)>,
    pub clipboard: bool,
    /// The drags' window and what it has yet to handle, the host's drag
    /// offer and the guest's with the files behind it.
    pub drag_window: usize,
    pub drag_events: VecDeque<DragEvent>,
    pub drag: bool,
    pub host_drag: Option<u32>,
    pub guest_drag: Option<(u32, Arc<Listing>)>,
    /// The guest player's artwork offer and its bytes.
    pub artwork: Option<(u32, Vec<u8>)>,
}

/// The guest desktop for the agent; clones share one state.
#[derive(Clone, Default)]
pub struct Guest(Arc<(Mutex<State>, Waits)>);

impl Guest {
    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        self.0
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Fetches `item` of the host's offer `offer` into `sink` and waits for
    /// its outcome, asking `go_on` between waits.
    pub(crate) fn fetch(
        &self,
        shared: &Shared,
        offer: u32,
        item: Item,
        sink: Sink,
        go_on: impl FnMut() -> bool,
    ) -> Option<Outcome> {
        self.0.1.fetch(shared, offer, item, sink, go_on)
    }

    /// Opens a stream with `start` and waits for its outcome, asking
    /// `go_on` between waits.
    pub(crate) fn wait(
        &self,
        shared: &Shared,
        start: impl FnOnce(&mut crate::Agent<Guest>) -> Option<StreamId>,
        go_on: impl FnMut() -> bool,
    ) -> Option<Outcome> {
        self.0.1.wait(shared, start, go_on)
    }

    /// Starts fetching `item` into `pipe`, which learns the outcome.
    pub(crate) fn fetch_into_pipe(
        &self,
        shared: &Shared,
        offer: u32,
        item: Item,
        pipe: &Arc<ole::Pipe>,
    ) -> Option<StreamId> {
        self.0.1.fetch_into_pipe(shared, offer, item, pipe)
    }

    /// Opens a stream with `start` whose bytes go to `pipe`.
    pub(crate) fn pipe(
        &self,
        shared: &Shared,
        start: impl FnOnce(&mut crate::Agent<Guest>) -> Option<StreamId>,
        pipe: &Arc<ole::Pipe>,
    ) -> Option<StreamId> {
        self.0.1.pipe(shared, start, pipe)
    }

    pub(crate) fn answer(&self, id: u32, limit: Duration) -> Option<FolderAnswer> {
        self.0.1.answer(id, limit)
    }

    fn post(&self, window: usize, message: u32) {
        super::system::post(window, message);
    }
}

impl Desktop for Guest {
    fn allowed(&mut self, allowed: &[Capability]) {
        let allows = |feature| allowed.iter().any(|c| c.feature == feature);
        let mut state = self.state();
        state.clipboard = allows(Feature::CLIPBOARD);
        state.drag = allows(Feature::DRAG);
        let (clipboard, window) = (state.clipboard, state.clipboard_window);
        state.artwork = None;
        drop(state);
        media::resend();
        // A new epoch starts with seamless mode off.
        seamless::seamless(false);
        resolution::allow(allows(Feature::RESOLUTION));
        if clipboard {
            self.post(window, super::clipboard::ANNOUNCE);
        }
    }

    fn disconnected(&mut self) {
        let mut state = self.state();
        state.host = None;
        state.host_drag = None;
        state.guest_drag = None;
        state.clipboard = false;
        state.drag = false;
        drop(state);
        drag::host_event(Drag::Leave);
        seamless::seamless(false);
        resolution::allow(false);
        self.queue(DragEvent::Reset);
        sync::event(sync::Event::Disconnected);
    }

    fn host_offer(&mut self, offer: &Offer) {
        let mut state = self.state();
        match offer.purpose {
            Purpose::Clipboard => {
                state.host = Some(offer.clone());
                let window = state.clipboard_window;
                drop(state);
                self.post(window, super::clipboard::HOST_OFFER);
            }
            Purpose::Drag => state.host_drag = offer.tree.map(|_| offer.id),
            // The host offers no artwork.
            Purpose::Artwork => {}
        }
    }

    fn open(&mut self, offer: u32, item: Item) -> Option<Box<dyn Read + Send>> {
        match item {
            Item::Representation(_)
                if self.state().artwork.as_ref().is_some_and(|a| a.0 == offer) =>
            {
                let bytes = self.state().artwork.as_ref()?.1.clone();
                Some(Box::new(Cursor::new(bytes)))
            }
            Item::Representation(index) => {
                let format = *self.state().guest.get(usize::from(index))?;
                let data = super::clipboard::read(format)?;
                Some(Box::new(Cursor::new(format.from_clipboard(&data)?)))
            }
            Item::File(index) => {
                let state = self.state();
                let (dragged, listing) = state.guest_drag.as_ref()?;
                (*dragged == offer).then(|| listing.open(index)).flatten()
            }
            Item::Tree => None,
        }
    }

    fn host_drag(&mut self, event: Drag) {
        match event {
            Drag::Enter(drag) => self.queue(DragEvent::Enter(drag)),
            _ => drag::host_event(event),
        }
    }

    fn drag_query(&mut self, position: Position) {
        self.queue(DragEvent::Query(position));
    }

    fn shared(&mut self, items: &[Item_]) {
        sync::event(sync::Event::Share(items.to_vec()));
    }

    fn changed(&mut self, paths: &[String]) {
        sync::event(sync::Event::Changed(paths.to_vec()));
    }

    fn seamless(&mut self, on: bool) {
        seamless::seamless(on);
        if on {
            applications::send();
        }
    }

    fn launch(&mut self, id: u32) {
        applications::launch(id);
    }

    fn query(&mut self, id: u32, query: message::Query) {
        match query {
            message::Query::Applications => applications::query(id),
            _ => seamless::query(id, query),
        }
    }

    fn window_control(&mut self, id: u64, control: message::WindowControl) {
        seamless::control(id, control);
    }

    fn tray_click(&mut self, id: u32, click: message::TrayClick, at: Position) {
        tray::click(id, click, at);
    }

    fn tray_dismiss(&mut self) {
        tray::dismiss();
    }

    fn media_command(&mut self, command: message::MediaCommand) {
        media::command(command);
    }

    fn power(&mut self, power: message::Power) {
        super::power::power(power);
    }

    fn run(&mut self, id: u32, run: message::Run) {
        if let Some((shared, _)) = AGENT.get() {
            crate::runtime::run(Arc::clone(shared), id, run);
        }
    }

    fn kill(&mut self, id: u32) {
        crate::runtime::kill(id);
    }

    fn write_file(&mut self, path: &str) -> Result<thufur_guest_protocol::transfer::Sink, String> {
        crate::runtime::files::create(path)
    }

    fn wrote_file(&mut self, path: &str, complete: bool) -> Result<u64, String> {
        crate::runtime::files::finish(path, complete)
    }

    fn read_file(&mut self, path: &str) -> Result<(Box<dyn Read + Send>, u64), String> {
        crate::runtime::files::open(path)
    }

    fn folder_answer(&mut self, id: u32, answer: FolderAnswer) {
        self.0.1.answered(id, answer);
    }

    fn fetched(&mut self, stream: StreamId, outcome: Outcome) {
        self.0.1.fetched(stream, outcome);
    }
}

impl Guest {
    fn queue(&self, event: DragEvent) {
        let mut state = self.state();
        state.drag_events.push_back(event);
        let window = state.drag_window;
        drop(state);
        self.post(window, drag::EVENTS);
    }
}
