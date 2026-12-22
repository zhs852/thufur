//! The storage page: the machine's disks and images in boot order, each
//! with what makes it, and the questions adding, sizing and removing ask.
use super::{Editor, STORAGE, size_label, spin};
use crate::i18n::{gettext, gettext_f};
use adw::prelude::*;
use gtk::{gio, glib};
use std::{path::PathBuf, rc::Rc};
use thufur_manager::{
    Request, config,
    draft::{Medium, Source, gib},
    storage::images::MediaSelection,
};

impl Editor {
    pub(super) fn storage(self: &Rc<Self>) {
        let draft = self.draft.borrow();
        let group = adw::PreferencesGroup::builder()
            .title(gettext("Boot Order"))
            .description(gettext(
                "The virtual machine starts from the first of these it can.",
            ))
            .build();
        let actions = gio::SimpleActionGroup::new();
        let room = draft.disks().count() < draft.disk_limit();
        self.action(&actions, "new-disk", room, |this| this.size(None));
        self.action(&actions, "import", true, |this| this.import());
        let menu = gio::Menu::new();
        menu.append(Some(gettext("_New Disk…")), Some("storage.new-disk"));
        menu.append(Some(gettext("_Import…")), Some("storage.import"));
        let add = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(gettext("Add"))
            .menu_model(&menu)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        add.insert_action_group("storage", Some(&actions));
        group.set_header_suffix(Some(&add));
        for (index, medium) in draft.media.iter().enumerate() {
            group.add(&self.medium(index, medium, draft.media.len()));
        }
        self.add(STORAGE, &group);
    }

    fn medium(self: &Rc<Self>, index: usize, medium: &Medium, count: usize) -> adw::ActionRow {
        let (kind, icon) = match medium.kind() {
            Some(config::Medium::Optical(_)) => (gettext("CD/DVD"), "media-optical-symbolic"),
            Some(config::Medium::Floppy(_)) => (gettext("Floppy Disk"), "media-floppy-symbolic"),
            _ => (gettext("Disk"), "drive-harddisk-symbolic"),
        };
        let size = |mib: u32| size_label(u64::from(mib) << 20);
        let details = match &medium.source {
            Source::Keep => kind.to_owned(),
            &Source::New(mib) => gettext_f("New Disk ({size})", &[("size", &size(mib))]),
            &Source::Resize(mib) => gettext_f("Disk ({size})", &[("size", &size(mib))]),
            Source::Import(path) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                gettext_f("Imported from “{name}”", &[("name", &name)])
            }
        };
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(medium.name()))
            .subtitle(glib::markup_escape_text(&details))
            .title_lines(1)
            .subtitle_lines(1)
            .build();
        row.add_prefix(&gtk::Image::from_icon_name(icon));
        let actions = gio::SimpleActionGroup::new();
        let sizable = medium.is_disk() && !matches!(medium.source, Source::Import(_));
        self.action(&actions, "size", sizable, move |this| {
            this.size(Some(index))
        });
        self.action(&actions, "up", index > 0, move |this| this.swap(index - 1));
        self.action(&actions, "down", index + 1 < count, move |this| {
            this.swap(index)
        });
        self.action(&actions, "remove", true, move |this| this.remove(index));
        let menu = gio::Menu::new();
        if sizable {
            menu.append_section(None, &{
                let section = gio::Menu::new();
                section.append(Some(gettext("Change _Size…")), Some("medium.size"));
                section
            });
        }
        menu.append_section(None, &{
            let section = gio::Menu::new();
            section.append(Some(gettext("Move _Up")), Some("medium.up"));
            section.append(Some(gettext("Move _Down")), Some("medium.down"));
            section
        });
        menu.append_section(None, &{
            let section = gio::Menu::new();
            section.append(Some(gettext("_Remove")), Some("medium.remove"));
            section
        });
        let more = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(gettext("More"))
            .menu_model(&menu)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        more.insert_action_group("medium", Some(&actions));
        row.add_suffix(&more);
        row
    }

    /// Adds action `name` to `group`, which runs `run` on the editor.
    fn action(
        self: &Rc<Self>,
        group: &gio::SimpleActionGroup,
        name: &str,
        enabled: bool,
        run: impl Fn(&Rc<Self>) + 'static,
    ) {
        let action = gio::SimpleAction::new(name, None);
        action.set_enabled(enabled);
        let this = Rc::downgrade(self);
        action.connect_activate(move |_, _| {
            if let Some(this) = this.upgrade() {
                run(&this);
            }
        });
        group.add_action(&action);
    }

    fn swap(self: &Rc<Self>, index: usize) {
        self.draft.borrow_mut().media.swap(index, index + 1);
        self.changed();
    }

    /// Removes a disk or image, asking first about one the machine has,
    /// whose file goes with it.
    fn remove(self: &Rc<Self>, index: usize) {
        let draft = self.draft.borrow();
        let Some(medium) = draft.media.get(index) else {
            return;
        };
        let entry = medium.entry.clone();
        let saved = matches!(medium.source, Source::Keep | Source::Resize(_))
            && draft.saved.contains(&entry);
        let heading = gettext_f("Remove “{name}”?", &[("name", medium.name())]);
        drop(draft);
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            if saved {
                let alert = adw::AlertDialog::new(
                    Some(&heading),
                    Some(gettext("It will be moved to the trash when you save.")),
                );
                alert.add_responses(&[
                    ("cancel", gettext("_Cancel")),
                    ("remove", gettext("_Remove")),
                ]);
                alert.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
                alert.set_default_response(Some("cancel"));
                if alert.choose_future(Some(&this.dialog)).await != "remove" {
                    return;
                }
            }
            (this.draft.borrow_mut().media).retain(|medium| medium.entry != entry);
            this.changed();
        });
    }

    /// Asks the size of a new disk, or of disk `index`, which only grows:
    /// one the machine has reports its size and the space it uses.
    fn size(self: &Rc<Self>, index: Option<usize>) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let draft = self.draft.borrow();
        let medium = index.and_then(|index| draft.media.get(index)).cloned();
        let existing = (medium.as_ref())
            .filter(|medium| matches!(medium.source, Source::Keep | Source::Resize(_)))
            .filter(|medium| draft.saved.contains(&medium.entry))
            .map(|medium| (draft.config.id, medium.entry.clone()));
        drop(draft);
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            let info = match existing {
                Some((id, disk)) => match app.ask(Request::DiskInfo { id, disk }).await {
                    Ok(info) => Some(info),
                    Err(error) => return this.alert(&error),
                },
                None => None,
            };
            let number = |key| info.as_ref().and_then(|info| info[key].as_u64());
            let current = number("size").map(|bytes| gib(bytes.div_ceil(1 << 20) as u32));
            let preset = this.preset();
            let default = (medium.as_ref().and_then(Medium::size).map(gib))
                .or(current)
                .or(preset.disk_default_mib.map(gib))
                .unwrap_or(20);
            let min = gib(preset.disk_min_mib).max(current.unwrap_or(1));
            let size = spin(
                gettext("Size (GiB)"),
                default,
                min,
                preset.disk_max_mib / 1024,
                1,
            );
            let list = gtk::ListBox::builder()
                .selection_mode(gtk::SelectionMode::None)
                .css_classes(["boxed-list"])
                .build();
            list.append(&size);
            if let Some(used) = number("allocated") {
                let row = adw::ActionRow::builder()
                    .title(gettext("Used Space"))
                    .css_classes(["property"])
                    .subtitle(size_label(used))
                    .build();
                list.append(&row);
            }
            let (heading, confirm) = match index {
                None => (gettext("New Disk"), gettext("_Create")),
                Some(_) => (gettext("Change Size"), gettext("_Save")),
            };
            let alert = adw::AlertDialog::new(Some(heading), None);
            alert.set_extra_child(Some(&list));
            alert.add_responses(&[("cancel", gettext("_Cancel")), ("save", confirm)]);
            alert.set_response_appearance("save", adw::ResponseAppearance::Suggested);
            alert.set_default_response(Some("save"));
            if alert.choose_future(Some(&this.dialog)).await != "save" {
                return;
            }
            let mib = (size.value().round() as u32) << 10;
            {
                let mut draft = this.draft.borrow_mut();
                match index.and_then(|index| draft.media.get_mut(index)) {
                    None => draft.add_disk(None, mib),
                    Some(medium) => {
                        medium.source = match medium.source {
                            Source::New(_) => Source::New(mib),
                            _ if current.is_some_and(|current| current << 10 == mib) => {
                                Source::Keep
                            }
                            _ => Source::Resize(mib),
                        };
                    }
                }
            }
            this.changed();
        });
    }

    /// Imports the files the user chooses as what they hold: disk images as
    /// disks, ISO 9660 images as discs, and a raw image of a floppy disk's
    /// size as what the user says it is, since only its size tells. A
    /// machine without a floppy drive takes such an image as a disk.
    fn import(self: &Rc<Self>) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let chooser = crate::dialogs::image_chooser(
            gettext("Import"),
            gettext("Disk and Disc Images"),
            &[
                "qcow2", "vmdk", "vhd", "vhdx", "vdi", "img", "raw", "iso", "ima", "flp", "vfd",
            ],
        );
        chooser.set_accept_label(Some(gettext("_Import")));
        let window = self.dialog.root().and_downcast::<gtk::Window>();
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            let Ok(files) = chooser.open_multiple_future(window.as_ref()).await else {
                return;
            };
            let paths: Vec<PathBuf> = (files.iter::<gio::File>())
                .filter_map(|file| file.ok()?.path())
                .collect();
            if paths.is_empty() {
                return;
            }
            let (images, floppies) = this.draft.borrow().image_names();
            let request = Request::InspectMedia {
                paths: paths.clone(),
                images,
                floppies,
            };
            let selection = app.ask(request).await.and_then(|answer| {
                serde_json::from_value::<MediaSelection>(answer).map_err(|e| e.to_string())
            });
            let selection = match selection {
                Ok(selection) => selection,
                Err(error) => return this.alert(&error),
            };
            let mut disks = selection.disks;
            let mut floppies = Vec::new();
            for candidate in selection.floppies {
                if !this.draft.borrow().takes_floppies() {
                    disks.push(candidate.index);
                    continue;
                }
                let name = paths[candidate.index].file_name().unwrap_or_default();
                let name = name.to_string_lossy();
                let heading = gettext_f(
                    "Import “{name}” as a floppy disk or as a disk?",
                    &[("name", &name)],
                );
                let alert = adw::AlertDialog::new(
                    Some(&heading),
                    Some(gettext(
                        "Its size is that of a floppy disk, so it may be either.",
                    )),
                );
                alert.add_responses(&[
                    ("cancel", gettext("_Cancel")),
                    ("disk", gettext("_Disk")),
                    ("floppy", gettext("_Floppy Disk")),
                ]);
                match alert.choose_future(Some(&this.dialog)).await.as_str() {
                    "floppy" => floppies.push(candidate),
                    "disk" => disks.push(candidate.index),
                    _ => {}
                }
            }
            disks.sort_unstable();
            let fits = (this.draft.borrow_mut()).add(&paths, &disks, &selection.images, &floppies);
            this.changed();
            if !fits {
                let limit = this.draft.borrow().disk_limit().to_string();
                this.alert(&gettext_f(
                    "This chipset supports up to {count} disks.",
                    &[("count", &limit)],
                ));
            }
        });
    }
}
