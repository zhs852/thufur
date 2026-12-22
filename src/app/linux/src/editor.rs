//! A machine's settings, or a new machine's, in a dialog of pages that
//! saves them together, since the manager applies them as one change; and
//! Quick Setup's single page for a machine that installs from an image.
mod network;
mod quick;
mod storage;

use crate::{
    app::App,
    draft::{Account, Draft, PASSWORD_LIMIT, Presets},
    i18n::gettext,
    model::{self, Key},
};
use adw::prelude::*;
use gtk::glib;
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    time::Duration,
};
use thufur_manager::{
    Request,
    config::{Architecture, Config, Firmware, Guest, graphics},
    transfer::CANCELLED,
};
use uuid::Uuid;

pub use quick::{IMAGES, new_machine, set_up};

const GENERAL: usize = 0;
const HARDWARE: usize = 1;
const STORAGE: usize = 2;
const NETWORK: usize = 3;
const INTEGRATION: usize = 4;

pub struct Editor {
    app: Weak<App>,
    dialog: adw::Dialog,
    presets: Presets,
    draft: RefCell<Draft>,
    /// Quick Setup's choices, which make the draft anew.
    quick: RefCell<Option<quick::Quick>>,
    pages: Vec<adw::PreferencesPage>,
    sections: Option<Sections>,
    groups: RefCell<Vec<(adw::PreferencesPage, adw::PreferencesGroup)>>,
    /// What the user edits, which waits while the manager saves.
    inputs: Vec<gtk::Widget>,
    save: gtk::Button,
    banner: adw::Banner,
    saving: Cell<bool>,
    rebuilding: Cell<bool>,
}

impl Editor {
    /// Opens the settings of machine `id`, which must be stopped.
    pub fn edit(app: &Rc<App>, id: Uuid) {
        let Some(view) = app.view(id) else {
            return;
        };
        let config = view.machine.config;
        Self::load(app, move |presets| {
            (Draft::new(config, false, None), presets, None)
        });
    }

    /// Opens a new machine's settings, starting from Windows's preset.
    pub fn custom(app: &Rc<App>) {
        Self::load(app, |presets| {
            let size = presets.get(Guest::Windows).disk_default_mib;
            let draft = Draft::new(presets.config(Guest::Windows), true, size);
            (draft, presets, None)
        });
    }

    /// Loads the presets, then opens what `make` makes of them.
    fn load(
        app: &Rc<App>,
        make: impl FnOnce(Presets) -> (Draft, Presets, Option<quick::Quick>) + 'static,
    ) {
        let app = Rc::clone(app);
        glib::spawn_future_local(async move {
            match Presets::load(&app).await {
                Ok(presets) => {
                    let (draft, presets, quick) = make(presets);
                    Self::present(&app, draft, presets, quick);
                }
                Err(error) => app.library.alert(&error),
            }
        });
    }

    fn present(app: &Rc<App>, draft: Draft, presets: Presets, quick: Option<quick::Quick>) {
        let creating = draft.creating;
        // A bottom sheet's taller header bar would stretch them.
        let cancel = gtk::Button::builder()
            .label(gettext("_Cancel"))
            .use_underline(true)
            .valign(gtk::Align::Center)
            .build();
        let save = gtk::Button::builder()
            .label(if creating {
                gettext("_Create")
            } else {
                gettext("_Save")
            })
            .use_underline(true)
            .valign(gtk::Align::Center)
            .build();
        // After the label or icon, whose class a css_classes list would drop.
        save.add_css_class("suggested-action");
        let banner = adw::Banner::new("");
        let title = if quick.is_some() {
            gettext("Quick Setup")
        } else if creating {
            gettext("New Virtual Machine")
        } else {
            gettext("Settings")
        };
        let dialog = adw::Dialog::builder()
            .title(title)
            .default_widget(&save)
            .build();
        let mut pages = Vec::new();
        let (inputs, sections): (Vec<gtk::Widget>, _) = if quick.is_some() {
            let page = adw::PreferencesPage::new();
            let header = header();
            header.pack_start(&cancel);
            header.pack_end(&save);
            dialog.set_content_width(600);
            dialog.set_content_height(640);
            dialog.set_child(Some(&toolbar(&header, &banner, &page)));
            pages.push(page.clone());
            (vec![page.upcast()], None)
        } else {
            let sections = Sections::new(&dialog, &cancel, &save, &banner, &mut pages);
            let inputs = vec![
                sections.list.clone().upcast(),
                sections.stack.clone().upcast(),
            ];
            (inputs, Some(sections))
        };
        let editor = Rc::new(Self {
            app: Rc::downgrade(app),
            dialog: dialog.clone(),
            presets,
            draft: RefCell::new(draft),
            quick: RefCell::new(quick),
            pages,
            sections,
            groups: RefCell::default(),
            inputs,
            save: save.clone(),
            banner,
            saving: Cell::new(false),
            rebuilding: Cell::new(false),
        });
        let this = Rc::downgrade(&editor);
        cancel.connect_clicked(move |_| {
            if let Some(this) = this.upgrade() {
                this.cancel();
            }
        });
        let this = Rc::downgrade(&editor);
        save.connect_clicked(move |_| {
            if let Some(this) = this.upgrade() {
                this.save();
            }
        });
        // The dialog keeps the editor until it closes.
        let kept = RefCell::new(Some(Rc::clone(&editor)));
        dialog.connect_closed(move |_| drop(kept.take()));
        editor.rebuild();
        dialog.present(Some(&app.library.window));
    }

    fn preset(&self) -> &crate::draft::Preset {
        self.presets.get(self.draft.borrow().config.guest.kind)
    }

    /// Makes the pages anew after a change that shows or hides settings,
    /// once the change's own handler returns.
    fn changed(self: &Rc<Self>) {
        self.update();
        if self.rebuilding.replace(true) {
            return;
        }
        let this = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(this) = this.upgrade() {
                this.rebuilding.set(false);
                this.rebuild();
            }
        });
    }

    fn rebuild(self: &Rc<Self>) {
        for (page, group) in self.groups.take() {
            page.remove(&group);
        }
        if self.quick.borrow().is_some() {
            self.quick_page();
        } else {
            self.general();
            self.hardware();
            self.storage();
            self.network();
            self.integration();
        }
        let guest = self.draft.borrow().config.guest.kind;
        if let Some(sections) = &self.sections {
            sections.show_integration(guest != Guest::BlackBerry10);
        }
        self.update();
    }

    fn update(&self) {
        let draft = self.draft.borrow();
        let blocked =
            self.quick.borrow().is_some() && draft.config.guest.kind == Guest::BlackBerry10;
        self.save
            .set_sensitive(!self.saving.get() && !blocked && draft.can_save(self.preset()));
    }

    fn add(&self, page: usize, group: &adw::PreferencesGroup) {
        self.pages[page].add(group);
        (self.groups.borrow_mut()).push((self.pages[page].clone(), group.clone()));
    }

    /// A handler that runs `change` on the editor, then makes the pages
    /// anew if `rebuild`.
    fn hook<T: 'static>(
        self: &Rc<Self>,
        rebuild: bool,
        change: impl Fn(&Self, T) + 'static,
    ) -> impl Fn(T) + 'static {
        let this = Rc::downgrade(self);
        move |value| {
            if let Some(this) = this.upgrade() {
                change(&this, value);
                if rebuild {
                    this.changed();
                } else {
                    this.update();
                }
            }
        }
    }

    /// Runs `change` on the draft's configuration, then settles what the
    /// change leaves inconsistent.
    fn configure(&self, change: impl FnOnce(&mut Config)) {
        let config = &mut self.draft.borrow_mut().config;
        let svga3 = config.svga3();
        change(config);
        if !config.supports_uefi()
            && config
                .capabilities()
                .board(config.hardware.architecture)
                .bios
        {
            config.boot.firmware = Firmware::Bios;
        }
        if !config.boot.uefi() {
            config.boot.secure_boot = false;
        }
        if svga3 && !config.svga3() {
            let maximum = self.presets.get(config.guest.kind).graphics_max(false);
            config.graphics.memory = config.graphics.memory.filter(|&m| m <= maximum);
        }
        let records = config.capabilities().recording_sound_cards;
        if !records.contains(&config.sound_card()) {
            config.audio.input = false;
        }
    }

    fn text(
        self: &Rc<Self>,
        row: &impl IsA<gtk::Editable>,
        change: impl Fn(&Self, String) + 'static,
    ) {
        let hook = self.hook(false, change);
        row.connect_changed(move |row| hook(row.text().into()));
    }

    fn selected(
        self: &Rc<Self>,
        row: &adw::ComboRow,
        rebuild: bool,
        change: impl Fn(&Self, usize) + 'static,
    ) {
        let hook = self.hook(rebuild, change);
        row.connect_selected_notify(move |row| hook(row.selected() as usize));
    }

    fn active(
        self: &Rc<Self>,
        row: &adw::SwitchRow,
        rebuild: bool,
        change: impl Fn(&Self, bool) + 'static,
    ) {
        let hook = self.hook(rebuild, change);
        row.connect_active_notify(move |row| hook(row.is_active()));
    }

    fn value(self: &Rc<Self>, row: &adw::SpinRow, change: impl Fn(&Self, u32) + 'static) {
        let hook = self.hook(false, change);
        row.connect_value_notify(move |row| hook(row.value().round() as u32));
    }

    fn expansion(self: &Rc<Self>, row: &adw::ExpanderRow, change: impl Fn(&Self, bool) + 'static) {
        let hook = self.hook(true, change);
        row.connect_enable_expansion_notify(move |row| hook(row.enables_expansion()));
    }

    fn general(self: &Rc<Self>) {
        let draft = self.draft.borrow();
        let config = &draft.config;
        let group = adw::PreferencesGroup::new();
        let name = entry(gettext("Name"), &config.name);
        self.text(&name, |this, text| {
            this.draft.borrow_mut().config.name = text
        });
        group.add(&name);
        group.add(&self.guest_row(config.guest.kind));
        self.add(GENERAL, &group);
        let devices = config.capabilities().blackberry_devices;
        if !devices.is_empty() {
            let group = adw::PreferencesGroup::builder()
                .title("BlackBerry 10")
                .build();
            let labels: Vec<_> = devices
                .iter()
                .map(|&d| model::blackberry_device(d))
                .collect();
            let chosen = (config.guest.blackberry_device)
                .and_then(|device| devices.iter().position(|&d| d == device));
            let row = combo(gettext("Device Type"), &labels, chosen.unwrap_or(0));
            self.selected(&row, false, move |this, index| {
                this.configure(|config| config.guest.blackberry_device = Some(devices[index]));
            });
            group.add(&row);
            self.add(GENERAL, &group);
        }
        if draft.creating && config.guest.kind == Guest::Windows {
            let group = self.account(&draft);
            self.add(GENERAL, &group);
        }
    }

    /// The operating system, whose preset the machine takes, keeping its
    /// name, storage, sharing, integration and display.
    fn guest_row(self: &Rc<Self>, guest: Guest) -> adw::ComboRow {
        let labels: Vec<_> = (crate::draft::GUESTS.iter())
            .map(|&guest| model::guest(guest).to_owned())
            .collect();
        let position = crate::draft::GUESTS.iter().position(|&g| g == guest);
        let row = combo(gettext("Operating System"), &labels, position.unwrap_or(0));
        self.selected(&row, true, |this, index| {
            let guest = crate::draft::GUESTS[index];
            if this.quick.borrow().is_some() {
                this.choose(|quick| quick.guest = guest);
                return;
            }
            let preset = this.presets.get(guest);
            this.configure(|config| {
                let old = config.clone();
                *config = match &preset.config {
                    Some(recommended) => Config {
                        id: old.id,
                        storage: old.storage.clone(),
                        sharing: old.sharing.clone(),
                        tools: old.tools.clone(),
                        ..recommended.clone()
                    },
                    None => {
                        let mut config = old.clone();
                        config.guest.kind = guest;
                        config.guest.blackberry_device = None;
                        config.drop_unrecommended();
                        config
                    }
                };
                config.name = old.name;
                config.graphics = old.graphics;
                config.hardware.cpus = old.hardware.cpus.min(preset.cpu_max);
                config.hardware.memory =
                    (old.hardware.memory).clamp(preset.memory_min, preset.memory_max);
            });
        });
        row
    }

    /// The account automatic setup creates, which Windows takes only when
    /// it installs on a new disk.
    fn account(self: &Rc<Self>, draft: &Draft) -> adw::PreferencesGroup {
        let new_disk = draft.has_new_disk();
        let applies = new_disk && draft.account.enabled;
        let group = adw::PreferencesGroup::builder()
            .title("Windows")
            .description(if new_disk {
                gettext(
                    "Creates a local account during installation, with no network connection or online account needed. Not available for older versions of Windows.",
                )
            } else {
                gettext("Available when installing on a new disk.")
            })
            .build();
        let enabled = adw::SwitchRow::builder()
            .title(gettext("Automatic Setup"))
            .active(applies)
            .sensitive(new_disk)
            .build();
        self.active(&enabled, true, |this, active| {
            this.draft.borrow_mut().account.enabled = active;
        });
        group.add(&enabled);
        if applies {
            let name = entry(gettext("Account Name"), &draft.account.name);
            name.set_tooltip_text(Some(gettext(
                "Use an account name of 1–20 characters without \" / \\ [ ] : ; | = , + * ? < > @, other than Administrator or Guest.",
            )));
            mark(&name, Account::valid_name(&draft.account.name));
            self.text(&name, |this, text| {
                this.draft.borrow_mut().account.name = text;
            });
            name.connect_changed(|row| mark(row, Account::valid_name(&row.text())));
            let password = adw::PasswordEntryRow::builder()
                .title(gettext("Password (Optional)"))
                .text(&draft.account.password)
                .build();
            self.text(&password, |this, text| {
                this.draft.borrow_mut().account.password = text;
            });
            password.connect_changed(|row| {
                mark(row, row.text().chars().count() <= PASSWORD_LIMIT);
            });
            group.add(&name);
            group.add(&password);
        }
        group
    }

    fn hardware(self: &Rc<Self>) {
        let draft = self.draft.borrow();
        let config = &draft.config;
        let preset = self.preset();
        let group = adw::PreferencesGroup::new();
        let (cpus, memory) = self.processors(config.hardware.cpus, config.hardware.memory);
        group.add(&cpus);
        group.add(&memory);
        self.add(HARDWARE, &group);

        let capabilities = config.capabilities();
        let architecture = config.hardware.architecture;
        let board = capabilities.board(architecture);
        if capabilities.architectures.len() > 1 || capabilities.chipsets.len() > 1 {
            let group = adw::PreferencesGroup::new();
            group.set_description(emulated(architecture));
            let architectures = capabilities.architectures;
            let labels: Vec<_> = (architectures.iter())
                .map(|&a| model::architecture(a).to_owned())
                .collect();
            let position = architectures.iter().position(|&a| a == architecture);
            let row = combo(gettext("Architecture"), &labels, position.unwrap_or(0));
            self.selected(&row, true, move |this, index| {
                this.configure(|config| config.select(architectures[index], false));
            });
            group.add(&row);
            let chipsets = board.chipsets.clone();
            let labels: Vec<_> = chipsets
                .iter()
                .map(|&c| model::chipset(c).to_owned())
                .collect();
            let position = chipsets.iter().position(|&c| c == config.hardware.chipset);
            let row = combo(gettext("Chipset"), &labels, position.unwrap_or(0));
            self.selected(&row, true, move |this, index| {
                this.configure(|config| config.hardware.chipset = chipsets[index]);
            });
            group.add(&row);
            self.add(HARDWARE, &group);
        }

        let group = adw::PreferencesGroup::new();
        if config.supports_uefi() {
            let uefi = switch("UEFI", config.boot.uefi());
            uefi.set_sensitive(board.bios);
            self.active(&uefi, true, |this, active| {
                this.configure(|config| {
                    config.boot.firmware = if active {
                        Firmware::Uefi
                    } else {
                        Firmware::Bios
                    };
                });
            });
            let secure = switch(gettext("Secure Boot"), config.boot.secure_boot);
            secure.set_sensitive(config.boot.uefi());
            self.active(&secure, false, |this, active| {
                this.configure(|config| config.boot.secure_boot = active);
            });
            group.add(&uefi);
            group.add(&secure);
        }
        let tpm = switch("TPM", config.hardware.tpm);
        self.active(&tpm, false, |this, active| {
            this.configure(|config| config.hardware.tpm = active);
        });
        group.add(&tpm);
        self.add(HARDWARE, &group);

        let group = adw::PreferencesGroup::new();
        let display = expander(gettext("Display Adapter"), config.graphics.enabled);
        display.set_subtitle(gettext(
            "When turned off, the virtual machine won’t have a display.",
        ));
        self.expansion(&display, |this, enabled| {
            this.configure(|config| config.graphics.enabled = enabled);
        });
        let maximum = preset.graphics_max(config.svga3());
        let mut sizes = vec![None];
        let step = preset.graphics_step.max(graphics::STEP);
        sizes.extend((1..=maximum / step).map(|n| Some(n * step)));
        if let Some(memory) = config.graphics.memory
            && !sizes.contains(&Some(memory))
        {
            sizes.push(Some(memory));
        }
        let labels: Vec<_> = (sizes.iter())
            .map(|size| match size {
                None => gettext("Automatic").to_owned(),
                Some(mib) => size_label(u64::from(*mib) << 20),
            })
            .collect();
        let position = sizes
            .iter()
            .position(|&size| size == config.graphics.memory);
        let row = combo(gettext("Graphics Memory"), &labels, position.unwrap_or(0));
        self.selected(&row, false, move |this, index| {
            this.configure(|config| config.graphics.memory = sizes[index]);
        });
        display.add_row(&row);
        if config.supports_adapter_identity() {
            let identities = [graphics::Identity::Automatic, graphics::Identity::Thufur];
            let labels: Vec<_> = identities
                .iter()
                .map(|&i| model::identity(i).to_owned())
                .collect();
            let position = identities
                .iter()
                .position(|&i| i == config.graphics.identity);
            let row = combo(gettext("Adapter Identity"), &labels, position.unwrap_or(0));
            self.selected(&row, true, move |this, index| {
                this.configure(|config| config.graphics.identity = identities[index]);
            });
            display.add_row(&row);
        }
        group.add(&display);
        self.add(HARDWARE, &group);

        let group = adw::PreferencesGroup::new();
        let audio = expander(gettext("Audio"), config.audio.enabled);
        self.expansion(&audio, |this, enabled| {
            this.configure(|config| config.audio.enabled = enabled);
        });
        let cards = recommended_first(
            capabilities.recommended.sound_cards,
            capabilities.sound_cards,
        );
        let labels: Vec<_> = cards
            .iter()
            .map(|&c| model::sound_card(c).to_owned())
            .collect();
        let position = cards.iter().position(|&card| card == config.sound_card());
        let row = combo(gettext("Sound Card"), &labels, position.unwrap_or(0));
        self.selected(&row, true, move |this, index| {
            this.configure(|config| config.audio.model = Some(cards[index]));
        });
        audio.add_row(&row);
        if (capabilities.recording_sound_cards).contains(&config.sound_card()) {
            let row = adw::SwitchRow::builder()
                .title(gettext("Microphone"))
                .subtitle(gettext(
                    "The microphone turns on only while the virtual machine records.",
                ))
                .active(config.audio.input)
                .build();
            self.active(&row, false, |this, active| {
                this.configure(|config| config.audio.input = active);
            });
            audio.add_row(&row);
        }
        group.add(&audio);
        self.add(HARDWARE, &group);
    }

    /// The processor count and memory rows, within the preset's limits.
    fn processors(self: &Rc<Self>, cpus: u32, memory: u32) -> (adw::SpinRow, adw::SpinRow) {
        let preset = self.preset();
        let processors = spin(gettext("CPU"), cpus, 1, preset.cpu_max, 1);
        self.value(&processors, |this, cpus| {
            if this.quick.borrow().is_some() {
                this.choose(|quick| quick.cpus = cpus);
            } else {
                this.configure(|config| config.hardware.cpus = cpus);
            }
        });
        let memory = spin(
            gettext("Memory (MiB)"),
            memory,
            preset.memory_min,
            preset.memory_max,
            256,
        );
        self.value(&memory, |this, memory| {
            if this.quick.borrow().is_some() {
                this.choose(|quick| quick.memory = memory);
            } else {
                this.configure(|config| config.hardware.memory = memory);
            }
        });
        (processors, memory)
    }

    fn cancel(&self) {
        if !self.saving.get() {
            self.dialog.close();
            return;
        }
        let (Some(app), id) = (self.app.upgrade(), self.draft.borrow().config.id) else {
            return;
        };
        glib::spawn_future_local(async move {
            let _ = app.ask(Request::Cancel { id }).await;
        });
    }

    /// Saves the draft, or creates the machine, showing the copy's progress
    /// meanwhile; a new machine waits for the user to start it.
    fn save(self: &Rc<Self>) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        if self.saving.get() || !self.save.is_sensitive() {
            return;
        }
        let draft = self.draft.borrow().clone();
        let id = draft.config.id;
        self.saving.set(true);
        self.dialog.set_can_close(false);
        self.inputs
            .iter()
            .for_each(|input| input.set_sensitive(false));
        self.update();
        let activity = if draft.creating {
            gettext("Creating…")
        } else {
            gettext("Saving…")
        };
        self.banner.set_title(activity);
        self.banner.set_revealed(true);
        let progress = glib::timeout_add_local(Duration::from_millis(250), {
            let (app, banner) = (Rc::downgrade(&app), self.banner.clone());
            move || {
                if let Some(app) = app.upgrade()
                    && let Some(progress) = app.manager.library().transfers.remove(&id)
                    && progress.total > 0
                {
                    let percent = progress.done * 100 / progress.total;
                    banner.set_title(&format!("{activity} {percent}%"));
                }
                glib::ControlFlow::Continue
            }
        });
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            let answer = app.ask(draft.request()).await;
            progress.remove();
            this.saving.set(false);
            this.dialog.set_can_close(true);
            this.inputs
                .iter()
                .for_each(|input| input.set_sensitive(true));
            this.banner.set_revealed(false);
            this.update();
            app.state_changed();
            match answer {
                Ok(_) => {
                    if draft.creating {
                        app.library.select(&Key::Machine(id));
                    }
                    this.dialog.close();
                }
                Err(error) if error == CANCELLED => {}
                Err(error) => this.alert(&error),
            }
        });
    }

    fn alert(&self, error: &str) {
        let heading = if self.draft.borrow().creating {
            gettext("Unable to Create the Virtual Machine")
        } else {
            gettext("Unable to Save the Settings")
        };
        let alert = adw::AlertDialog::new(Some(heading), Some(error));
        alert.add_response("close", gettext("_Close"));
        alert.present(Some(&self.dialog));
    }
}

/// The settings' sections in a sidebar, each one's page beside it; a
/// narrow dialog shows one at a time.
struct Sections {
    list: gtk::ListBox,
    stack: gtk::Stack,
    content: adw::NavigationPage,
}

impl Sections {
    fn new(
        dialog: &adw::Dialog,
        cancel: &gtk::Button,
        save: &gtk::Button,
        banner: &adw::Banner,
        pages: &mut Vec<adw::PreferencesPage>,
    ) -> Self {
        let names = Self::names();
        let list = gtk::ListBox::builder()
            .css_classes(["navigation-sidebar"])
            .build();
        let stack = gtk::Stack::new();
        for (index, (label, icon)) in names.into_iter().enumerate() {
            let page = adw::PreferencesPage::new();
            if index == INTEGRATION {
                page.set_description(gettext(
                    "Requires Thufur Tools or compatible tools in the virtual machine.",
                ));
            }
            stack.add_child(&page);
            pages.push(page);
            let row = gtk::Box::builder()
                .spacing(12)
                .margin_top(6)
                .margin_bottom(6)
                .margin_start(6)
                .margin_end(6)
                .build();
            row.append(&gtk::Image::from_icon_name(icon));
            row.append(&gtk::Label::builder().label(label).xalign(0.0).build());
            list.append(&row);
        }
        // A narrow dialog opens on the list, whose header then needs a Save
        // of its own.
        let list_save = gtk::Button::builder()
            .label(save.label().unwrap_or_default())
            .use_underline(true)
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        list_save.add_css_class("suggested-action");
        save.bind_property("sensitive", &list_save, "sensitive")
            .sync_create()
            .build();
        let target = save.downgrade();
        list_save.connect_clicked(move |_| {
            if let Some(save) = target.upgrade() {
                save.emit_clicked();
            }
        });
        let sidebar_header = header();
        sidebar_header.pack_start(cancel);
        sidebar_header.pack_end(&list_save);
        let sidebar = adw::ToolbarView::new();
        sidebar.add_top_bar(&sidebar_header);
        sidebar.set_content(Some(
            &gtk::ScrolledWindow::builder()
                .child(&list)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .build(),
        ));
        let header = header();
        header.pack_end(save);
        let content = adw::NavigationPage::new(&toolbar(&header, banner, &stack), names[0].0);
        let split = adw::NavigationSplitView::builder()
            .sidebar(&adw::NavigationPage::new(&sidebar, &dialog.title()))
            .content(&content)
            .min_sidebar_width(180.0)
            .max_sidebar_width(220.0)
            .build();
        let narrow = adw::Breakpoint::new(
            adw::BreakpointCondition::parse("max-width: 560sp").expect("a valid condition"),
        );
        narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
        narrow.add_setter(&list_save, "visible", Some(&true.to_value()));
        dialog.add_breakpoint(narrow);
        dialog.set_content_width(760);
        dialog.set_content_height(560);
        dialog.set_width_request(360);
        dialog.set_height_request(294);
        dialog.set_child(Some(&split));
        let sections = Self {
            list,
            stack,
            content,
        };
        let (stack, content) = (sections.stack.clone(), sections.content.clone());
        sections.list.connect_row_activated(move |_, row| {
            let index = row.index() as usize;
            Self::show(&stack, &content, index);
            split.set_show_content(true);
        });
        sections
            .list
            .select_row(sections.list.row_at_index(0).as_ref());
        sections
    }

    fn names() -> [(&'static str, &'static str); 5] {
        [
            (gettext("General"), "preferences-system-symbolic"),
            (gettext("Hardware"), "computer-symbolic"),
            (gettext("Storage"), "drive-harddisk-symbolic"),
            (gettext("Network"), "network-wired-symbolic"),
            (gettext("Integration"), "emblem-shared-symbolic"),
        ]
    }

    fn show(stack: &gtk::Stack, content: &adw::NavigationPage, index: usize) {
        let pages = stack.pages();
        if let Some(page) = pages.item(index as u32).and_downcast::<gtk::StackPage>() {
            stack.set_visible_child(&page.child());
            content.set_title(Self::names()[index].0);
        }
    }

    /// Shows or hides the integration section, leaving it for the first
    /// when it hides while shown.
    fn show_integration(&self, shown: bool) {
        let Some(row) = self.list.row_at_index(INTEGRATION as i32) else {
            return;
        };
        row.set_visible(shown);
        if !shown && row.is_selected() {
            self.list
                .select_row(self.list.row_at_index(GENERAL as i32).as_ref());
            Self::show(&self.stack, &self.content, GENERAL);
        }
    }
}

/// A dialog's header bar, whose buttons are the dialog's own.
fn header() -> adw::HeaderBar {
    adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build()
}

fn toolbar(
    header: &adw::HeaderBar,
    banner: &adw::Banner,
    content: &impl IsA<gtk::Widget>,
) -> adw::ToolbarView {
    let view = adw::ToolbarView::new();
    view.add_top_bar(header);
    view.add_top_bar(banner);
    view.set_content(Some(content));
    view
}

fn entry(title: &str, text: &str) -> adw::EntryRow {
    adw::EntryRow::builder().title(title).text(text).build()
}

fn combo(title: &str, labels: &[String], selected: usize) -> adw::ComboRow {
    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
    adw::ComboRow::builder()
        .title(title)
        .model(&gtk::StringList::new(&labels))
        .selected(selected as u32)
        .build()
}

fn switch(title: &str, active: bool) -> adw::SwitchRow {
    adw::SwitchRow::builder()
        .title(title)
        .active(active)
        .build()
}

fn spin(title: &str, value: u32, min: u32, max: u32, step: u32) -> adw::SpinRow {
    let adjustment = gtk::Adjustment::new(
        f64::from(value),
        f64::from(min),
        f64::from(max.max(min)),
        f64::from(step),
        f64::from(step * 4),
        0.0,
    );
    adw::SpinRow::builder()
        .title(title)
        .adjustment(&adjustment)
        .snap_to_ticks(step > 1)
        .build()
}

/// A row of settings that a switch turns on, shown open while on.
fn expander(title: &str, enabled: bool) -> adw::ExpanderRow {
    adw::ExpanderRow::builder()
        .title(title)
        .show_enable_switch(true)
        .enable_expansion(enabled)
        .expanded(enabled)
        .build()
}

/// Marks an entry whose text cannot be used.
fn mark(row: &impl IsA<gtk::Widget>, valid: bool) {
    if valid {
        row.remove_css_class("error");
    } else {
        row.add_css_class("error");
    }
}

/// The models the guest has drivers for, then the others.
fn recommended_first<T: Copy + PartialEq>(recommended: &[T], all: &[T]) -> Vec<T> {
    let others = all.iter().filter(|model| !recommended.contains(model));
    recommended.iter().chain(others).copied().collect()
}

fn emulated(architecture: Architecture) -> Option<&'static str> {
    if architecture == Architecture::HOST
        || (architecture == Architecture::X86 && Architecture::HOST == Architecture::X86_64)
    {
        return None;
    }
    Some(gettext(
        "This virtual machine’s architecture differs from this computer’s, so it is emulated and runs more slowly.",
    ))
}

fn size_label(bytes: u64) -> String {
    glib::format_size_full(bytes, glib::FormatSizeFlags::IEC_UNITS).into()
}

/// What a disk of `mib` MiB reads as, in whole GiB as the size rows take
/// it.
fn gib(mib: u32) -> u32 {
    mib.div_ceil(1024)
}
