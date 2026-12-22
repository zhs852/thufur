//! The USB devices of this PC that a machine can take, which are those on
//! WinUSB, listed again whenever a device comes or goes and shared with the
//! manager for its agents.
use crate::{app::shared, i18n::tr_f};
use std::{
    ffi::c_void,
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    os::windows::io::AsRawHandle,
    ptr::{null, null_mut},
    sync::mpsc,
    time::Duration,
};
use thufur_manager::{Request, UsbAccessory};
use uuid::Uuid;
use windows::core::HSTRING;
use windows_sys::{
    Win32::{
        Devices::{
            DeviceAndDriverInstallation::{
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_GETIDLIST_FILTER_PRESENT,
                CM_GETIDLIST_FILTER_SERVICE, CM_Get_DevNode_PropertyW, CM_Get_Device_ID_List_SizeW,
                CM_Get_Device_ID_ListW, CM_Get_Device_IDW, CM_Get_Device_Interface_List_SizeW,
                CM_Get_Device_Interface_ListW, CM_Get_Parent, CM_LOCATE_DEVNODE_NORMAL,
                CM_Locate_DevNodeW, CM_NOTIFY_ACTION, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER,
                CM_NOTIFY_FILTER_FLAG_ALL_INTERFACE_CLASSES, CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
                CM_Open_DevNode_Key, CM_REGISTRY_HARDWARE, CM_Register_Notification, CR_SUCCESS,
                HCMNOTIFICATION, MAX_DEVICE_ID_LEN, RegDisposition_OpenExisting,
            },
            Properties::{DEVPKEY_Device_Address, DEVPKEY_Device_BusReportedDeviceDesc},
            Usb::{
                GUID_DEVINTERFACE_USB_HUB, IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX,
                USB_NODE_CONNECTION_INFORMATION_EX, UsbFullSpeed, UsbHighSpeed, UsbLowSpeed,
            },
        },
        Foundation::{DEVPROPKEY, ERROR_SUCCESS},
        System::{
            IO::DeviceIoControl,
            Registry::{
                HKEY, KEY_READ, RRF_RT_REG_MULTI_SZ, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW,
            },
        },
    },
    core::GUID,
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
            let known = std::mem::replace(&mut *shared().usb.lock().unwrap(), devices.clone());
            if known != devices {
                let _ = shared().manager.request(Request::UsbDevices { devices });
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
    let service = HSTRING::from("WinUSB");
    let flags = CM_GETIDLIST_FILTER_SERVICE | CM_GETIDLIST_FILTER_PRESENT;
    // SAFETY: The filter ends in a nul, and the buffer is of the length given.
    let ids = list(
        |length| unsafe { CM_Get_Device_ID_List_SizeW(length, service.as_ptr(), flags) },
        |buffer, length| unsafe { CM_Get_Device_ID_ListW(service.as_ptr(), buffer, length, flags) },
    );
    ids.iter().filter_map(|id| device(id)).collect()
}

fn device(id: &str) -> Option<UsbAccessory> {
    let (vendor, product) = numbers(id)?;
    let path = interface(id)?;
    let node = node(id)?;
    let name = property(node, &DEVPKEY_Device_BusReportedDeviceDesc)
        .and_then(|bytes| {
            let units: Vec<u16> = (bytes.as_chunks().0.iter())
                .map(|unit| u16::from_le_bytes(*unit))
                .collect();
            split(&units).into_iter().next()
        })
        .unwrap_or_else(|| {
            tr_f(
                "UsbDevice",
                &[
                    ("vendor", &format!("{vendor:04X}")),
                    ("product", &format!("{product:04X}")),
                ],
            )
        });
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    Some(UsbAccessory {
        id: hasher.finish(),
        name,
        vendor,
        product,
        speed: speed(node).unwrap_or("full").into(),
        accessory: path.into_bytes(),
    })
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

/// The path of the interface that the device's WinUSB setup registers.
fn interface(id: &str) -> Option<String> {
    let mut key: HKEY = null_mut();
    // SAFETY: The key is this call's to return and closes once below.
    let opened = unsafe {
        CM_Open_DevNode_Key(
            node(id)?,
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
        let guid = Uuid::parse_str(guid).ok()?;
        interfaces(&GUID::from_u128(guid.as_u128()), id).pop()
    })
}

fn interfaces(class: &GUID, id: &str) -> Vec<String> {
    let id = HSTRING::from(id);
    let present = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
    // SAFETY: The device's name ends in a nul, and the buffer is of the
    // length given.
    list(
        |length| unsafe { CM_Get_Device_Interface_List_SizeW(length, class, id.as_ptr(), present) },
        |buffer, length| unsafe {
            CM_Get_Device_Interface_ListW(class, id.as_ptr(), buffer, length, present)
        },
    )
}

/// The device's speed, which only the hub it is on tells without opening it.
#[expect(non_upper_case_globals, reason = "the bindings' names")]
fn speed(device: u32) -> Option<&'static str> {
    let port = property(device, &DEVPKEY_Device_Address)?;
    let mut hub = 0;
    let mut id = [0u16; MAX_DEVICE_ID_LEN as usize + 1];
    // SAFETY: Both results are live, and the buffer is of the length given.
    let found = unsafe {
        CM_Get_Parent(&mut hub, device, 0) == CR_SUCCESS
            && CM_Get_Device_IDW(hub, id.as_mut_ptr(), id.len() as u32, 0) == CR_SUCCESS
    };
    let hub = interfaces(
        &GUID_DEVINTERFACE_USB_HUB,
        split(&id).first().filter(|_| found)?,
    );
    let hub = File::options().write(true).open(hub.first()?).ok()?;
    let mut information = USB_NODE_CONNECTION_INFORMATION_EX {
        ConnectionIndex: u32::from_le_bytes(port.try_into().ok()?),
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

fn property(node: u32, key: &DEVPROPKEY) -> Option<Vec<u8>> {
    let mut value = vec![0; 512];
    let mut size = value.len() as u32;
    // SAFETY: The buffer is of the size given.
    let read =
        unsafe { CM_Get_DevNode_PropertyW(node, key, &mut 0, value.as_mut_ptr(), &mut size, 0) };
    value.truncate(size as usize);
    (read == CR_SUCCESS).then_some(value)
}

/// The strings of a list that Windows measures with `size` and writes with
/// `fill`.
fn list(
    size: impl FnOnce(*mut u32) -> u32,
    fill: impl FnOnce(*mut u16, u32) -> u32,
) -> Vec<String> {
    let mut length = 0;
    if size(&mut length) != CR_SUCCESS {
        return Vec::new();
    }
    let mut buffer = vec![0; length as usize];
    if fill(buffer.as_mut_ptr(), length) != CR_SUCCESS {
        return Vec::new();
    }
    split(&buffer)
}

fn split(list: &[u16]) -> Vec<String> {
    list.split(|unit| *unit == 0)
        .take_while(|text| !text.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}
