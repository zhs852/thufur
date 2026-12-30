use crate::{
    Error,
    message::{Item, Message, Offer, Purpose, Representation},
    tree::{self, Entry, Kind},
};

pub struct Offers<T = ()> {
    next: u32,
    held: Vec<(Purpose, Held<T>)>,
}

struct Held<T> {
    id: u32,
    representations: usize,
    listing: Option<(Vec<u8>, Vec<Kind>)>,
    extra: T,
}

pub enum Source<'a, T> {
    Representation(&'a T),
    Listing(&'a [u8]),
    File,
}

impl<T> Default for Offers<T> {
    fn default() -> Self {
        Self {
            next: 1,
            held: Vec::new(),
        }
    }
}

impl<T> Offers<T> {
    /// Encodes an offer for `purpose` into `output`, replacing any previous offer of that purpose.
    pub fn offer(
        &mut self,
        purpose: Purpose,
        representations: Vec<Representation>,
        files: Option<Vec<Entry>>,
        extra: T,
        output: &mut Vec<u8>,
    ) -> Result<u32, Error> {
        let listing = match &files {
            Some(entries) => Some((
                tree::encode(entries)?,
                entries.iter().map(|entry| entry.kind).collect(),
            )),
            None => None,
        };
        let id = self.next;
        let count = representations.len();
        Message::Offer(Offer {
            id,
            purpose,
            representations,
            tree: files.as_deref().map(tree::summary),
        })
        .encode(output)?;
        self.next = self.next.wrapping_add(1);
        self.held.retain(|(held, _)| *held != purpose);
        self.held.push((
            purpose,
            Held {
                id,
                representations: count,
                listing,
                extra,
            },
        ));
        Ok(id)
    }

    pub fn is_current(&self, purpose: Purpose, id: u32) -> bool {
        self.held
            .iter()
            .any(|(held, offer)| *held == purpose && offer.id == id)
    }

    pub fn extra(&self, purpose: Purpose) -> Option<&T> {
        self.held
            .iter()
            .find_map(|(held, offer)| (*held == purpose).then_some(&offer.extra))
    }

    pub fn retain(&mut self, mut keeps: impl FnMut(Purpose) -> bool) {
        self.held.retain(|(purpose, _)| keeps(*purpose));
    }

    pub fn clear(&mut self) {
        self.held.clear();
    }

    pub fn source(
        &self,
        id: u32,
        item: Item,
        serves: impl Fn(Purpose, &T) -> bool,
    ) -> Option<Source<'_, T>> {
        let (_, held) = self
            .held
            .iter()
            .find(|(purpose, held)| held.id == id && serves(*purpose, &held.extra))?;
        match item {
            Item::Representation(index) if usize::from(index) < held.representations => {
                Some(Source::Representation(&held.extra))
            }
            Item::Representation(_) => None,
            Item::Tree => held
                .listing
                .as_ref()
                .map(|(listing, _)| Source::Listing(listing)),
            Item::File(index) => match &held.listing {
                Some((_, kinds)) if kinds.get(index as usize) == Some(&Kind::File) => {
                    Some(Source::File)
                }
                _ => None,
            },
        }
    }
}
