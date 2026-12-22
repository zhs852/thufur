//! Files dragged across the machine's view. A drag from the host becomes the
//! host's drag offer and the guest's drag over its head; a guest drag that
//! leaves the view becomes file promises, whose bytes cross only when the
//! destination asks for them.
use crate::{Event, Shared, files};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use thufur_guest::{
    Drag, folders,
    protocol::{
        MAX_LISTING,
        listing::Listing,
        message::{self, Item, Outcome, Position, Purpose},
        transfer::Bytes,
        tree::{self, Entry, Kind},
    },
};

/// How long a guest drag's listing may take to arrive.
const LISTING: Duration = Duration::from_secs(30);

/// A drag over the machine's view, in the guest head's pixels.
#[derive(Clone, Debug)]
pub enum DragEvent {
    /// Files from the host entered the view.
    Enter {
        paths: Vec<PathBuf>,
        position: Position,
    },
    Move(Position),
    Drop,
    Leave,
    /// The pointer left the view with a button held, perhaps dragging
    /// something of the guest's.
    Query(Position),
}

/// The guest's drag out of the view, once its listing arrived.
pub(crate) struct GuestDrag {
    pub offer: u32,
    pub entries: Option<Arc<Vec<Entry>>>,
    /// Whether it may still leave the view; its files stay fetchable after
    /// it ended, for promises the destination keeps afterwards.
    pub ready: bool,
    /// The fetch of its listing under way, which goes on while this holds
    /// and the drag is current: each entry would otherwise start another.
    pub listing: Option<Arc<AtomicBool>>,
}

impl Drop for GuestDrag {
    fn drop(&mut self) {
        if let Some(listing) = &self.listing {
            listing.store(false, Ordering::Relaxed);
        }
    }
}

/// Runs the host's drags in order: listing what entered can take a while,
/// and what follows waits for it.
pub(crate) fn serve(shared: Weak<Shared>, events: mpsc::Receiver<DragEvent>) {
    for event in events {
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let Some(channel) = shared.channel() else {
            continue;
        };
        let event = match event {
            DragEvent::Enter { paths, position } => {
                let Ok(listing) = Listing::walk(&paths) else {
                    continue;
                };
                let entries = listing.entries.clone();
                let offer =
                    channel.with(|session| session.offer(Purpose::Drag, Vec::new(), Some(entries)));
                let Ok(Some(offer)) = offer else {
                    continue;
                };
                shared.state().drop = Some((offer, Arc::new(listing)));
                Drag::Enter(message::Drag {
                    offer,
                    head: position.head,
                    x: position.x,
                    y: position.y,
                })
            }
            DragEvent::Move(position) => Drag::Move(position),
            DragEvent::Drop => Drag::Drop,
            DragEvent::Leave => Drag::Leave,
            DragEvent::Query(position) => {
                channel.with(|session| session.drag_query(position));
                continue;
            }
        };
        channel.with(|session| session.drag(event));
    }
}

/// The guest's drag entered the host: the view may start dragging it out
/// once its listing arrived, which is fetched once.
pub(crate) fn entered(shared: &Arc<Shared>, offer: u32) {
    let mut state = shared.state();
    let Some(drag) = state.guest_drag.as_mut().filter(|drag| drag.offer == offer) else {
        return;
    };
    if drag.entries.is_some() {
        let ready = !std::mem::replace(&mut drag.ready, true);
        drop(state);
        if ready && let Some(report) = &shared.report {
            report(Event::GuestDrag(Some(token(shared, offer))));
        }
        return;
    }
    if drag.listing.is_some() {
        return;
    }
    let wanted = Arc::new(AtomicBool::new(true));
    drag.listing = Some(Arc::clone(&wanted));
    drop(state);
    let shared = Arc::clone(shared);
    let _ = thread::Builder::new()
        .name("drag listing".into())
        .spawn(move || {
            let listing = Bytes::new(MAX_LISTING);
            let sink = Box::new(listing.clone());
            let deadline = Instant::now() + LISTING;
            let go_on = || Instant::now() < deadline && wanted.load(Ordering::Relaxed);
            let outcome = crate::fetch_into(&shared, offer, Item::Tree, sink, go_on);
            let bytes = listing.take();
            let entries = (outcome == Some(Outcome::Complete))
                .then(|| tree::decode(&bytes).ok())
                .flatten()
                .filter(|entries| entries.iter().all(|e| folders::representable(&e.path)));
            let mut state = shared.state();
            let ours = |drag: &&mut GuestDrag| {
                let listing = drag.listing.as_ref();
                listing.is_some_and(|listing| Arc::ptr_eq(listing, &wanted))
            };
            let Some(drag) = state.guest_drag.as_mut().filter(ours) else {
                return;
            };
            // A failed listing is fetched again on the next entry.
            drag.listing = None;
            let Some(entries) = entries else {
                return;
            };
            drag.entries = Some(Arc::new(entries));
            drag.ready = true;
            drop(state);
            if let Some(report) = &shared.report {
                report(Event::GuestDrag(Some(token(&shared, offer))));
            }
        });
}

fn token(shared: &Shared, offer: u32) -> u64 {
    u64::from(shared.number) << 32 | u64::from(offer)
}

fn tops(entries: &[Entry]) -> Vec<usize> {
    let top = |(index, entry): (usize, &Entry)| (!entry.path.contains('/')).then_some(index);
    entries.iter().enumerate().filter_map(top).collect()
}

/// The guest's drag behind `token`, if it is still the current one.
fn current(token: u64) -> Option<(Arc<Shared>, Arc<Vec<Entry>>)> {
    let shared = crate::session((token >> 32) as u32)?;
    let entries = {
        let state = shared.state();
        let drag = state.guest_drag.as_ref();
        let drag = drag.filter(|drag| drag.offer == token as u32)?;
        Arc::clone(drag.entries.as_ref()?)
    };
    Some((shared, entries))
}

/// The top-level items of the guest's drag behind `token`, by name and
/// whether each is a folder, while it is ready to leave the view. A host's
/// drag source offers each as one item.
pub fn guest_items(token: u64) -> Option<Vec<(String, bool)>> {
    let shared = crate::session((token >> 32) as u32)?;
    if !shared
        .state()
        .guest_drag
        .as_ref()
        .is_some_and(|drag| drag.ready)
    {
        return None;
    }
    let (_, entries) = current(token)?;
    let items = tops(&entries).into_iter().map(|index| {
        let entry = &entries[index];
        (entry.path.clone(), entry.kind == Kind::Directory)
    });
    Some(items.collect())
}

/// Writes the `index`th top-level item of `token`'s drag to `destination`,
/// where the host's drop put it, reporting bytes written and the total to
/// `report`, which answers whether the user cancelled. It works after the
/// drag ended, for destinations that ask later.
pub fn write_guest_item(
    token: u64,
    index: usize,
    destination: &Path,
    report: &dyn Fn(u64, u64) -> bool,
) -> io::Result<()> {
    let (shared, entries) =
        current(token).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let top = *tops(&entries)
        .get(index)
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let prefix = format!("{}/", entries[top].path);
    let total: u64 = entries
        .iter()
        .filter(|entry| entry.path == entries[top].path || entry.path.starts_with(&prefix))
        .map(|entry| entry.size)
        .sum();
    let written = Arc::new(AtomicU64::new(0));
    let offer = token as u32;
    let mut fetch = |file, sink| {
        let tick = || !report(written.load(Ordering::Relaxed), total);
        if !tick() {
            return Outcome::Cancelled;
        }
        crate::fetch_into(&shared, offer, Item::File(file), sink, tick)
            .unwrap_or(Outcome::Cancelled)
    };
    let result = files::receive(&entries, top, destination, &written, &mut fetch);
    report(written.load(Ordering::Relaxed), total);
    result
}
