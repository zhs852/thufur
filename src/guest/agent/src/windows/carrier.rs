//! The carrier through WinUSB, which Windows binds with no INF from the
//! device's Microsoft OS 2.0 descriptors. One process holds it at a time;
//! a read that fails means the device left, ending the epoch.
use super::system::{check, owned};
use std::{
    io,
    os::windows::io::{AsRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::{
    Win32::{
        Devices::{
            DeviceAndDriverInstallation::{
                DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
                SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
                SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
                SetupDiGetDeviceInterfaceDetailW,
            },
            Usb::{
                WINUSB_INTERFACE_HANDLE, WinUsb_AbortPipe, WinUsb_Free, WinUsb_GetOverlappedResult,
                WinUsb_Initialize, WinUsb_ReadPipe, WinUsb_WritePipe,
            },
        },
        Foundation::{ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE},
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        },
        System::{IO::OVERLAPPED, Threading::CreateEventW},
    },
    core::GUID,
};

/// The device interface the carrier's descriptors register.
const INTERFACE: GUID = GUID {
    data1: 0x7a19_3173,
    data2: 0xfc83,
    data3: 0x48ba,
    data4: [0xa8, 0x7e, 0xe7, 0x80, 0x44, 0xd5, 0x41, 0x3e],
};
const BULK_IN: u8 = 0x81;
const BULK_OUT: u8 = 0x02;

pub struct Carrier {
    usb: WINUSB_INTERFACE_HANDLE,
    _file: OwnedHandle,
    read_event: OwnedHandle,
    write_event: OwnedHandle,
    closed: AtomicBool,
}

// SAFETY: WinUSB handles are not thread-affine.
unsafe impl Send for Carrier {}
// SAFETY: The read and write pipes have separate events for overlapped I/O.
unsafe impl Sync for Carrier {}

fn path() -> Option<Vec<u16>> {
    // SAFETY: The class is a valid GUID and the set is destroyed below.
    let set = unsafe {
        SetupDiGetClassDevsW(
            &INTERFACE,
            null(),
            null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if set == -1 {
        return None;
    }
    let mut data = SP_DEVICE_INTERFACE_DATA {
        cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
        InterfaceClassGuid: INTERFACE,
        Flags: 0,
        Reserved: 0,
    };
    // SAFETY: The set is valid and `data` states its size.
    let found = unsafe { SetupDiEnumDeviceInterfaces(set, null(), &INTERFACE, 0, &mut data) } != 0;
    let mut path = None;
    if found {
        let mut size = 0u32;
        // SAFETY: A size query with no buffer.
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(set, &data, null_mut(), 0, &mut size, null_mut())
        };
        // A u32-aligned buffer for the variable-length structure.
        let mut buffer = vec![0u32; (size as usize).div_ceil(4).max(2)];
        let detail = buffer
            .as_mut_ptr()
            .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        // SAFETY: The buffer holds `size` bytes, and its header states the
        // structure's fixed size as the API requires.
        let read = unsafe {
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            SetupDiGetDeviceInterfaceDetailW(set, &data, detail, size, null_mut(), null_mut())
        };
        if read != 0 {
            // SAFETY: The path follows the size field and is terminated
            // within the buffer the call filled.
            let units = unsafe {
                let start = (&raw const (*detail).DevicePath).cast::<u16>();
                let length = (0..).take_while(|&n| *start.add(n) != 0).count();
                std::slice::from_raw_parts(start, length + 1)
            };
            path = Some(units.to_vec());
        }
    }
    // SAFETY: The set came from SetupDiGetClassDevsW.
    unsafe { SetupDiDestroyDeviceInfoList(set) };
    path
}

fn event() -> io::Result<OwnedHandle> {
    // SAFETY: A new unnamed manual-reset event.
    unsafe { owned(CreateEventW(null(), 1, 0, null())) }
}

impl Carrier {
    pub fn open() -> Option<Self> {
        let path = path()?;
        // SAFETY: A terminated device path, opened anew; WinUSB needs
        // overlapped I/O.
        let file = unsafe {
            owned(CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                null_mut(),
            ))
        }
        .ok()?;
        let mut usb = null_mut();
        // SAFETY: An open device handle and an out pointer.
        check(unsafe { WinUsb_Initialize(file.as_raw_handle(), &mut usb) }).ok()?;
        let carrier = Self {
            usb,
            _file: file,
            read_event: event().ok()?,
            write_event: event().ok()?,
            closed: AtomicBool::new(false),
        };
        Some(carrier)
    }

    fn transfer(
        &self,
        pipe: u8,
        buffer: *mut u8,
        length: u32,
        event: &OwnedHandle,
    ) -> io::Result<usize> {
        let overlapped = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        };
        let mut moved = 0u32;
        // SAFETY: The buffer holds `length` bytes for the transfer, which
        // ends before this call returns.
        let started = unsafe {
            match pipe & 0x80 {
                0 => WinUsb_WritePipe(self.usb, pipe, buffer, length, &mut moved, &overlapped),
                _ => WinUsb_ReadPipe(self.usb, pipe, buffer, length, &mut moved, &overlapped),
            }
        };
        if started == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
            // SAFETY: The transfer started with this OVERLAPPED.
            check(unsafe { WinUsb_GetOverlappedResult(self.usb, &overlapped, &mut moved, 1) })?;
        }
        Ok(moved as usize)
    }

    pub fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.closed() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let length = buffer.len() as u32;
        self.transfer(BULK_IN, buffer.as_mut_ptr(), length, &self.read_event)
    }

    pub fn write(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            if self.closed() {
                return Err(io::ErrorKind::NotConnected.into());
            }
            let length = data.len().min(1 << 20) as u32;
            let written = self.transfer(
                BULK_OUT,
                data.as_ptr().cast_mut(),
                length,
                &self.write_event,
            )?;
            data = &data[written.max(1).min(data.len())..];
        }
        Ok(())
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // SAFETY: Aborting pipes of an initialized interface.
        unsafe {
            WinUsb_AbortPipe(self.usb, BULK_IN);
            WinUsb_AbortPipe(self.usb, BULK_OUT);
        }
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

impl crate::runtime::Carrier for Carrier {
    fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        Carrier::read(self, buffer)
    }

    fn write(&self, bytes: &[u8]) -> io::Result<()> {
        Carrier::write(self, bytes)
    }

    fn close(&self) {
        Carrier::close(self);
    }

    fn closed(&self) -> bool {
        Carrier::closed(self)
    }
}

impl Drop for Carrier {
    fn drop(&mut self) {
        // SAFETY: The interface is freed once, before its file closes.
        unsafe { WinUsb_Free(self.usb) };
    }
}
