use crate::{Channels, guest::Notification};
use serde::Serialize;
use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Serialize)]
pub struct GuestNotification {
    pub machine: Uuid,
    pub title: String,
    pub body: String,
}

pub(crate) type Pending = BTreeMap<String, Option<GuestNotification>>;

pub(crate) struct Forwarder {
    machine: Uuid,
    active: VecDeque<(u32, String, Notification)>,
    recent: VecDeque<Instant>,
    channels: Channels,
}

impl Forwarder {
    pub fn new(machine: Uuid, channels: &Channels) -> Self {
        Self {
            machine,
            active: VecDeque::new(),
            recent: VecDeque::new(),
            channels: channels.clone(),
        }
    }

    pub fn change(&mut self, id: u32, content: Option<Notification>) {
        let index = self.active.iter().position(|(key, ..)| *key == id);
        let mut pending = self.channels.notifications.lock().unwrap();
        let (tag, change) = if let Some(note) = content {
            if index.is_some_and(|i| self.active[i].2 == note)
                || (index.is_none() && pending.len() >= 256)
            {
                return;
            }
            let now = Instant::now();
            self.recent
                .retain(|at| now.duration_since(*at) < Duration::from_secs(10));
            if self.recent.len() >= 6 {
                return;
            }
            self.recent.push_back(now);
            let tag = if let Some(i) = index {
                self.active.remove(i).unwrap().1
            } else {
                if self.active.len() == 64 {
                    let (_, oldest, _) = self.active.pop_front().unwrap();
                    pending.insert(oldest, None);
                }
                // Tags must fit 16 characters and stay unique across VMs and reconnects.
                format!("g{}", &Uuid::new_v4().simple().to_string()[..15])
            };
            let item = GuestNotification {
                machine: self.machine,
                title: note.title.clone(),
                body: note.body.clone(),
            };
            self.active.push_back((id, tag.clone(), note));
            (tag, Some(item))
        } else if let Some((_, tag, _)) = index.and_then(|i| self.active.remove(i)) {
            (tag, None)
        } else {
            return;
        };
        pending.insert(tag, change);
        drop(pending);
        self.channels.state.notify();
    }

    pub fn clear(&mut self) {
        if !self.active.is_empty() {
            self.channels
                .notifications
                .lock()
                .unwrap()
                .extend(self.active.drain(..).map(|(_, tag, _)| (tag, None)));
            self.channels.state.notify();
        }
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_updates_and_withdraws_across_reconnects() {
        let channels = Channels::default();
        let machine = Uuid::new_v4();
        let mut forward = Forwarder::new(machine, &channels);
        let take = || std::mem::take(&mut *channels.notifications.lock().unwrap());
        let mut note = Notification::new("Message", "").unwrap();
        forward.change(1, Some(note.clone()));
        let (tag, first) = take().pop_first().unwrap();
        let first = first.unwrap();
        assert_eq!(first.machine, machine);
        assert_eq!(first.title, note.title);
        assert_eq!(first.body, note.body);
        forward.change(1, Some(note.clone()));
        assert!(take().is_empty());
        note.body = "Updated".into();
        forward.change(1, Some(note.clone()));
        assert_eq!(take()[&tag].as_ref().unwrap().body, "Updated");
        forward.clear();
        assert!(take()[&tag].is_none());
        for id in 1..10 {
            forward.change(id, Some(note.clone()));
        }
        let next = take();
        assert!(!next.contains_key(&tag));
        assert_eq!(next.len(), 4);
        drop(forward);
        assert!(take().values().all(Option::is_none));
    }

    #[test]
    fn a_full_history_still_forwards_new_notifications() {
        let channels = Channels::default();
        let mut forward = Forwarder::new(Uuid::new_v4(), &channels);
        for id in 0..=64 {
            forward.recent.clear();
            forward.change(id, Notification::new(&id.to_string(), ""));
        }
        let pending = channels.notifications.lock().unwrap();
        let mut titles = pending.values().flatten().map(|note| note.title.as_str());
        assert_eq!(titles.clone().count(), 64);
        assert!(titles.clone().any(|title| title == "64"));
        assert!(!titles.any(|title| title == "0"));
    }
}
