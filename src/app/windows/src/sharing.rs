//! The choices for shared items, which the editor and the console both show.
use crate::{cards, i18n::tr, icons, pick};
use std::path::PathBuf;
use thufur_manager::config::sharing::Entry;
use thufur_platform::plain_path;
use windows_reactor::*;

/// What to share, since a Windows dialog picks either files or folders.
#[derive(Clone, Copy)]
pub enum Kind {
    Files,
    Folders,
}

impl Kind {
    pub fn pick(self, window: WindowHandle<'_>) -> Vec<PathBuf> {
        match self {
            Self::Files => pick::any_files(window.as_raw(), tr("Add")),
            Self::Folders => pick::folders(window.as_raw(), tr("Add")),
        }
    }
}

pub fn add(chosen: Callback<Kind>) -> View {
    const FILES: &str = "files";
    let menu = Menu::new(
        [
            MenuItem::item(FILES, tr("File")),
            MenuItem::item("folders", tr("Folder")),
        ],
        Callback::new(move |key: Key| {
            chosen.call(if key.as_str() == Some(FILES) {
                Kind::Files
            } else {
                Kind::Folders
            });
        }),
    );
    DropDownButton::new().content(tr("Add")).menu(menu)
}

/// A shared item, with its access and a button that stops sharing it.
pub fn card(narrow: bool, entry: &Entry, write: Callback<bool>, remove: Callback<()>) -> View {
    let access = ComboBox::new()
        .items_source([tr("ReadOnly"), tr("ReadWrite")])
        .selected_index(usize::from(entry.writable))
        .on_selection_changed(Callback::new(move |access: Option<usize>| {
            write.call(access == Some(1));
        }));
    let remove = icons::button(icons::DELETE, tr("Remove"))
        .on_click(remove)
        .tooltip(tr("Remove"));
    let control = StackPanel::new()
        .orientation(Orientation::Horizontal)
        .spacing(4.0)
        .children((access, remove));
    let name = entry.path.file_name().unwrap_or(entry.path.as_os_str());
    let path = plain_path(&entry.path);
    cards::card(
        narrow,
        "",
        &name.to_string_lossy(),
        &path.to_string_lossy(),
        control,
    )
}

/// Shares `items` read only, beside those shared already.
pub fn share(entries: &mut Vec<Entry>, items: Vec<PathBuf>) {
    for path in items {
        if !entries.iter().any(|entry| entry.path == path) {
            entries.push(Entry {
                path,
                writable: false,
            });
        }
    }
}
