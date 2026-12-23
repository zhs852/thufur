//! The USB devices of this PC that a machine can take, listed again whenever
//! a device comes or goes and shared with the manager for its agents.
use crate::{app::shared, i18n::tr_f};
use std::{
    ffi::c_void,
    hash::{DefaultHasher, Hash, Hasher},
    os::windows::io::AsRawHandle,
    ptr::{null, null_mut},
    sync::mpsc,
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
    Foundation::ERROR_SUCCESS,
    System::{
        IO::DeviceIoControl,
        Registry::{HKEY, KEY_READ, RRF_RT_REG_MULTI_SZ, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW},
    },
};

/// How long the devices settle before they are listed again.
const SETTLE: Duration = Duration::from_millis(500);

/// Lists the devices now and as they change, until the app ends.
pub fn start() {
    let (changed, changes) = mpsc::channel::<()>();
    let filter = CM_NOTIFY_FILTER {
        cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
        Flags: CM_NOTIFY_FILTER_FLAG_ALL_INTERFACE_CLASSES,
        FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
        ..Default::default()
    };
    let context = Box::into_raw(Box::new(changed.clone()));
    // SAFETY: The callback's context lives as long as the registration,
    // which nothing ends.
    unsafe {
        CM_Register_Notification(&filter, context.cast(), Some(notified), &mut null_mut());
    }
    let _ = changed.send(());
    std::thread::spawn(move || {
        while changes.recv().is_ok() {
            std::thread::sleep(SETTLE);
            while changes.try_recv().is_ok() {}
            let devices = scan();
            let left: Vec<_> = devices.iter().filter(|d| left(d)).cloned().collect();
            let gone = std::mem::replace(&mut *shared().usb_left.lock().unwrap(), left.clone());
            let known = std::mem::replace(&mut *shared().usb.lock().unwrap(), devices.clone());
            if known != devices {
                let _ = shared().manager.request(Request::UsbDevices {
                    devices: devices.clone(),
                });
            }
            if known != devices || gone != left {
                shared().notify(false);
            }
        }
    });
}

unsafe extern "system" fn notified(
    _: HCMNOTIFICATION,
    context: *const c_void,
    _: CM_NOTIFY_ACTION,
    _: *const CM_NOTIFY_EVENT_DATA,
    _: u32,
) -> u32 {
    // SAFETY: `start` leaves the context to the registration.
    let changed = unsafe { &*context.cast::<mpsc::Sender<()>>() };
    let _ = changed.send(());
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
        .filter(|service| service.eq_ignore_ascii_case("WinUSB"))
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

/// Whether this PC keeps the device: a hub, or a keyboard or mouse.
fn kept(node: u32) -> bool {
    let kinds = strings(node, &DEVPKEY_Device_CompatibleIds);
    kinds.iter().any(|id| {
        let id = id.to_ascii_uppercase();
        id.starts_with(r"USB\USB") || id.starts_with(r"USB\CLASS_09")
    }) || text(node, &DEVPKEY_Device_Class)
        .is_some_and(|class| matches!(&*class, "Keyboard" | "Mouse"))
        || children(node).any(kept)
}

/// Whether a machine that had the device ended without giving it back, as
/// when this PC lost power.
fn left(device: &UsbAccessory) -> bool {
    std::str::from_utf8(&device.accessory)
        .is_ok_and(|id| !usb::interfaces(&usb::INTERFACE, id).is_empty() && !usb::lent(id))
}

/// Gives this PC its device back, as letting go of a loan does.
pub fn restore(device: &UsbAccessory) -> Result<(), String> {
    let id = std::str::from_utf8(&device.accessory).map_err(|e| e.to_string())?;
    usb::lend(id).map(drop).map_err(|e| e.to_string())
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

/// The path of the interface that the device's own WinUSB setup registers.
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
