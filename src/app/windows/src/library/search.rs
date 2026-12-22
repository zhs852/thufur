//! The title bar's search, which goes to a machine by its name.
use super::{Item, Library, Message, pages::package_name};
use crate::{i18n::tr, keys::VK_RETURN};
use std::rc::Rc;
use windows_reactor::*;

#[derive(Default)]
pub(super) struct Search {
    field: ElementRef<AutoSuggestBox>,
    text: String,
    suggestions: Vec<String>,
    /// The suggestion the field now shows, not a text to look for.
    suggested: Option<String>,
    /// The scale the window opened at.
    pub scale: f64,
}

impl Search {
    pub fn focus(&self) {
        let _ = self.field.request_focus();
    }
}

impl Library {
    pub(super) fn name(&self, item: &Item) -> Option<String> {
        match item {
            Item::Machine(id) => (self.machine(*id)).map(|view| view.machine.config.name.clone()),
            Item::Package(path) => (self.listing.unavailable.iter())
                .find(|package| package.path == *path)
                .map(package_name),
            Item::New | Item::Settings => None,
        }
    }

    /// The names that hold `text`.
    fn matches(&self, text: &str) -> Vec<String> {
        let text = text.trim().to_lowercase();
        if text.is_empty() {
            return Vec::new();
        }
        (self.items().iter())
            .filter_map(|item| self.name(item))
            .filter(|name| name.to_lowercase().contains(&text))
            .collect()
    }

    /// Shows the item called `name`, or the next one if several are.
    pub(super) fn show_named(&mut self, name: String, context: &ComponentContext<Self>) {
        let items = self.items();
        let shown = (items.iter()).position(|item| Some(item) == self.selected.as_ref());
        let next = shown.map_or(0, |index| index + 1);
        let mut order = items[next..].iter().chain(&items[..next]);
        if let Some(item) = order.find(|item| self.name(item).as_ref() == Some(&name)) {
            self.show_item(item.clone(), context);
        }
        self.search.suggested = Some(name);
    }

    pub(super) fn look_for(&mut self, text: String) {
        if self.search.suggested.as_ref() != Some(&text) {
            self.search.suggested = None;
            self.search.suggestions = self.matches(&text);
        }
        self.search.text = text;
    }

    pub(super) fn submit(&mut self, context: &ComponentContext<Self>) {
        let first = self.search.suggestions.first().cloned();
        if let Some(name) = first.filter(|_| self.search.suggested.is_none()) {
            self.search.text.clone_from(&name);
            self.show_named(name, context);
        }
        self.search.suggestions.clear();
    }

    pub(super) fn search_box(&self, context: &ViewContext<Self>) -> Border {
        let sender = context.sender();
        let search = AutoSuggestBox::new()
            .placeholder_text(tr("Search"))
            .text(&self.search.text)
            .items_source(self.search.suggestions.iter().map(String::as_str))
            .query_icon(Symbol::Find)
            .element_ref(&self.search.field)
            .on_text_changed(context.callback(|text: Rc<str>| Message::Search(text.to_string())))
            .on_suggestion_chosen(
                context.callback(|name: Rc<str>| Message::Suggested(name.to_string())),
            );
        // WinUI centres it between the title and the caption buttons, whose
        // width it reads once, in the pixels of the scale the window opened at.
        let offset = 73.0 * self.search.scale - 22.0;
        let back = if self.is_within() { 1.0 } else { 0.0 };
        let (width, offset) = match self.mode {
            NavigationViewDisplayMode::Expanded => (360.0, offset - 16.0 * back),
            NavigationViewDisplayMode::Compact => (240.0, offset - 16.0 - 28.0 * back),
            _ => (120.0, 0.0),
        };
        Border::new()
            .width(width)
            .translation(offset, 0.0)
            .on_preview_key_down(RoutedCallback::new(move |info: KeyEventInfo| {
                info.key.0 == VK_RETURN && sender.send(Message::Submit)
            }))
            .content(search)
    }
}
