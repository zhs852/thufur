//! Lends a USB device to a machine: Windows' own WinUSB driver takes the
//! place of the device's until the machine's process lets go of the helper.
use super::{channel, wide};
use std::{
    ffi::OsString,
    fs::File,
    io, iter,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::PathBuf,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use thufur_platform::{LocalStream, check, socket_path};
use uuid::Uuid;
use windows_sys::{
    Win32::{
        Devices::{
            DeviceAndDriverInstallation::*,
            Properties::{DEVPKEY_Device_Address, DEVPKEY_Device_Class, DEVPKEY_Device_InstanceId},
            Usb::{IOCTL_USB_HUB_CYCLE_PORT, USB_CYCLE_PORT_PARAMS},
        },
        Foundation::{
            DEVPROPKEY, ERROR_ALREADY_EXISTS, ERROR_BUSY, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA,
            ERROR_SUCCESS, ERROR_SUCCESS_REBOOT_REQUIRED, ERROR_UNSUPPORTED_TYPE, GetLastError,
            MAX_PATH,
        },
        Storage::FileSystem::SYNCHRONIZE,
        System::{
            IO::DeviceIoControl,
            Registry::{
                HKEY, REG_MULTI_SZ, RRF_RT_REG_MULTI_SZ, RegCloseKey, RegDeleteValueW,
                RegGetValueW, RegSetValueExW,
            },
            SystemInformation::GetSystemWindowsDirectoryW,
            Threading::{CreateMutexW, OpenMutexW},
        },
    },
    core::GUID,
};

/// The interface a lent device has, which tells it from one whose own setup
/// chose WinUSB.
pub const INTERFACE: Uuid = Uuid::from_u128(0x0e5a7c52_0c0b_4f0a_9c39_6b1d9b4f9b11);
/// `GUID_DEVINTERFACE_USB_HUB`.
const HUB: Uuid = Uuid::from_u128(0xf18a0e88_c30c_11d0_8815_00a0c906bed8);
const START: Duration = Duration::from_secs(5);

/// Has the elevated helper lend the device, and returns the path of its
/// interface. The device goes back once the stream closes.
pub fn lend(id: &str) -> io::Result<(LocalStream, String)> {
    let stream = request(channel::USB, id)?;
    let interface = interfaces(&INTERFACE, id).pop();
    Ok((stream, interface.ok_or(io::ErrorKind::NotFound)?))
}

fn request(kind: u8, id: &str) -> io::Result<LocalStream> {
    let path = socket_path(&format!("thufur-usb-{}.sock", Uuid::new_v4().simple()))?;
    channel::ask(&path, kind, id.as_bytes())
}

pub fn restore_elevated(id: &str) -> io::Result<()> {
    request(channel::RESTORE_USB, id).map(drop)
}

pub fn restore(id: &str) -> io::Result<()> {
    let _lock = lock(id)?;
    Node::restore_if_marked(id)
}

pub fn lent(id: &str) -> bool {
    // SAFETY: The name is terminated, and a handle opened has one owner.
    unsafe {
        let handle = OpenMutexW(SYNCHRONIZE, 0, name(id).as_ptr());
        if handle.is_null() {
            return GetLastError() != ERROR_FILE_NOT_FOUND;
        }
        drop(OwnedHandle::from_raw_handle(handle));
        true
    }
}

fn name(id: &str) -> Vec<u16> {
    let id = id.to_ascii_uppercase().replace('\\', "#");
    wide(&format!("Global\\Thufur-{id}"))
}

pub fn interfaces(class: &Uuid, id: &str) -> Vec<String> {
    let class = GUID::from_u128(class.as_u128());
    let id = wide(id);
    let present = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
    // SAFETY: The device's name ends in a nul, and the buffer is of the
    // length given.
    list(
        |length| unsafe {
            CM_Get_Device_Interface_List_SizeW(length, &class, id.as_ptr(), present)
        },
        |buffer, length| unsafe {
            CM_Get_Device_Interface_ListW(&class, id.as_ptr(), buffer, length, present)
        },
    )
}

pub fn list(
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

/// The strings up to the empty one that ends a list.
pub fn split(list: &[u16]) -> Vec<String> {
    list.split(|unit| *unit == 0)
        .take_while(|text| !text.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

pub fn children(node: u32) -> impl Iterator<Item = u32> {
    let next = |step: unsafe extern "system" fn(*mut u32, u32, u32) -> u32, from| {
        let mut found = 0;
        // SAFETY: The result is live, and a node that left is refused.
        (unsafe { step(&mut found, from, 0) } == CR_SUCCESS).then_some(found)
    };
    iter::successors(next(CM_Get_Child, node), move |child| {
        next(CM_Get_Sibling, *child)
    })
}

fn property(node: u32, key: &DEVPROPKEY) -> Option<Vec<u8>> {
    let mut value = vec![0; 4096];
    let mut size = value.len() as u32;
    // SAFETY: The buffer is of the size given.
    let read =
        unsafe { CM_Get_DevNode_PropertyW(node, key, &mut 0, value.as_mut_ptr(), &mut size, 0) };
    value.truncate(size as usize);
    (read == CR_SUCCESS).then_some(value)
}

pub fn strings(node: u32, key: &DEVPROPKEY) -> Vec<String> {
    let bytes = property(node, key).unwrap_or_default();
    let units: Vec<u16> = (bytes.as_chunks().0.iter())
        .map(|unit| u16::from_le_bytes(*unit))
        .collect();
    split(&units)
}

pub fn text(node: u32, key: &DEVPROPKEY) -> Option<String> {
    strings(node, key).into_iter().next()
}

/// The hub the device is on, and its port there.
pub fn hub(device: u32) -> Option<(File, u32)> {
    let port = property(device, &DEVPKEY_Device_Address)?;
    let mut hub = 0;
    // SAFETY: The result is live, and a node that left is refused.
    if unsafe { CM_Get_Parent(&mut hub, device, 0) } != CR_SUCCESS {
        return None;
    }
    let path = interfaces(&HUB, &text(hub, &DEVPKEY_Device_InstanceId)?).pop()?;
    let hub = File::options().write(true).open(path).ok()?;
    Some((hub, u32::from_le_bytes(port.try_into().ok()?)))
}

fn lock(id: &str) -> io::Result<OwnedHandle> {
    // One interface of a composite device is no device of its own.
    let whole = (id.split('\\').nth(1)).is_some_and(|name| !name.contains("&MI_"));
    if !id.starts_with(r"USB\VID_") || !whole || id.contains('\0') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: The name is terminated and the returned handle has one owner.
    unsafe {
        let raw = CreateMutexW(null(), 0, name(id).as_ptr());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let held = GetLastError() == ERROR_ALREADY_EXISTS;
        let lock = OwnedHandle::from_raw_handle(raw);
        if held {
            return Err(io::Error::other("Another virtual machine has the device."));
        }
        Ok(lock)
    }
}

pub(super) struct Loan {
    id: String,
    _lock: OwnedHandle,
}

impl Loan {
    pub fn new(id: &str) -> io::Result<Self> {
        let lock = lock(id)?;
        let node = Node::open(id)?;
        let expendable = node.expendable();
        node.register(true)?;
        let loan = Self {
            id: id.to_owned(),
            _lock: lock,
        };
        let used = node.install(Some(&node.winusb()?))?;
        if used && !(expendable && node.replug().is_ok()) {
            return Err(io::Error::other(
                "This PC is using the device. Close the files and apps that use it, then try again.",
            ));
        }
        let start = Instant::now();
        while interfaces(&INTERFACE, id).is_empty() {
            if start.elapsed() > START {
                return Err(io::Error::other("The device did not start with WinUSB."));
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(loan)
    }
}

impl Drop for Loan {
    fn drop(&mut self) {
        if Node::restore(&self.id).is_err() && !interfaces(&INTERFACE, &self.id).is_empty() {
            thread::sleep(Duration::from_millis(250));
            let _ = Node::restore_if_marked(&self.id);
        }
    }
}

/// A device in a set of its own, connected or not.
struct Node {
    set: HDEVINFO,
    data: SP_DEVINFO_DATA,
}

impl Node {
    fn open(id: &str) -> io::Result<Self> {
        // SAFETY: The set is freed when dropped, and the name is terminated.
        unsafe {
            let set = SetupDiCreateDeviceInfoList(null(), null_mut());
            if set == -1 {
                return Err(io::Error::last_os_error());
            }
            let mut node = Self {
                set,
                data: SP_DEVINFO_DATA {
                    cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                    ..Default::default()
                },
            };
            let id = wide(id);
            check(SetupDiOpenDeviceInfoW(
                set,
                id.as_ptr(),
                null_mut(),
                0,
                &mut node.data,
            ))?;
            Ok(node)
        }
    }

    fn restore_if_marked(id: &str) -> io::Result<()> {
        // The device may have changed hands during elevation or a retry delay.
        if interfaces(&INTERFACE, id).is_empty() {
            return Ok(());
        }
        Self::restore(id)
    }

    fn restore(id: &str) -> io::Result<()> {
        // The set used to lend the device restricts driver searches to winusb.inf.
        let node = Self::open(id)?;
        // Remove our interface marker before reinstalling so WinUSB or an
        // append-only INF does not carry it onto the restored driver.
        let cleared = node.register(false)?;
        let restart = match node.install(None) {
            Ok(restart) => restart,
            Err(error) => {
                if cleared {
                    let _ = node.register(true);
                }
                return Err(error);
            }
        };
        if restart {
            return Err(io::Error::from_raw_os_error(
                ERROR_SUCCESS_REBOOT_REQUIRED as i32,
            ));
        }
        if !interfaces(&INTERFACE, id).is_empty() {
            return Err(io::Error::from_raw_os_error(ERROR_BUSY as i32));
        }
        Ok(())
    }

    fn register(&self, lent: bool) -> io::Result<bool> {
        let name = wide("DeviceInterfaceGUIDs");
        let mut value = wide(&INTERFACE.braced().to_string());
        value.push(0);
        // SAFETY: The device is in the set, the key closes once, and the
        // value is of the size given.
        let (status, changed) = unsafe {
            let key: HKEY = SetupDiCreateDevRegKeyW(
                self.set,
                &self.data,
                DICS_FLAG_GLOBAL,
                0,
                DIREG_DEV,
                null(),
                null(),
            );
            if key as isize == -1 {
                return Err(io::Error::last_os_error());
            }
            let mut size = size_of_val(value.as_slice()) as u32;
            let result = if lent {
                let status = RegSetValueExW(
                    key,
                    name.as_ptr(),
                    0,
                    REG_MULTI_SZ,
                    value.as_ptr().cast(),
                    size,
                );
                (status, status == ERROR_SUCCESS)
            } else {
                let mut current = vec![0u16; value.len()];
                let read = RegGetValueW(
                    key,
                    null(),
                    name.as_ptr(),
                    RRF_RT_REG_MULTI_SZ,
                    null_mut(),
                    current.as_mut_ptr().cast(),
                    &mut size,
                );
                match read {
                    ERROR_SUCCESS if current == value => {
                        let status = RegDeleteValueW(key, name.as_ptr());
                        (status, status == ERROR_SUCCESS)
                    }
                    ERROR_SUCCESS
                    | ERROR_FILE_NOT_FOUND
                    | ERROR_MORE_DATA
                    | ERROR_UNSUPPORTED_TYPE => (ERROR_SUCCESS, false),
                    error => (error, false),
                }
            };
            RegCloseKey(key);
            result
        };
        match status {
            ERROR_SUCCESS => Ok(changed),
            _ => Err(io::Error::from_raw_os_error(status as i32)),
        }
    }

    /// WinUSB as its own setup file has it. Only a device that asks for it
    /// matches, so it has to be named.
    fn winusb(&self) -> io::Result<SP_DRVINFO_DATA_V2_W> {
        let mut directory = [0u16; MAX_PATH as usize];
        let mut parameters = SP_DEVINSTALL_PARAMS_W {
            cbSize: size_of::<SP_DEVINSTALL_PARAMS_W>() as u32,
            ..Default::default()
        };
        let class = wide("{88BAE032-5A81-49f0-BC3D-A4FF138216D6}");
        // SAFETY: The device is in the set, and each buffer and structure is
        // of the size given.
        unsafe {
            let length = GetSystemWindowsDirectoryW(directory.as_mut_ptr(), MAX_PATH) as usize;
            let directory = directory.get(..length).ok_or(io::ErrorKind::InvalidData)?;
            let file = PathBuf::from(OsString::from_wide(directory)).join(r"INF\winusb.inf");
            let file = wide(file.to_str().ok_or(io::ErrorKind::InvalidData)?);
            check(SetupDiGetDeviceInstallParamsW(
                self.set,
                &self.data,
                &mut parameters,
            ))?;
            parameters.Flags |= DI_ENUMSINGLEINF;
            parameters.FlagsEx |= DI_FLAGSEX_ALLOWEXCLUDEDDRVS;
            let path = parameters.DriverPath.get_mut(..file.len());
            path.ok_or(io::ErrorKind::InvalidData)?
                .copy_from_slice(&file);
            // The list holds the drivers of the device's class.
            let mut data = self.data;
            check(SetupDiSetDeviceRegistryPropertyW(
                self.set,
                &mut data,
                SPDRP_CLASSGUID,
                class.as_ptr().cast(),
                size_of_val(class.as_slice()) as u32,
            ))?;
            check(SetupDiSetDeviceInstallParamsW(self.set, &data, &parameters))?;
            check(SetupDiBuildDriverInfoList(
                self.set,
                &mut data,
                SPDIT_CLASSDRIVER,
            ))?;
            for index in 0.. {
                let mut driver = SP_DRVINFO_DATA_V2_W {
                    cbSize: size_of::<SP_DRVINFO_DATA_V2_W>() as u32,
                    ..Default::default()
                };
                check(SetupDiEnumDriverInfoW(
                    self.set,
                    &data,
                    SPDIT_CLASSDRIVER,
                    index,
                    &mut driver,
                ))?;
                // The structure ends in a list, which fits the room after it.
                let mut detail = [SP_DRVINFO_DETAIL_DATA_W::default(); 2];
                detail[0].cbSize = size_of::<SP_DRVINFO_DETAIL_DATA_W>() as u32;
                check(SetupDiGetDriverInfoDetailW(
                    self.set,
                    &data,
                    &driver,
                    detail.as_mut_ptr(),
                    size_of_val(&detail) as u32,
                    null_mut(),
                ))?;
                if split(&detail[0].SectionName)
                    .first()
                    .is_some_and(|name| name == "WINUSB")
                {
                    return Ok(driver);
                }
            }
        }
        Err(io::ErrorKind::NotFound.into())
    }

    /// Installs the driver, or the one Windows prefers, and returns whether
    /// that waits for a restart, as it does while the device is in use.
    fn install(&self, driver: Option<&SP_DRVINFO_DATA_V2_W>) -> io::Result<bool> {
        let mut restart = 0;
        let driver = driver.map_or(null(), std::ptr::from_ref);
        // SAFETY: The device is in the set, and so is the driver if named.
        check(unsafe {
            DiInstallDevice(null_mut(), self.set, &self.data, driver, 0, &mut restart)
        })?;
        Ok(restart != 0)
    }

    /// Whether the device may leave while in use, since it only plays,
    /// records or controls: the machine's own sound can be what uses it.
    fn expendable(&self) -> bool {
        let class = |node| text(node, &DEVPKEY_Device_Class);
        let kind = |node| {
            class(node)
                .is_none_or(|class| matches!(&*class, "MEDIA" | "Camera" | "Image" | "HIDClass"))
        };
        let node = self.data.DevInst;
        // Windows gives each function of a composite device a node.
        kind(node) || class(node).as_deref() == Some("USB") && children(node).all(kind)
    }

    /// Has the hub reset the device's port, which starts it anew with the
    /// driver it has by now.
    fn replug(&self) -> io::Result<()> {
        let (hub, port) = hub(self.data.DevInst).ok_or(io::ErrorKind::NotFound)?;
        let mut port = USB_CYCLE_PORT_PARAMS {
            ConnectionIndex: port,
            ..Default::default()
        };
        let size = size_of_val(&port) as u32;
        let port = (&raw mut port).cast();
        // SAFETY: The request reads and fills the one structure.
        check(unsafe {
            DeviceIoControl(
                hub.as_raw_handle(),
                IOCTL_USB_HUB_CYCLE_PORT,
                port,
                size,
                port,
                size,
                &mut 0,
                null_mut(),
            )
        })
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        // SAFETY: The set is this one's own.
        unsafe { SetupDiDestroyDeviceInfoList(self.set) };
    }
}

#[test]
fn recovery_respects_a_new_loan_and_a_disconnected_device() {
    let id = format!(r"USB\VID_0000&PID_0000\{}", Uuid::new_v4().simple());
    let loan = lock(&id).unwrap();
    assert!(restore(&id).is_err());
    assert!(lent(&id));
    drop(loan);
    assert!(!lent(&id));
    restore(&id).unwrap();
}
