//! The console's drives and USB devices, changed while the machine runs.
use super::{Console, Message, Question};
use crate::{
    app::shared,
    dialog::paragraph,
    i18n::{tr, tr_f},
    icons::menu_item,
    layout::secondary,
    pick,
};
use serde::Deserialize;
use std::path::PathBuf;
use thufur_manager::{MachineView, Request, session::Status};
use uuid::Uuid;
use windows_reactor::*;

/// The session's answer to `Peripherals` and `ChangeMedia`.
#[derive(Clone, Deserialize, PartialEq)]
pub struct Peripherals {
    disks: Vec<Disk>,
    images: Vec<PathBuf>,
    floppies: Vec<PathBuf>,
}

#[derive(Clone, Deserialize, PartialEq)]
struct Disk {
    device: String,
    image: Option<PathBuf>,
    removable: bool,
}

/// What the user picked for a drive.
#[derive(Clone)]
pub enum Media {
    Image(PathBuf),
    /// An image of a floppy disk or a disc, to be chosen.
    Choose {
        floppy: bool,
    },
    Eject,
}

const FLOPPY: &str = "floppy";

fn file_name(path: &std::path::Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned()
}

impl Peripherals {
    fn removable(&self) -> impl Iterator<Item = &Disk> {
        self.disks.iter().filter(|disk| disk.removable)
    }

    fn images(&self, disk: &Disk) -> &[PathBuf] {
        if disk.device == FLOPPY {
            &self.floppies
        } else {
            &self.images
        }
    }

    /// The first optical drive, which takes the Thufur Tools image.
    pub fn optical(&self) -> Option<String> {
        let mut drives = self.removable().filter(|disk| disk.device != FLOPPY);
        drives.next().map(|disk| disk.device.clone())
    }

    /// The hard drives by name, then a menu for each drive that takes a
    /// disc or disk.
    pub fn menu(&self, enabled: bool) -> Vec<MenuItem> {
        let mut items: Vec<MenuItem> = (self.disks.iter().enumerate())
            .filter(|(_, disk)| !disk.removable)
            .map(|(index, disk)| {
                let name = disk.image.as_deref().map(file_name);
                let name = name.unwrap_or_else(|| disk.device.clone());
                MenuItem::disabled(format!("disk-{index}"), name)
            })
            .collect();
        for disk in self.removable() {
            if !items.is_empty() {
                items.push(MenuItem::separator(format!("before-{}", disk.device)));
            }
            let floppy = disk.device == FLOPPY;
            let item = |action: &str, label: &str| {
                menu_item(format!("{action}:{}", disk.device), label, enabled)
            };
            let mut choices: Vec<MenuItem> = (self.images(disk).iter().enumerate())
                .filter(|(_, image)| Some(*image) != disk.image.as_ref())
                .map(|(index, image)| item(&format!("image-{index}"), &file_name(image)))
                .collect();
            if !choices.is_empty() {
                choices.push(MenuItem::separator("images"));
            }
            choices.push(item(
                "insert",
                if floppy {
                    tr("InsertFloppy")
                } else {
                    tr("InsertDisc")
                },
            ));
            choices.extend(
                disk.image
                    .as_deref()
                    .map(|image| item("eject", &tr_f("EjectName", &[("name", &file_name(image))]))),
            );
            let label = if floppy {
                tr("FactFloppyDrive")
            } else {
                tr("FactDvdDrive")
            };
            items.push(MenuItem::submenu(disk.device.clone(), label, choices));
        }
        items
    }

    /// The drive and what is to become of it that a menu item's `key` names.
    pub fn picked(&self, key: &str) -> Option<(String, Media)> {
        let (action, device) = key.split_once(':')?;
        let disk = self.removable().find(|disk| disk.device == device)?;
        let media = match action {
            "insert" => Media::Choose {
                floppy: device == FLOPPY,
            },
            "eject" => Media::Eject,
            _ => {
                let index: usize = action.strip_prefix("image-")?.parse().ok()?;
                Media::Image(self.images(disk).get(index)?.clone())
            }
        };
        Some((device.to_owned(), media))
    }
}

impl Console {
    /// Asks the session what its drives hold, since the guest may have
    /// ejected a disc.
    pub(super) fn refresh(&mut self, context: &ComponentContext<Self>) {
        let changeable = self.view.as_ref().is_some_and(changeable);
        if changeable && !std::mem::replace(&mut self.asking, true) {
            let id = self.id;
            let _ = context.spawn_background(move |_| {
                let answer = shared().manager.request(Request::Peripherals { id });
                Message::Drives(answer.ok().and_then(|a| serde_json::from_value(a).ok()))
            });
        }
    }

    pub(super) fn change_media(
        &self,
        device: String,
        image: Option<PathBuf>,
        context: &ComponentContext<Self>,
    ) {
        let id = self.id;
        let _ = context.spawn_background(move |_| {
            let request = Request::ChangeMedia { id, device, image };
            match shared().manager.request(request) {
                Ok(answer) => Message::Drives(serde_json::from_value(answer).ok()),
                Err(error) => Message::Failed(error),
            }
        });
    }

    pub(super) fn insert_tools(&self, context: &ComponentContext<Self>) {
        let drive = self.drives.as_ref().and_then(Peripherals::optical);
        if let (Some(drive), Some(image)) = (drive, shared().tools.clone()) {
            self.change_media(drive, Some(image), context);
        }
    }

    pub(super) fn chosen(&mut self, key: &str, context: &ComponentContext<Self>) {
        match key {
            "folders" => {
                let sharing = self.view.as_ref().map(|v| v.machine.config.sharing.clone());
                self.question = sharing.map(Question::Folders);
            }
            "install-tools" => self.question = Some(Question::InstallTools),
            "update-tools" => self.insert_tools(context),
            _ => {
                let picked = self.drives.as_ref().and_then(|drives| drives.picked(key));
                match picked {
                    Some((device, Media::Image(image))) => {
                        self.change_media(device, Some(image), context);
                    }
                    Some((device, Media::Eject)) => self.change_media(device, None, context),
                    Some((device, Media::Choose { floppy })) => choose(device, floppy, context),
                    None => {}
                }
            }
        }
    }
}

/// Asks for an image to insert into the drive `device`.
fn choose(device: String, floppy: bool, context: &ComponentContext<Console>) {
    let _ = context.run_window(move |window| {
        let (title, kind, suffixes): (_, _, &[&str]) = if floppy {
            (
                tr("InsertFloppy"),
                tr("FloppyDisk"),
                &["img", "ima", "flp", "vfd"],
            )
        } else {
            (tr("InsertDisc"), tr("DiskImages"), &["iso"])
        };
        let chosen = pick::files(window.as_raw(), title, (kind, suffixes), false);
        match chosen.into_iter().next() {
            Some(image) => Message::Insert(device, image),
            None => Message::Nothing,
        }
    });
}

/// Whether the machine's devices can change now.
pub fn changeable(view: &MachineView) -> bool {
    matches!(view.state.status, Status::Running | Status::Paused) && !view.state.ves_ready
}

/// This PC's USB devices with the machine each is on, and those this machine
/// still holds after this PC lost them.
fn usb_devices(view: &MachineView) -> Vec<(u64, String, Option<Uuid>)> {
    let machines = shared().manager.views();
    let mut devices: Vec<(u64, String, Option<Uuid>)> = (shared().usb.lock().unwrap().iter())
        .map(|device| {
            let holds = |other: &&MachineView| other.state.usb.iter().any(|h| h.id == device.id);
            let holder = machines.iter().find(holds).map(|m| m.machine.config.id);
            (device.id, device.name.clone(), holder)
        })
        .collect();
    for held in &view.state.usb {
        if !devices.iter().any(|(device, ..)| *device == held.id) {
            devices.push((held.id, held.name.clone(), Some(view.machine.config.id)));
        }
    }
    devices
}

/// What gives the machine `device`, or takes it off.
pub fn toggle_usb(view: &MachineView, device: u64) -> Option<Request> {
    let id = view.machine.config.id;
    if view.state.usb.iter().any(|held| held.id == device) {
        return Some(Request::UsbDetach { id, device });
    }
    let devices = shared().usb.lock().unwrap();
    let found = devices.iter().find(|known| known.id == device)?;
    Some(Request::UsbAttach {
        id,
        device,
        name: found.name.clone(),
        accessory: found.accessory.clone(),
    })
}

/// The devices, each checked while it is on this machine; one on another is
/// left to that one. A check box shows a click at once, so `failures` makes
/// it anew once a device could not change hands.
pub fn usb(view: &MachineView, failures: usize, context: &ViewContext<Console>) -> View {
    let id = view.machine.config.id;
    let devices = usb_devices(view);
    let heading = if devices.is_empty() {
        tr("NoUsbDevices")
    } else {
        tr("UsbDevices")
    };
    let heading = TextBlock::new()
        .text(heading)
        .font_weight(FontWeight::SEMI_BOLD);
    let mut children = vec![keyed("heading", heading)];
    children.extend(devices.into_iter().map(|(device, name, holder)| {
        let mine = holder == Some(id);
        let choice = CheckBox::new()
            .content(paragraph(&name))
            .is_checked(mine)
            .is_enabled(changeable(view) && (mine || holder.is_none()))
            .on_click(context.message(Message::Usb(device)));
        keyed(format!("{device}:{failures}"), choice)
    }));
    let hint = secondary(tr("UsbDevicesHint")).text_wrapping(TextWrapping::Wrap);
    children.push(keyed("hint", hint));
    StackPanel::new()
        .spacing(8.0)
        .width(280.0)
        .keyed_children(children)
        .into()
}
