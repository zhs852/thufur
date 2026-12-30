use crate::{app::App, i18n::gettext_f};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::RefCell,
    fs,
    path::Path,
    rc::{Rc, Weak},
    time::Duration,
};
use thufur_manager::{Request, UsbAccessory};

/// How long the nodes may keep changing before the devices are read again,
/// since a device's attributes come after its node.
const SETTLE: Duration = Duration::from_millis(300);

#[derive(Default)]
pub struct Devices {
    pub list: RefCell<Vec<UsbAccessory>>,
    monitors: RefCell<Vec<gio::FileMonitor>>,
    pending: RefCell<Option<glib::SourceId>>,
}

impl Devices {
    pub fn start(&self, app: &Rc<App>) {
        self.watch(&Rc::downgrade(app));
        self.update(app);
    }

    /// Watches the usbfs directory and each bus's, since a new bus adds a
    /// directory and a new device a node in its bus's.
    fn watch(&self, app: &Weak<App>) {
        let root = Path::new("/dev/bus/usb");
        let mut directories = vec![root.to_path_buf()];
        if let Ok(entries) = fs::read_dir(root) {
            directories.extend(entries.filter_map(|entry| Some(entry.ok()?.path())));
        }
        let mut monitors = self.monitors.borrow_mut();
        monitors.clear();
        for directory in directories {
            let monitor = gio::File::for_path(&directory)
                .monitor_directory(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE);
            let Ok(monitor) = monitor else { continue };
            let app = app.clone();
            monitor.connect_changed(move |_, _, _, _| {
                if let Some(app) = app.upgrade() {
                    app.usb.changed(&app);
                }
            });
            monitors.push(monitor);
        }
    }

    fn changed(&self, app: &Rc<App>) {
        if let Some(pending) = self.pending.take() {
            pending.remove();
        }
        let weak = Rc::downgrade(app);
        let source = glib::timeout_add_local_once(SETTLE, move || {
            if let Some(app) = weak.upgrade() {
                app.usb.pending.take();
                app.usb.watch(&weak);
                app.usb.update(&app);
            }
        });
        self.pending.replace(Some(source));
    }

    fn update(&self, app: &Rc<App>) {
        let devices = scan();
        if *self.list.borrow() == devices {
            return;
        }
        self.list.replace(devices.clone());
        let app = Rc::clone(app);
        glib::spawn_future_local(async move {
            let _ = app.ask(Request::UsbDevices { devices }).await;
            app.state_changed();
        });
    }
}

pub fn scan() -> Vec<UsbAccessory> {
    let Ok(entries) = fs::read_dir("/sys/bus/usb/devices") else {
        return Vec::new();
    };
    let mut devices: Vec<UsbAccessory> = entries
        .filter_map(|entry| device(&entry.ok()?.path()))
        .collect();
    devices.sort_by_key(|device| device.id);
    devices
}

fn device(path: &Path) -> Option<UsbAccessory> {
    let read = |name: &str| {
        fs::read_to_string(path.join(name))
            .ok()
            .map(|text| text.trim().to_owned())
    };
    let hex = |name: &str| u16::from_str_radix(&read(name)?, 16).ok();
    // Interfaces have no device class, and hubs carry the others.
    if read("bDeviceClass")? == "09" {
        return None;
    }
    let bus: u16 = read("busnum")?.parse().ok()?;
    let address: u16 = read("devnum")?.parse().ok()?;
    let (vendor, product) = (hex("idVendor")?, hex("idProduct")?);
    let speed = match read("speed")?.as_str() {
        "1.5" => "low",
        "12" => "full",
        "480" => "high",
        _ => "super",
    };
    let name = read("product")
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| {
            gettext_f(
                "USB Device {vendor}:{product}",
                &[
                    ("vendor", &format!("{vendor:04x}")),
                    ("product", &format!("{product:04x}")),
                ],
            )
        });
    Some(UsbAccessory {
        id: u64::from(bus) << 16 | u64::from(address),
        name,
        vendor,
        product,
        speed: speed.into(),
        accessory: format!("/dev/bus/usb/{bus:03}/{address:03}").into_bytes(),
    })
}
