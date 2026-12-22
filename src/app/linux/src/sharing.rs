//! A shared item's row and the choosers of folders and files, which the
//! editor and a running machine's File Sharing dialog both use.
use crate::i18n::gettext;
use adw::prelude::*;
use gtk::{gio, glib};
use std::path::PathBuf;
use thufur_manager::config::sharing::Entry;

/// A shared item with its access and a button that stops sharing it.
pub fn entry_row(
    entry: &Entry,
    writable: impl Fn(bool) + 'static,
    remove: impl Fn() + 'static,
) -> adw::ActionRow {
    let name = entry.path.file_name().unwrap_or_default().to_string_lossy();
    let row = adw::ActionRow::builder()
        .title(glib::markup_escape_text(&name))
        .subtitle(glib::markup_escape_text(&entry.path.to_string_lossy()))
        .title_lines(1)
        .subtitle_lines(1)
        .build();
    let access = [gettext("Read Only"), gettext("Read & Write")];
    let access = gtk::DropDown::from_strings(&access);
    access.set_selected(u32::from(entry.writable));
    access.set_valign(gtk::Align::Center);
    access.add_css_class("flat");
    access.connect_selected_notify(move |access| writable(access.selected() == 1));
    let button = gtk::Button::builder()
        .icon_name("list-remove-symbolic")
        .tooltip_text(gettext("Remove"))
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    button.connect_clicked(move |_| remove());
    row.add_suffix(&access);
    row.add_suffix(&button);
    row
}

/// What a row adds, which GTK chooses in separate dialogs.
#[derive(Clone, Copy)]
pub enum Kind {
    Folders,
    Files,
}

impl Kind {
    pub const ALL: [Self; 2] = [Self::Folders, Self::Files];
}

/// The row that adds items of `kind`.
pub fn add_row(kind: Kind, add: impl Fn() + 'static) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(match kind {
            Kind::Folders => gettext("Add Folder…"),
            Kind::Files => gettext("Add File…"),
        })
        .activatable(true)
        .build();
    row.add_prefix(&gtk::Image::from_icon_name("list-add-symbolic"));
    row.connect_activated(move |_| add());
    row
}

/// Asks for items of `kind` to share and hands them to `chosen`.
pub fn choose(
    kind: Kind,
    parent: Option<gtk::Window>,
    chosen: impl FnOnce(Vec<PathBuf>) + 'static,
) {
    let chooser = gtk::FileDialog::builder()
        .title(match kind {
            Kind::Folders => gettext("Add Folder"),
            Kind::Files => gettext("Add File"),
        })
        .accept_label(gettext("_Add"))
        .modal(true)
        .build();
    glib::spawn_future_local(async move {
        let items = match kind {
            Kind::Folders => (chooser.select_multiple_folders_future(parent.as_ref())).await,
            Kind::Files => chooser.open_multiple_future(parent.as_ref()).await,
        };
        if let Ok(items) = items {
            chosen(
                (items.iter::<gio::File>())
                    .filter_map(|item| item.ok()?.path())
                    .collect(),
            );
        }
    });
}

/// Shares `items` read only, beside those shared already.
pub fn add(entries: &mut Vec<Entry>, items: Vec<PathBuf>) {
    for path in items {
        if !entries.iter().any(|entry| entry.path == path) {
            entries.push(Entry {
                path,
                writable: false,
            });
        }
    }
}
