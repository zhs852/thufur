use super::{Shared, clipboard, media, notifications};
use crate::{Desktop, runtime::Waits};
use std::{
    io::{Cursor, Read},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};
use thufur_guest_protocol::{
    StreamId,
    message::{self, Capability, Feature, Item, MediaCommand, Offer, Outcome, Purpose},
};

pub(crate) static AGENT: OnceLock<(Arc<Shared>, Guest)> = OnceLock::new();

#[derive(Default)]
pub(crate) struct State {
    pub clipboard: bool,
    notifications: Option<zbus::blocking::Connection>,
    pub host: Option<Offer>,
    pub artwork: Option<(u32, Vec<u8>)>,
}

#[derive(Clone, Default)]
pub struct Guest(Arc<(Mutex<State>, Waits)>);

impl Guest {
    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        self.0
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn waits(&self) -> &Waits {
        &self.0.1
    }
}

impl Desktop for Guest {
    fn allowed(&mut self, allowed: &[Capability]) {
        let allows = |feature| allowed.iter().any(|c| c.feature == feature);
        let clipboard = allows(Feature::CLIPBOARD);
        let mut state = self.state();
        state.clipboard = clipboard;
        state.artwork = None;
        notifications::set(&mut state.notifications, allows(Feature::NOTIFICATIONS));
        drop(state);
        media::resend();
        if clipboard {
            clipboard::send(clipboard::Command::Announce);
        }
    }

    fn disconnected(&mut self) {
        let mut state = self.state();
        state.host = None;
        state.clipboard = false;
        notifications::set(&mut state.notifications, false);
    }

    fn host_offer(&mut self, offer: &Offer) {
        if offer.purpose == Purpose::Clipboard {
            self.state().host = Some(offer.clone());
            clipboard::send(clipboard::Command::Take(offer.clone()));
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
            Item::Representation(index) => Some(Box::new(Cursor::new(clipboard::read_selection(
                usize::from(index),
            )?))),
            Item::File(_) | Item::Tree => None,
        }
    }

    fn media_command(&mut self, command: MediaCommand) {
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

    fn fetched(&mut self, stream: StreamId, outcome: Outcome) {
        self.waits().fetched(stream, outcome);
    }
}
