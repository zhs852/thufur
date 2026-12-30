use crate::{app::shared, i18n::tr_f};
use std::{
    collections::HashSet,
    ffi::c_void,
    hash::{DefaultHasher, Hash, Hasher},
    os::windows::io::AsRawHandle,
    ptr::{null, null_mut},
    sync::{OnceLock, mpsc},
    time::Duration,
};
use thufur_helper::usb::{self, children, list, split, strings, text};
use thufur_manager::{Request, UsbAccessory};
use uuid::Uuid;
use windows::core::HSTRING;
use windows_sys::Win32::{
    Devices::{
        DeviceAndDriverInstallation::{
            CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT,
            CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_ListW, CM_LOCATE_DEVNODE_NORMAL,
            CM_Locate_DevNodeW, CM_NOTIFY_ACTION, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER,
            CM_NOTIFY_FILTER_FLAG_ALL_INTERFACE_CLASSES, CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
            CM_Open_DevNode_Key, CM_REGISTRY_HARDWARE, CM_Register_Notification, CR_SUCCESS,
            HCMNOTIFICATION, RegDisposition_OpenExisting,
        },
        Properties::{
            DEVPKEY_Device_BusReportedDeviceDesc, DEVPKEY_Device_Class,
            DEVPKEY_Device_CompatibleIds, DEVPKEY_Device_Service,
        },
        Usb::{
            IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX, USB_NODE_CONNECTION_INFORMATION_EX,
            UsbFullSpeed, UsbHighSpeed, UsbLowSpeed,
        },
    },
    Foundation::{ERROR_BUSY, ERROR_SUCCESS},
    System::{
        IO::DeviceIoControl,
        Registry::{HKEY, KEY_READ, RRF_RT_REG_MULTI_SZ, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW},
    },
};

const SETTLE: Duration = Duration::from_millis(500);

#[derive(Default)]
pub struct Recovery {
    pub left: Vec<UsbAccessory>,
    pub restoring: HashSet<u64>,
}

static CHANGES: OnceLock<mpsc::Sender<Option<u64>>> = OnceLock::new();

pub fn start() {
    let (changed, changes) = mpsc::channel();
    CHANGES.set(changed).unwrap();
    let filter = CM_NOTIFY_FILTER {
        cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
        Flags: CM_NOTIFY_FILTER_FLAG_ALL_INTERFACE_CLASSES,
        FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
        ..Default::default()
    };
    // SAFETY: The filter lives through the call and the callback needs no context.
    unsafe {
        CM_Register_Notification(&filter, null_mut(), Some(notified), &mut null_mut());
    }
    std::thread::spawn(move || {
        let mut event = None;
        loop {
            std::thread::sleep(SETTLE);
            // A scan that overlaps a restore can see its temporary lock or a
            // missing interface. Only a subsequent scan may retire the request.
            let finished: Vec<_> = std::iter::once(event)
                .chain(changes.try_iter())
                .flatten()
                .collect();
            let devices = scan();
            let (pending_changed, held) = recover(&devices, &finished);
            let mut known = shared().usb.lock().unwrap();
            let devices_changed = *known != devices;
            if devices_changed {
                known.clone_from(&devices);
            }
            drop(known);
            if devices_changed {
                let _ = shared().manager.request(Request::UsbDevices {
                    devices: devices.clone(),
                });
            }
            if devices_changed || pending_changed {
                shared().notify(false);
            }
            // A helper can exit without a device notification.
            event = if held.is_empty() {
                changes.recv().unwrap()
            } else {
                loop {
                    match changes.recv_timeout(Duration::from_secs(2)) {
                        Ok(event) => break event,
                        Err(_) if held.iter().any(|&(instance, id)| !in_use(instance, id)) => {
                            break None;
                        }
                        Err(_) => {}
                    }
                }
            };
        }
    });
}

unsafe extern "system" fn notified(
    _: HCMNOTIFICATION,
    _: *const c_void,
    _: CM_NOTIFY_ACTION,
    _: *const CM_NOTIFY_EVENT_DATA,
    _: u32,
) -> u32 {
    let _ = CHANGES.get().unwrap().send(None);
    ERROR_SUCCESS
}

fn scan() -> Vec<UsbAccessory> {
    let enumerator = HSTRING::from("USB");
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    // SAFETY: The filter ends in a nul, and the buffer is of the length given.
    let ids = list(
        |length| unsafe { CM_Get_Device_ID_List_SizeW(length, enumerator.as_ptr(), flags) },
        |buffer, length| unsafe {
            CM_Get_Device_ID_ListW(enumerator.as_ptr(), buffer, length, flags)
        },
    );
    ids.iter().filter_map(|id| device(id)).collect()
}

fn device(id: &str) -> Option<UsbAccessory> {
    let (vendor, product) = numbers(id)?;
    let node = node(id)?;
    if kept(node) {
        return None;
    }
    // Its own setup may have chosen WinUSB, which then stays.
    let path = (text(node, &DEVPKEY_Device_Service))
        .filter(|service| {
            service.eq_ignore_ascii_case("WinUSB")
                && usb::interfaces(&usb::INTERFACE, id).is_empty()
        })
        .and_then(|_| interface(node, id));
    let name = text(node, &DEVPKEY_Device_BusReportedDeviceDesc).unwrap_or_else(|| {
        tr_f(
            "UsbDevice",
            &[
                ("vendor", &format!("{vendor:04X}")),
                ("product", &format!("{product:04X}")),
            ],
        )
    });
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    Some(UsbAccessory {
        id: hasher.finish(),
        name,
        vendor,
        product,
        speed: speed(node).unwrap_or("full").into(),
        accessory: path.unwrap_or_else(|| id.to_owned()).into_bytes(),
    })
}

fn kept(node: u32) -> bool {
    let kinds = strings(node, &DEVPKEY_Device_CompatibleIds);
    kinds.iter().any(|id| {
        let id = id.to_ascii_uppercase();
        id.starts_with(r"USB\USB") || id.starts_with(r"USB\CLASS_09")
    }) || text(node, &DEVPKEY_Device_Class)
        .is_some_and(|class| matches!(&*class, "Keyboard" | "Mouse"))
        || children(node).any(kept)
}

fn in_use(instance: &str, id: u64) -> bool {
    // The VMM can keep using the device after its helper exits.
    usb::lent(instance)
        || shared()
            .manager
            .views()
            .iter()
            .any(|view| view.state.usb.iter().any(|d| d.id == id))
}

fn recover<'a>(devices: &'a [UsbAccessory], finished: &[u64]) -> (bool, Vec<(&'a str, u64)>) {
    let mut left = Vec::new();
    let mut held = Vec::new();
    for device in devices {
        let Ok(instance) = std::str::from_utf8(&device.accessory) else {
            continue;
        };
        if !instance.starts_with(r"USB\") || usb::interfaces(&usb::INTERFACE, instance).is_empty() {
            continue;
        }
        if in_use(instance, device.id) {
            held.push((instance, device.id));
            continue;
        }
        // Unrelated device notifications must not retry a failed restore.
        let pending = shared()
            .recovery
            .lock()
            .unwrap()
            .left
            .iter()
            .any(|d| d.id == device.id);
        if pending || usb::restore(instance).is_err() {
            left.push(device.clone());
        }
    }
    let mut recovery = shared().recovery.lock().unwrap();
    for id in finished {
        recovery.restoring.remove(id);
    }
    for (index, device) in recovery.left.iter().enumerate() {
        if recovery.restoring.contains(&device.id) && !left.iter().any(|d| d.id == device.id) {
            left.insert(index.min(left.len()), device.clone());
        }
    }
    let changed = !finished.is_empty() || recovery.left != left;
    recovery.left = left;
    (changed, held)
}

pub fn restore(id: u64) -> Result<(), String> {
    let instance = {
        let mut recovery = shared().recovery.lock().unwrap();
        let Some(device) = recovery.left.iter().find(|d| d.id == id) else {
            return Ok(());
        };
        let instance = String::from_utf8(device.accessory.clone()).map_err(|e| e.to_string())?;
        if !recovery.restoring.insert(id) {
            return Ok(());
        }
        instance
    };
    shared().notify(false);
    let result = if in_use(&instance, id) {
        Err(std::io::Error::from_raw_os_error(ERROR_BUSY as i32))
    } else {
        usb::restore_elevated(&instance)
    };
    let _ = CHANGES.get().unwrap().send(Some(id));
    result.map_err(|e| e.to_string())
}

/// The vendor and product of a whole device; an interface of a composite
/// one, which WinUSB may drive alone, has none.
fn numbers(id: &str) -> Option<(u16, u16)> {
    let id = id.to_ascii_uppercase();
    let numbers = id.strip_prefix(r"USB\VID_")?.split('\\').next()?;
    let (vendor, product) = numbers.split_once("&PID_")?;
    let hex = |text| u16::from_str_radix(text, 16).ok();
    Some((hex(vendor)?, hex(product)?))
}

fn interface(node: u32, id: &str) -> Option<String> {
    let mut key: HKEY = null_mut();
    // SAFETY: The key is this call's to return and closes once below.
    let opened = unsafe {
        CM_Open_DevNode_Key(
            node,
            KEY_READ,
            0,
            RegDisposition_OpenExisting,
            &mut key,
            CM_REGISTRY_HARDWARE,
        )
    };
    if opened != CR_SUCCESS {
        return None;
    }
    let guids = ["DeviceInterfaceGUIDs", "DeviceInterfaceGUID"].map(|name| {
        let mut guids = [0u16; 512];
        // SAFETY: The name ends in a nul and the buffer is of the size given.
        let read = unsafe {
            RegGetValueW(
                key,
                null(),
                HSTRING::from(name).as_ptr(),
                RRF_RT_REG_MULTI_SZ | RRF_RT_REG_SZ,
                null_mut(),
                guids.as_mut_ptr().cast(),
                &mut (size_of_val(&guids) as u32),
            )
        };
        if read == ERROR_SUCCESS {
            split(&guids)
        } else {
            Vec::new()
        }
    });
    // SAFETY: The key was opened above.
    unsafe { RegCloseKey(key) };
    guids.concat().iter().find_map(|guid| {
        let guid = (Uuid::parse_str(guid).ok()).filter(|guid| *guid != usb::INTERFACE)?;
        usb::interfaces(&guid, id).pop()
    })
}

/// The device's speed, which only the hub it is on tells without opening it.
#[expect(non_upper_case_globals, reason = "the bindings' names")]
fn speed(device: u32) -> Option<&'static str> {
    let (hub, port) = usb::hub(device)?;
    let mut information = USB_NODE_CONNECTION_INFORMATION_EX {
        ConnectionIndex: port,
        ..Default::default()
    };
    let size = size_of_val(&information) as u32;
    let information_at = (&raw mut information).cast();
    // SAFETY: The hub reads and writes the structure of the size given.
    let answered = unsafe {
        DeviceIoControl(
            hub.as_raw_handle(),
            IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX,
            information_at,
            size,
            information_at,
            size,
            &mut 0,
            null_mut(),
        )
    };
    (answered != 0).then(|| match i32::from(information.Speed) {
        UsbLowSpeed => "low",
        UsbFullSpeed => "full",
        UsbHighSpeed => "high",
        _ => "super",
    })
}

fn node(id: &str) -> Option<u32> {
    let mut node = 0;
    let id = HSTRING::from(id);
    // SAFETY: The name ends in a nul and outlives the call.
    let found = unsafe { CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) };
    (found == CR_SUCCESS).then_some(node)
}
