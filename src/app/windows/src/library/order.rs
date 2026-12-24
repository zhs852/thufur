//! The order of the machines, which the user drags or moves by keys.
use super::{Item, Library, Message};
use crate::app::shared;
use std::{cell::Cell, rc::Rc};
use uuid::Uuid;
use windows_reactor::*;

/// The height of an item in the list, with what WinUI leaves round it.
const ITEM_HEIGHT: f64 = 40.0;

impl Library {
    fn place_of(&self, id: Uuid) -> Option<usize> {
        (self.listing.machines.iter()).position(|view| view.machine.config.id == id)
    }

    /// Moves the machine at `from` to `to`, and keeps the order.
    fn reorder(&mut self, from: usize, to: usize) {
        let machines = &mut self.listing.machines;
        let to = to.min(machines.len().saturating_sub(1));
        if from == to {
            return;
        }
        let view = machines.remove(from);
        machines.insert(to, view);
        let order: Vec<_> = machines.iter().map(|v| v.machine.config.id).collect();
        let _ = shared().change_settings(|settings| settings.set_machine_order(&order));
    }

    pub(super) fn grab(&mut self, id: Uuid, at: PointerEventInfo) {
        self.dragged = self.place_of(id).map(|place| (id, at, place));
        self.held.set(true);
    }

    pub(super) fn drag(&mut self, to: PointerEventInfo) {
        self.dragged = self
            .dragged
            .filter(|(_, at, _)| to.is_left_button_pressed && to.pointer_id == at.pointer_id);
        if let Some((id, at, place)) = self.dragged
            && let Some(from) = self.place_of(id)
        {
            let steps = ((to.window_y - at.window_y) / ITEM_HEIGHT).round() as isize;
            self.reorder(from, place.saturating_add_signed(steps));
        }
    }

    /// Moves the selected machine by `steps` places.
    pub(super) fn step(&mut self, steps: isize) {
        if let Some(Item::Machine(id)) = self.selected
            && let Some(from) = self.place_of(id)
        {
            self.reorder(from, from.saturating_add_signed(steps));
        }
    }
}

pub(super) fn dragging(
    sender: LocalSender<Message>,
    held: Rc<Cell<bool>>,
) -> RoutedCallback<PointerEventInfo> {
    RoutedCallback::new(move |info: PointerEventInfo| {
        // The first move after the button came up ends the drag.
        let pressed = info.is_left_button_pressed;
        if held.replace(pressed) || pressed {
            let _ = sender.send(Message::Drag(info));
        }
        false
    })
}
