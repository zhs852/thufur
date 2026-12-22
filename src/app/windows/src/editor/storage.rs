//! The storage page: the machine's disks and images in boot order, each
//! with what makes it.
use super::{Editing, Editor, Message, dialogs::Question, rows::Row};
use crate::{
    app::shared,
    cards,
    i18n::{tr, tr_f},
    icons::{self, menu_item},
    model, pick,
};
use std::path::PathBuf;
use thufur_manager::{
    Request, config,
    draft::{Medium, Source, gib},
    storage::images::{MediaSelection, SelectedImage},
};
use windows_reactor::*;

const NEW_DISK: &str = "new-disk";
const IMPORT: &str = "import";
const SIZE: &str = "size";
const UP: &str = "up";
const DOWN: &str = "down";
const REMOVE: &str = "remove";

const IMAGES: &[&str] = &[
    "qcow2", "vmdk", "vhd", "vhdx", "vdi", "img", "raw", "iso", "ima", "flp", "vfd",
];

impl Editor {
    pub(super) fn storage(&self, editing: &Editing, context: &ViewContext<Self>) -> Vec<Row> {
        let draft = &editing.draft;
        let room = draft.disks().count() < draft.disk_limit();
        let menu = Menu::new(
            [
                menu_item(NEW_DISK, tr("NewDisk"), room),
                MenuItem::item(IMPORT, tr("Import")),
            ],
            context.callback(|key: Key| match key.as_str() {
                Some(NEW_DISK) => Message::Size(None),
                _ => Message::Import,
            }),
        );
        let add = DropDownButton::new().content(tr("Add")).menu(menu);
        let mut rows = vec![self.row(tr("BootOrder"), tr("BootOrderDescription"), add)];
        let count = draft.media.len();
        for (index, medium) in draft.media.iter().enumerate() {
            rows.push(self.medium(index, medium, count, context));
        }
        rows
    }

    fn medium(
        &self,
        index: usize,
        medium: &Medium,
        count: usize,
        context: &ViewContext<Self>,
    ) -> Row {
        let (kind, icon) = match medium.kind() {
            Some(config::Medium::Optical(_)) => (tr("FactDvdDrive"), icons::DISC),
            Some(config::Medium::Floppy(_)) => (tr("FactFloppyDrive"), icons::FLOPPY),
            _ => (tr("FactDisk"), icons::STORAGE),
        };
        let details = match &medium.source {
            Source::Keep => kind.to_owned(),
            &Source::New(mib) => tr_f("NewDiskValue", &[("size", &model::memory(mib))]),
            &Source::Resize(mib) => tr_f("DiskValue", &[("size", &model::memory(mib))]),
            Source::Import(path) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                tr_f("ImportedFrom", &[("name", &name)])
            }
        };
        let mut items = Vec::new();
        if medium.is_disk() && !matches!(medium.source, Source::Import(_)) {
            items.push(MenuItem::item(SIZE, tr("ChangeSize")));
            items.push(MenuItem::separator("size-separator"));
        }
        items.push(menu_item(UP, tr("MoveUp"), index > 0));
        items.push(menu_item(DOWN, tr("MoveDown"), index + 1 < count));
        items.push(MenuItem::separator("remove-separator"));
        items.push(MenuItem::item(REMOVE, tr("Remove")));
        let change = context.callback(move |key: Key| {
            let change = match key.as_str() {
                Some(SIZE) => return Message::Size(Some(index)),
                Some(UP) => |media: &mut Vec<Medium>, index: usize| media.swap(index - 1, index),
                Some(DOWN) => |media: &mut Vec<Medium>, index: usize| media.swap(index, index + 1),
                _ => return Message::Remove(index),
            };
            Message::Change(std::sync::Arc::new(move |editor| {
                editor.draft(|draft| change(&mut draft.media, index));
            }))
        });
        let more = icons::button(icons::MORE, tr("MoreOptions"))
            .menu(Menu::new(items, change))
            .tooltip(tr("MoreOptions"));
        let card = cards::card(self.narrow(), icon, medium.name(), &details, more);
        (medium.entry.clone(), card)
    }

    /// Removes medium `index`, asking first about one the machine has.
    pub(super) fn remove(&mut self, index: usize) {
        let Some(Editing { draft, .. }) = self.editing() else {
            return;
        };
        let medium = &draft.media[index];
        if draft.saved.contains(&medium.entry) {
            let name = medium.name().to_owned();
            self.question = Some(Question::Remove { index, name });
        } else {
            draft.media.remove(index);
        }
    }

    /// Asks the size of a new disk, or of disk `index`, which only grows:
    /// one the machine has reports its size and the space it uses first.
    pub(super) fn ask_size(&mut self, index: Option<usize>, context: &ComponentContext<Self>) {
        let Some(Editing { draft, presets, .. }) = self.editing() else {
            return;
        };
        let medium = index.and_then(|index| draft.media.get(index));
        if let (Some(index), Some(medium)) = (index, medium)
            && matches!(medium.source, Source::Keep | Source::Resize(_))
            && draft.saved.contains(&medium.entry)
        {
            let request = Request::DiskInfo {
                id: draft.config.id,
                disk: medium.entry.clone(),
            };
            let _ = context.spawn_background(move |_| {
                let info = shared().manager.request(request);
                let number = |info: &serde_json::Value, key| info[key].as_u64().unwrap_or_default();
                Message::Measured(
                    index,
                    info.map(|info| (number(&info, "size"), number(&info, "allocated"))),
                )
            });
            return;
        }
        let preset = presets.get(draft.config.guest.kind);
        let min = gib(preset.disk_min_mib);
        self.question = Some(Question::Size {
            index,
            value: (medium.and_then(Medium::size))
                .or(preset.disk_default_mib)
                .map_or(20, gib),
            range: min..=preset.disk_max_mib / 1024,
            current: None,
            used: None,
        });
    }

    pub(super) fn measured(&mut self, index: usize, size: u64, used: u64) {
        let Some(Editing { draft, presets, .. }) = self.editing() else {
            return;
        };
        let preset = presets.get(draft.config.guest.kind);
        let current = gib(size.div_ceil(1 << 20) as u32);
        self.question = Some(Question::Size {
            index: Some(index),
            value: (draft.media.get(index).and_then(Medium::size)).map_or(current, gib),
            range: gib(preset.disk_min_mib).max(current)..=preset.disk_max_mib / 1024,
            current: Some(current),
            used: Some(used),
        });
    }

    pub(super) fn resize(&mut self, index: Option<usize>, size: u32, current: Option<u32>) {
        let mib = size << 10;
        self.draft(
            |draft| match index.and_then(|index| draft.media.get_mut(index)) {
                None => draft.add_disk(None, mib),
                Some(medium) => {
                    medium.source = match medium.source {
                        Source::New(_) => Source::New(mib),
                        _ if current == Some(size) => Source::Keep,
                        _ => Source::Resize(mib),
                    };
                }
            },
        );
    }

    pub(super) fn import(&self, context: &ComponentContext<Self>) {
        let _ = context.run_window(|window| {
            Message::Importing(pick::files(
                window.as_raw(),
                tr("Import"),
                (tr("DiskImages"), IMAGES),
                true,
            ))
        });
    }

    pub(super) fn inspect(&mut self, paths: Vec<PathBuf>, context: &ComponentContext<Self>) {
        let Some(editing) = self.editing().filter(|_| !paths.is_empty()) else {
            return;
        };
        let (images, floppies) = editing.draft.image_names();
        let _ = context.spawn_background(move |_| {
            let selection = inspect(paths.clone(), images, floppies);
            Message::Imported(paths, selection)
        });
    }

    /// Adds the chosen files as what they hold: disk images as disks, ISO
    /// 9660 images as discs, and a raw image of a floppy disk's size as
    /// what the user says it is, since only its size tells. A machine
    /// without a floppy drive takes such an image as a disk.
    pub(super) fn imported(&mut self, paths: Vec<PathBuf>, mut selection: MediaSelection) {
        let Some(editing) = self.editing() else {
            return;
        };
        let mut unsure = std::mem::take(&mut selection.floppies);
        if !editing.draft.takes_floppies() {
            (selection.disks).extend(unsure.drain(..).map(|floppy| floppy.index));
        }
        self.sort(paths, selection, unsure);
    }

    /// Adds the files once the user has said what each of `unsure` is.
    pub(super) fn sort(
        &mut self,
        paths: Vec<PathBuf>,
        selection: MediaSelection,
        unsure: Vec<SelectedImage>,
    ) {
        if unsure.is_empty() {
            self.add_media(&paths, selection);
        } else {
            self.question = Some(Question::Floppy {
                paths,
                selection,
                unsure,
            });
        }
    }

    fn add_media(&mut self, paths: &[PathBuf], mut selection: MediaSelection) {
        selection.disks.sort_unstable();
        let mut limit = None;
        self.draft(|draft| {
            let MediaSelection {
                disks,
                images,
                floppies,
            } = &selection;
            if !draft.add(paths, disks, images, floppies) {
                limit = Some(draft.disk_limit());
            }
        });
        if let Some(limit) = limit {
            self.alert(tr_f("DiskLimit", &[("count", &limit.to_string())]));
        }
    }
}

pub fn inspect(
    paths: Vec<PathBuf>,
    images: Vec<String>,
    floppies: Vec<String>,
) -> Result<MediaSelection, String> {
    let request = Request::InspectMedia {
        paths,
        images,
        floppies,
    };
    let answer = shared().manager.request(request)?;
    serde_json::from_value(answer).map_err(|e| e.to_string())
}
