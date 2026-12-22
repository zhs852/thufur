//! Making a machine: Quick Setup, which installs from an image the user
//! chooses on the preset's hardware, or Custom Setup, which opens every
//! setting; and Quick Setup's page.
use super::{Editor, GENERAL, combo, emulated, gib, spin};
use crate::{
    app::App,
    draft::{Draft, Presets, Selected, Selection, System},
    i18n::gettext,
    model,
};
use adw::prelude::*;
use gtk::glib;
use std::{path::PathBuf, rc::Rc};
use thufur_manager::{
    Request,
    config::{Architecture, Capabilities, Guest},
};

/// The images Quick Setup installs from.
pub const IMAGES: [&str; 8] = ["iso", "qcow2", "vmdk", "vhd", "vhdx", "vdi", "img", "raw"];

/// Quick Setup's choices, from which it makes the machine anew when one
/// changes.
pub struct Quick {
    file: PathBuf,
    /// The disc's name in the machine, or none for a disk image.
    disc: Option<String>,
    pub guest: Guest,
    pub architecture: Architecture,
    pub cpus: u32,
    pub memory: u32,
    /// The new disk's size in MiB.
    pub disk_size: Option<u32>,
}

impl Quick {
    /// Takes what the disc installs, Other when it does not tell, and the
    /// preset's processors, memory and disk size; Other, which has no
    /// machine of its own, takes Windows's.
    fn new(presets: &Presets, file: PathBuf, disc: Option<String>, system: Option<System>) -> Self {
        let guest = system
            .as_ref()
            .and_then(|system| system.guest)
            .unwrap_or(Guest::Other);
        let architecture = (system.as_ref())
            .and_then(|system| system.architectures.first().copied())
            .unwrap_or(Architecture::HOST);
        let hardware = presets.config(guest).hardware;
        Self {
            file,
            disc,
            guest,
            architecture,
            cpus: hardware.cpus,
            memory: hardware.memory,
            disk_size: (presets.get(guest).disk_default_mib)
                .or(presets.get(Guest::Windows).disk_default_mib),
        }
    }

    /// The system's architectures, the host's own first.
    fn architectures(&self) -> Vec<Architecture> {
        let offered = Capabilities::for_guest(self.guest).architectures;
        Architecture::RUNNABLE
            .iter()
            .copied()
            .filter(|architecture| offered.contains(architecture))
            .collect()
    }

    fn effective_architecture(&self) -> Architecture {
        let architectures = self.architectures();
        if architectures.contains(&self.architecture) {
            self.architecture
        } else {
            architectures.first().copied().unwrap_or(Architecture::HOST)
        }
    }

    /// The preset's machine on the chosen system and architecture, a
    /// 64-bit one booting from UEFI and x86 from BIOS, that installs from
    /// the disc onto a new disk, or has the disk image as its disk.
    fn draft(&self, presets: &Presets) -> Draft {
        let preset = presets.get(self.guest);
        let mut config = presets.config(self.guest);
        if self.guest != Guest::BlackBerry10 {
            let architecture = self.effective_architecture();
            config.select(architecture, architecture != Architecture::X86);
        }
        let hardware = &mut config.hardware;
        hardware.cpus = self.cpus.clamp(1, preset.cpu_max);
        hardware.memory = self.memory.clamp(preset.memory_min, preset.memory_max);
        let mut draft = Draft::new(config, true, self.disk_size);
        let files = [self.file.clone()];
        match &self.disc {
            Some(disc) => {
                let image = Selected {
                    index: 0,
                    name: disc.clone(),
                    system: None,
                };
                draft.add(&files, &[], &[image], &[]);
            }
            None => {
                draft.media.retain(|medium| !medium.is_disk());
                draft.add(&files, &[0], &[], &[]);
            }
        }
        draft
    }
}

/// Asks how to make a new machine.
pub fn new_machine(app: &Rc<App>) {
    let page = adw::PreferencesPage::new();
    let group = adw::PreferencesGroup::new();
    let dialog = adw::Dialog::builder()
        .title(gettext("New Virtual Machine"))
        .content_width(420)
        .build();
    let choices = [
        (
            gettext("Quick Setup"),
            gettext("Choose an installation image, and Thufur does the rest."),
            true,
        ),
        (
            gettext("Custom Setup"),
            gettext("Choose the hardware, storage, and devices yourself."),
            false,
        ),
    ];
    for (title, subtitle, quick) in choices {
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(subtitle)
            .activatable(true)
            .build();
        row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let (app, dialog) = (Rc::downgrade(app), dialog.downgrade());
        row.connect_activated(move |_| {
            let (Some(app), Some(dialog)) = (app.upgrade(), dialog.upgrade()) else {
                return;
            };
            dialog.close();
            if quick {
                choose_image(&app);
            } else {
                Editor::custom(&app);
            }
        });
        group.add(&row);
    }
    page.add(&group);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    dialog.set_child(Some(&view));
    dialog.present(Some(&app.library.window));
}

/// Lets the user choose an installation image for Quick Setup.
fn choose_image(app: &Rc<App>) {
    let chooser = crate::dialogs::image_chooser(
        gettext("Quick Setup"),
        gettext("Installation Images"),
        &IMAGES,
    );
    let app = Rc::clone(app);
    glib::spawn_future_local(async move {
        let chosen = chooser.open_future(Some(&app.library.window)).await;
        if let Some(file) = chosen.ok().and_then(|file| file.path()) {
            set_up(&app, file);
        }
    });
}

/// Opens Quick Setup on what the image `file` holds.
pub fn set_up(app: &Rc<App>, file: PathBuf) {
    let app = Rc::clone(app);
    glib::spawn_future_local(async move {
        let request = Request::InspectMedia {
            paths: vec![file.clone()],
            images: Vec::new(),
            floppies: Vec::new(),
        };
        let selection = app.ask(request).await.and_then(|answer| {
            serde_json::from_value::<Selection>(answer).map_err(|e| e.to_string())
        });
        let (disc, system) = match selection {
            Ok(selection) => match selection.images.into_iter().next() {
                Some(image) => (Some(image.name), image.system),
                None => (None, None),
            },
            Err(error) => return app.library.alert(&error),
        };
        Editor::load(&app, move |presets| {
            let quick = Quick::new(&presets, file, disc, system);
            (quick.draft(&presets), presets, Some(quick))
        });
    });
}

impl Editor {
    /// Runs `change` on Quick Setup's choices, then makes the machine
    /// anew, keeping the name and account typed.
    pub(super) fn choose(&self, change: impl FnOnce(&mut Quick)) {
        let mut quick = self.quick.borrow_mut();
        let Some(quick) = quick.as_mut() else {
            return;
        };
        change(quick);
        let mut draft = quick.draft(&self.presets);
        let old = self.draft.borrow();
        draft.config.name = old.config.name.clone();
        draft.account = old.account.clone();
        drop(old);
        *self.draft.borrow_mut() = draft;
    }

    pub(super) fn quick_page(self: &Rc<Self>) {
        let quick = self.quick.borrow();
        let Some(quick) = quick.as_ref() else {
            return;
        };
        let draft = self.draft.borrow();
        let group = adw::PreferencesGroup::new();
        let name = quick.file.file_name().unwrap_or_default().to_string_lossy();
        let image = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&name))
            .subtitle(if quick.disc.is_some() {
                gettext("CD/DVD")
            } else {
                gettext("Disk")
            })
            .title_lines(1)
            .build();
        let icon = if quick.disc.is_some() {
            "media-optical-symbolic"
        } else {
            "drive-harddisk-symbolic"
        };
        image.add_prefix(&gtk::Image::from_icon_name(icon));
        group.add(&image);
        let name = super::entry(gettext("Name"), &draft.config.name);
        self.text(&name, |this, text| {
            this.draft.borrow_mut().config.name = text
        });
        group.add(&name);
        self.add(GENERAL, &group);

        let group = adw::PreferencesGroup::new();
        group.add(&self.guest_row(quick.guest));
        let architecture = quick.effective_architecture();
        let architectures = quick.architectures();
        if architectures.len() > 1 {
            let labels: Vec<_> = (architectures.iter())
                .map(|&a| model::architecture(a).to_owned())
                .collect();
            let position = architectures.iter().position(|&a| a == architecture);
            let row = combo(gettext("Architecture"), &labels, position.unwrap_or(0));
            self.selected(&row, true, move |this, index| {
                this.choose(|quick| quick.architecture = architectures[index]);
            });
            group.add(&row);
        }
        if quick.guest == Guest::BlackBerry10 {
            group.set_description(Some(gettext(
                "Use Custom Setup to create a virtual machine for this operating system.",
            )));
        } else {
            group.set_description(emulated(architecture));
        }
        self.add(GENERAL, &group);

        let group = adw::PreferencesGroup::new();
        let hardware = &draft.config.hardware;
        let (cpus, memory) = self.processors(hardware.cpus, hardware.memory);
        group.add(&cpus);
        group.add(&memory);
        if draft.has_new_disk() {
            let preset = self.preset();
            let size = spin(
                gettext("Disk Size (GiB)"),
                gib(quick.disk_size.unwrap_or(20 << 10)),
                gib(preset.disk_min_mib).max(1),
                preset.disk_max_mib / 1024,
                1,
            );
            self.value(&size, |this, size| {
                this.choose(|quick| quick.disk_size = Some(size << 10));
            });
            group.add(&size);
        }
        self.add(GENERAL, &group);
        if quick.guest == Guest::Windows {
            let group = self.account(&draft);
            self.add(GENERAL, &group);
        }
    }
}
