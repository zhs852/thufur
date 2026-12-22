use super::wide;
use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    ptr, thread,
};
use thufur_platform::{LocalStream, disconnect, event, guest_mac, packet};
use uuid::Uuid;
use windows_sys::Win32::{
    Foundation::{ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, GetLastError, WAIT_OBJECT_0},
    Storage::FileSystem::{ReadFile, WriteFile},
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Threading::{INFINITE, SetEvent, WaitForMultipleObjects},
    },
};

type Name = *const u16;

/// The library that opens an adapter on a switch for reading and writing
/// frames, undocumented but called here as Microsoft's OpenVMM does.
struct Api {
    create_port:
        unsafe extern "system" fn(*mut RawHandle, Name, Name, Name, u32, u32, u32, u32) -> u32,
    create_nic: unsafe extern "system" fn(*mut RawHandle, Name) -> u32,
    morph: unsafe extern "system" fn(
        RawHandle,
        Name,
        Name,
        Name,
        Name,
        Name,
        *const u8,
        bool,
        u64,
        u32,
    ) -> u32,
    connect: unsafe extern "system" fn(RawHandle, Name, Name, Name, u32) -> u32,
    _library: Library,
}

impl Api {
    fn load() -> io::Result<Self> {
        // SAFETY: The system's copy exports these functions with these types,
        // and stays loaded with the table.
        unsafe {
            let library = Library::load_with_flags("vmsif.dll", LOAD_LIBRARY_SEARCH_SYSTEM32)
                .map_err(|_| io::Error::other("Network bridging requires Hyper-V."))?;
            Ok(Self {
                create_port: symbol(&library, "VmsIfPortCreateWithHandle")?,
                create_nic: symbol(&library, "VmsIfNicCreateEmulated")?,
                morph: symbol(&library, "VmsIfNicMorphToEmulatedNic")?,
                connect: symbol(&library, "VmsIfNicConnect")?,
                _library: library,
            })
        }
    }
}

unsafe fn symbol<T: Copy>(library: &Library, name: &str) -> io::Result<T> {
    // SAFETY: As the caller types it.
    let symbol = unsafe { library.get(name.as_bytes()) };
    symbol.map(|symbol| *symbol).map_err(io::Error::other)
}

fn status(result: u32) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(result as i32))
    }
}

pub(super) struct Nic {
    handle: OwnedHandle,
    _port: OwnedHandle,
    _api: Api,
    mac: [u8; 6],
}

impl Nic {
    pub fn open(switch: Uuid, id: Uuid) -> io::Result<Self> {
        const EMULATED: u32 = 4;
        const LITE_OWNER: u32 = 0x1173;
        let api = Api::load()?;
        let switch = wide(&switch.to_string());
        let port = wide(&Uuid::new_v4().to_string());
        let name = format!("{id}--{}", Uuid::new_v4());
        let path = wide(&format!(r"\\.\VmSwitch\{name}"));
        let name = wide(&name);
        let machine = wide(&id.to_string());
        let device = wide(&Uuid::new_v4().to_string());
        let mac = guest_mac(id.as_bytes());
        let mut raw = ptr::null_mut();
        // SAFETY: All names are terminated. Each successful create returns a new owned handle.
        unsafe {
            status((api.create_port)(
                &mut raw,
                switch.as_ptr(),
                port.as_ptr(),
                ptr::null(),
                EMULATED,
                0,
                0,
                LITE_OWNER,
            ))?;
            let _port = OwnedHandle::from_raw_handle(raw);
            status((api.create_nic)(&mut raw, path.as_ptr()))?;
            let handle = OwnedHandle::from_raw_handle(raw);
            status((api.morph)(
                raw,
                name.as_ptr(),
                windows_sys::core::w!("Thufur"),
                device.as_ptr(),
                machine.as_ptr(),
                machine.as_ptr(),
                mac.as_ptr(),
                true,
                0,
                0x100,
            ))?;
            status((api.connect)(
                raw,
                switch.as_ptr(),
                port.as_ptr(),
                name.as_ptr(),
                10000,
            ))?;
            Ok(Self {
                handle,
                _port,
                _api: api,
                mac,
            })
        }
    }

    pub fn forward(self, stream: LocalStream) -> io::Result<()> {
        let stop = event(true)?;
        let read = event(true)?;
        let write = event(true)?;
        thread::scope(|scope| {
            let receiver = thread::Builder::new().spawn_scoped(scope, || {
                let result = self.receive(&stream, &read, &stop);
                disconnect(&stream);
                result
            })?;
            let result = self.transmit(&stream, &write, &stop);
            // SAFETY: The stop event outlives both directions.
            unsafe { SetEvent(stop.as_raw_handle()) };
            disconnect(&stream);
            match receiver.join().unwrap() {
                Err(e) if e.raw_os_error() != Some(ERROR_OPERATION_ABORTED as i32) => Err(e),
                _ => result,
            }
        })
    }

    fn transmit(
        &self,
        stream: &LocalStream,
        event: &OwnedHandle,
        stop: &OwnedHandle,
    ) -> io::Result<()> {
        let mut frame = [0; packet::MAX_FRAME];
        loop {
            let len = match packet::receive(stream, &mut frame) {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                result => result?.len(),
            };
            if len < 14 || frame[6..12] != self.mac {
                continue;
            }
            if len < 60 {
                frame[len..60].fill(0);
            }
            let size = len.max(60);
            if self.transfer(&mut frame[..size], true, event, stop)? != size {
                return Err(io::ErrorKind::WriteZero.into());
            }
        }
    }

    fn receive(
        &self,
        stream: &LocalStream,
        event: &OwnedHandle,
        stop: &OwnedHandle,
    ) -> io::Result<()> {
        let mut buffer = [0; 32765];
        loop {
            let received = self.transfer(&mut buffer, false, event, stop)?;
            let mut batch = buffer.get(..received).ok_or(io::ErrorKind::InvalidData)?;
            loop {
                let (frame, next) = split(batch)?;
                if (14..=packet::MAX_FRAME).contains(&frame.len()) {
                    packet::send(stream, frame)?;
                }
                match next {
                    Some(rest) => batch = rest,
                    None => break,
                }
            }
        }
    }

    fn transfer(
        &self,
        buffer: &mut [u8],
        write: bool,
        event: &OwnedHandle,
        stop: &OwnedHandle,
    ) -> io::Result<usize> {
        let nic = self.handle.as_raw_handle();
        let mut op = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        };
        let events = [stop.as_raw_handle(), op.hEvent];
        let mut done = 0;
        // SAFETY: Each direction owns its buffer, event and operation until completion.
        // Even cancellation must finish before the stack storage can go away.
        unsafe {
            let result = if write {
                WriteFile(
                    nic,
                    buffer.as_ptr(),
                    buffer.len() as u32,
                    &mut done,
                    &mut op,
                )
            } else {
                ReadFile(
                    nic,
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    &mut done,
                    &mut op,
                )
            };
            if result == 0 {
                let error = GetLastError();
                if error != ERROR_IO_PENDING {
                    return Err(io::Error::from_raw_os_error(error as i32));
                }
                let wait = WaitForMultipleObjects(
                    2,
                    events.as_ptr(),
                    0,
                    if write { 10000 } else { INFINITE },
                );
                if wait != WAIT_OBJECT_0 + 1 {
                    CancelIoEx(nic, &op);
                }
                if GetOverlappedResult(nic, &op, &mut done, 1) == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }
        Ok(done as usize)
    }
}

// DirectIO offsets are relative to the current header, including any padding.
fn split(batch: &[u8]) -> io::Result<(&[u8], Option<&[u8]>)> {
    let (header, data) = batch
        .split_at_checked(8)
        .ok_or(io::ErrorKind::InvalidData)?;
    let len = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
    let next = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
    let frame = data.get(..len).ok_or(io::ErrorKind::InvalidData)?;
    if next != 0 && next < 8 + len {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let rest = if next == 0 {
        None
    } else {
        Some(batch.get(next..).ok_or(io::ErrorKind::InvalidData)?)
    };
    Ok((frame, rest))
}

#[test]
fn direct_io_batch_follows_padding_and_rejects_overlaps() {
    let mut batch = [0; 48];
    batch[..4].copy_from_slice(&14u32.to_le_bytes());
    batch[4..8].copy_from_slice(&24u32.to_le_bytes());
    batch[24..28].copy_from_slice(&16u32.to_le_bytes());
    let (first, next) = split(&batch).unwrap();
    assert_eq!(first, &batch[8..22]);
    assert_eq!(split(next.unwrap()).unwrap(), (&batch[32..], None));
    assert!(split(&batch[24..47]).is_err());
    batch[4] = 20;
    assert!(split(&batch).is_err());
}
