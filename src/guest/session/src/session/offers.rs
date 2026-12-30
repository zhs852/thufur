use super::{Clipboard, ClipboardFetch, ClipboardRead, MAX_READ, RPC_OFFERS, Session, send};
use crate::{
    Desktop, Drag, Sink,
    vmport::{self, Clip},
};
use std::sync::mpsc;
use thufur_guest_protocol::{
    Error, MAX_CLIPBOARD, MAX_STREAMS, StreamId,
    message::{
        Feature, Fetch, Item, Message, Offer, Outcome, PNG, Position, Purpose, Representation, TEXT,
    },
    transfer::Bytes,
    tree::Entry,
};
impl<D: Desktop> Session<D> {
    /// Whether the host's clipboard goes to the guest through VMware's copy
    /// and paste now, which the front end then reads and pushes.
    pub fn copy_paste_to_guest(&self) -> bool {
        self.focused && self.copy_paste() && self.policy.clipboard_to_guest
    }

    pub fn push_clipboard(&mut self, clip: &Clip) {
        if self.copy_paste_to_guest() && !clip.is_empty() {
            self.rpc.push_clipboard(clip);
        }
    }

    /// VMware's copy and paste carries the clipboard only while no agent of
    /// Thufur Tools carries it, which takes it first; an agent on a desktop
    /// without clipboard access leaves it to VMware's.
    pub(super) fn copy_paste(&self) -> bool {
        !self.allows(Feature::CLIPBOARD) && self.rpc.copy_paste()
    }

    pub(super) fn rpc_events(&mut self) {
        for event in self.rpc.take_events() {
            match event {
                vmport::Event::Tools(tools) => self.desktop.guest_tools(&tools),
                vmport::Event::Clipboard(clip, changed) => self.rpc_clipboard(clip, changed),
            }
        }
    }

    fn rpc_clipboard(&mut self, clip: Clip, changed: bool) {
        let crosses = self.copy_paste() && self.policy.clipboard_to_host;
        if changed && crosses && !clip.is_empty() {
            let representations = [
                (TEXT, clip.text.as_ref().map(String::len)),
                (PNG, clip.png.as_ref().map(Vec::len)),
            ]
            .into_iter()
            .filter_map(|(media_type, size)| {
                Some(Representation {
                    media_type: media_type.into(),
                    size: Some(size? as u64),
                })
            })
            .collect();
            let previous = self
                .rpc_offer
                .as_ref()
                .map_or(0, |(id, _)| id & !RPC_OFFERS);
            let id = RPC_OFFERS | (previous + 1) & !RPC_OFFERS;
            self.rpc_offer = Some((id, clip));
            let offer = Offer {
                id,
                purpose: Purpose::Clipboard,
                representations,
                tree: None,
            };
            self.desktop.guest_offer(&offer);
        } else if changed {
            // What the guest holds now is not what the host offers.
            self.rpc_offer = None;
        }
        let held = self.rpc_offer.as_ref().and_then(|(_, clip)| {
            let text = clip.text.clone().map(Clipboard::Text);
            text.or_else(|| clip.png.clone().map(Clipboard::Png))
        });
        for waiter in self.rpc_reads.drain(..) {
            let _ = waiter.send(held.clone().filter(|_| crosses));
        }
    }

    fn fetch_rpc(&mut self, offer: u32, item: Item, mut sink: Sink) -> Option<StreamId> {
        let (_, clip) = self.rpc_offer.as_ref().filter(|(id, _)| *id == offer)?;
        let bytes = match item {
            Item::Representation(0) => clip
                .text
                .as_ref()
                .map(String::as_bytes)
                .or(clip.png.as_deref()),
            Item::Representation(1) => clip.png.as_deref().filter(|_| clip.text.is_some()),
            _ => None,
        };
        // Not open_stream(): `bytes` borrows the offer.
        let stream = StreamId(self.next_stream);
        self.next_stream = self.next_stream.wrapping_add(2);
        let outcome = match bytes.map(|bytes| sink.write_all(bytes)) {
            Some(Ok(())) => Outcome::Complete,
            Some(Err(_)) => Outcome::Failed,
            None => Outcome::Unavailable,
        };
        self.ended(stream, outcome);
        Some(stream)
    }

    pub fn announce(&mut self, representations: Vec<Representation>) -> Result<Option<u32>, Error> {
        self.offer(Purpose::Clipboard, representations, None)
    }

    /// Clipboard requires focus; drag requires drag policy. Replaces any previous host offer for `purpose`.
    pub fn offer(
        &mut self,
        purpose: Purpose,
        representations: Vec<Representation>,
        files: Option<Vec<Entry>>,
    ) -> Result<Option<u32>, Error> {
        if !self.crosses_to_guest(purpose) {
            return Ok(None);
        }
        self.offer_held(purpose, representations, files, None)
            .map(Some)
    }

    /// Puts `text` on the guest's clipboard for an outside client, which an
    /// agent driving the machine is: it takes the policy's consent but not
    /// focus, and leaves the host's clipboard alone.
    pub fn write_clipboard(&mut self, text: &str) -> Result<(), &'static str> {
        if self.copy_paste() {
            if !self.policy.clipboard_to_guest {
                return Err("This machine's settings keep the clipboard from reaching the guest.");
            }
            let clip = Clip {
                text: Some(text.into()),
                png: None,
            };
            self.rpc.push_clipboard(&clip);
            return Ok(());
        }
        if !self.allows(Feature::CLIPBOARD) {
            return Err("No agent in the guest takes the clipboard.");
        }
        if !self.policy.clipboard_to_guest {
            return Err("This machine's settings keep the clipboard from reaching the guest.");
        }
        if text.len() > MAX_CLIPBOARD {
            return Err("The text is larger than the clipboard takes.");
        }
        let representation = Representation {
            media_type: TEXT.into(),
            size: Some(text.len() as u64),
        };
        self.offer_held(
            Purpose::Clipboard,
            vec![representation],
            None,
            Some(text.as_bytes().to_vec()),
        )
        .map(drop)
        .map_err(|_| "The text cannot be offered.")
    }

    /// Reads the guest's clipboard for an outside client: its text, or else
    /// its image. It takes the policy's consent but not focus. What the host
    /// itself offered and the guest now holds is not the guest's to give.
    pub fn read_clipboard(&mut self) -> Result<ClipboardRead, &'static str> {
        if self.copy_paste() {
            if !self.policy.clipboard_to_host {
                return Err("This machine's settings keep the guest's clipboard from leaving it.");
            }
            let (sender, receiver) = mpsc::channel();
            self.rpc_reads.push(sender);
            self.rpc.request_clipboard();
            return Ok(ClipboardRead::Requested(receiver));
        }
        if !self.allows(Feature::CLIPBOARD) {
            return Err("No agent in the guest takes the clipboard.");
        }
        if !self.policy.clipboard_to_host {
            return Err("This machine's settings keep the guest's clipboard from leaving it.");
        }
        let Some((offer, types)) = &self.guest_clipboard else {
            let written = self
                .host_offers
                .extra(Purpose::Clipboard)
                .and_then(Option::as_ref);
            return match written {
                Some(text) => Ok(ClipboardRead::Held(Clipboard::Text(
                    String::from_utf8_lossy(text).into_owned(),
                ))),
                None => Err("The guest's clipboard holds nothing of its own."),
            };
        };
        let position = |media: &str| types.iter().position(|known| known == media);
        let (index, image) = match (position(TEXT), position(PNG)) {
            (Some(text), _) => (text, false),
            (None, Some(png)) => (png, true),
            (None, None) => return Err("The guest's clipboard holds no text or image."),
        };
        let offer = *offer;
        let bytes = Bytes::new(MAX_READ);
        let sink = Box::new(bytes.clone());
        let item = Item::Representation(index as u16);
        let stream = self
            .start_fetch(offer, item, sink)
            .ok_or("Too many fetches are under way.")?;
        let (sender, done) = mpsc::channel();
        self.reads.push((stream, sender));
        Ok(ClipboardRead::Fetching(ClipboardFetch {
            stream,
            done,
            bytes,
            image,
        }))
    }

    fn offer_held(
        &mut self,
        purpose: Purpose,
        representations: Vec<Representation>,
        files: Option<Vec<Entry>>,
        written: Option<Vec<u8>>,
    ) -> Result<u32, Error> {
        let id =
            self.host_offers
                .offer(purpose, representations, files, written, &mut self.output)?;
        // The guest's clipboard now holds this, and its agent offers nothing
        // of its own until the guest copies again.
        if purpose == Purpose::Clipboard {
            self.guest_clipboard = None;
        }
        Ok(id)
    }

    pub(super) fn serves(&self, purpose: Purpose, written: bool) -> bool {
        if written {
            self.allows(Feature::CLIPBOARD) && self.policy.clipboard_to_guest
        } else {
            self.crosses_to_guest(purpose)
        }
    }

    fn crosses_to_guest(&self, purpose: Purpose) -> bool {
        match purpose {
            Purpose::Clipboard => {
                self.allows(Feature::CLIPBOARD) && self.policy.clipboard_to_guest && self.focused
            }
            Purpose::Drag => self.allows(Feature::DRAG),
            Purpose::Artwork => false,
        }
    }

    pub(super) fn crosses_to_host(&self, purpose: Purpose) -> bool {
        match purpose {
            Purpose::Clipboard => {
                self.allows(Feature::CLIPBOARD) && self.policy.clipboard_to_host && self.focused
            }
            Purpose::Drag => self.allows(Feature::DRAG),
            Purpose::Artwork => self.allows(Feature::MEDIA),
        }
    }

    pub fn drag(&mut self, event: Drag) {
        let current = |offer| self.host_offers.is_current(Purpose::Drag, offer);
        let message = match event {
            Drag::Enter(drag) if current(drag.offer) => Message::DragEnter(drag),
            Drag::Move(position) => Message::DragMove(position),
            Drag::Drop => Message::DragDrop,
            Drag::Leave => Message::DragLeave,
            Drag::Enter(_) => return,
        };
        if self.allows(Feature::DRAG) {
            send(message, &mut self.output);
        }
    }

    pub fn drag_query(&mut self, position: Position) {
        if self.allows(Feature::DRAG) {
            send(Message::DragQuery(position), &mut self.output);
        }
    }

    /// Fetches `item` of the guest's current offer `offer` into `sink`;
    /// [`Desktop::fetched`] reports the stream's end.
    pub fn fetch(&mut self, offer: u32, item: Item, sink: Sink) -> Option<StreamId> {
        if offer & RPC_OFFERS != 0 {
            return self.fetch_rpc(offer, item, sink);
        }
        let current = self
            .guest_offers
            .iter()
            .any(|(purpose, id)| *id == offer && self.crosses_to_host(*purpose));
        if !current {
            return None;
        }
        self.start_fetch(offer, item, sink)
    }

    fn start_fetch(&mut self, offer: u32, item: Item, sink: Sink) -> Option<StreamId> {
        if self.transfers.incoming() >= MAX_STREAMS {
            return None;
        }
        let stream = self.open_stream();
        self.transfers.receive_into(stream, sink);
        send(
            Message::Fetch(Fetch {
                stream,
                offer,
                item,
            }),
            &mut self.output,
        );
        Some(stream)
    }

    pub(super) fn ended(&mut self, stream: StreamId, outcome: Outcome) {
        let run = self
            .runs
            .iter_mut()
            .find_map(|running| running.streams.iter_mut().find(|(id, ..)| *id == stream));
        if let Some((_, _, ended)) = run {
            *ended = Some(outcome);
            self.finish_runs();
            return;
        }
        if let Some(getting) = self
            .gets
            .iter_mut()
            .find(|getting| getting.stream == stream)
        {
            getting.outcome = Some(outcome);
            self.finish_gets();
            return;
        }
        match self.reads.iter().position(|(read, _)| *read == stream) {
            Some(place) => {
                let _ = self.reads.swap_remove(place).1.send(outcome);
            }
            None => self.desktop.fetched(stream, outcome),
        }
    }

    /// Gives up a fetch; its stream still reports `Cancelled` when it closes.
    pub fn cancel(&mut self, stream: StreamId) {
        self.transfers
            .abandon(stream, Outcome::Cancelled, &mut self.output);
    }
}
