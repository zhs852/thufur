//! The clipboard on Windows: a message-only window listens for clipboard
//! changes and offers them to the host, and takes the host's offers with
//! delayed rendering, fetching a representation only when something pastes
//! it.
use super::{
    Shared,
    desktop::{AGENT, Guest},
    system::{check, wide},
};
use crate::convert;
use std::{
    ffi::c_void,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use thufur_guest_protocol::{
    MAX_CLIPBOARD,
    message::{Item, Outcome, Representation},
    transfer::Bytes,
};
use windows_sys::Win32::{
    Foundation::{GlobalFree, HWND, LPARAM, LRESULT, WPARAM},
    System::{
        DataExchange::{
            AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
            GetClipboardOwner, IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
            SetClipboardData,
        },
        LibraryLoader::GetModuleHandleW,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
    },
    UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG,
        RegisterClassW, WM_APP, WM_CLIPBOARDUPDATE, WM_DESTROYCLIPBOARD, WM_RENDERALLFORMATS,
        WM_RENDERFORMAT, WNDCLASSW,
    },
};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
pub(crate) const HOST_OFFER: u32 = WM_APP + 1;
pub(crate) const ANNOUNCE: u32 = WM_APP + 2;
/// How long a paste waits for the host's bytes.
const FETCH: Duration = Duration::from_secs(10);

/// A clipboard format the agent knows, and the representation it carries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Text,
    Html,
    Rtf,
    Png,
    Dib,
}

impl Format {
    /// Every format, a representation's preferred one first.
    pub const ALL: [Self; 5] = [Self::Text, Self::Html, Self::Rtf, Self::Png, Self::Dib];

    /// The formats that carry a representation of `media_type`.
    pub fn of(media_type: &str) -> impl Iterator<Item = Self> {
        (Self::ALL.into_iter()).filter(move |format| format.media_type() == media_type)
    }

    /// Whether the clipboard holds it, which asks for no open clipboard.
    pub fn available(self) -> bool {
        // SAFETY: Only asks about the format.
        unsafe { IsClipboardFormatAvailable(self.id()) != 0 }
    }

    pub fn media_type(self) -> &'static str {
        match self {
            Self::Text => convert::TEXT,
            Self::Html => convert::HTML,
            Self::Rtf => convert::RTF,
            Self::Png | Self::Dib => convert::PNG,
        }
    }

    pub fn id(self) -> u32 {
        let registered = |name: &str| {
            let name = wide(name);
            // SAFETY: A terminated name.
            unsafe { RegisterClipboardFormatW(name.as_ptr()) }
        };
        match self {
            Self::Text => CF_UNICODETEXT,
            Self::Html => registered("HTML Format"),
            Self::Rtf => registered("Rich Text Format"),
            Self::Png => registered("PNG"),
            Self::Dib => CF_DIB,
        }
    }

    /// The clipboard's bytes as the representation.
    pub fn from_clipboard(self, data: &[u8]) -> Option<Vec<u8>> {
        match self {
            Self::Text => {
                let units: Vec<u16> = data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_le_bytes(*pair))
                    .collect();
                Some(convert::text_from_utf16(&units))
            }
            Self::Html => convert::html_from_clipboard(data),
            Self::Rtf => Some(convert::trimmed(data).to_vec()),
            Self::Png => Some(data.to_vec()),
            Self::Dib => convert::png_from_dib(data),
        }
    }

    /// The representation's bytes as the clipboard holds them.
    fn to_clipboard(self, data: &[u8]) -> Option<Vec<u8>> {
        match self {
            Self::Text => Some(
                convert::text_to_utf16(data)
                    .into_iter()
                    .flat_map(u16::to_le_bytes)
                    .collect(),
            ),
            Self::Html => Some(convert::html_to_clipboard(data)),
            Self::Rtf => {
                let mut rtf = data.to_vec();
                rtf.push(0);
                Some(rtf)
            }
            Self::Png => Some(data.to_vec()),
            Self::Dib => convert::dib_from_png(data),
        }
    }
}

/// Opens the clipboard, retrying while another program holds it.
struct Open;

impl Open {
    fn new(window: HWND) -> Option<Self> {
        for _ in 0..20 {
            // SAFETY: Opening for this thread, owned by `window` or none.
            if unsafe { OpenClipboard(window) } != 0 {
                return Some(Self);
            }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: This thread opened the clipboard.
        unsafe { CloseClipboard() };
    }
}

pub fn read(format: Format) -> Option<Vec<u8>> {
    let _open = Open::new(null_mut())?;
    // SAFETY: The clipboard is open; the memory is locked while copied.
    unsafe {
        let handle = GetClipboardData(format.id());
        if handle.is_null() {
            return None;
        }
        let size = GlobalSize(handle);
        let pointer = GlobalLock(handle).cast::<u8>();
        if pointer.is_null() {
            return None;
        }
        let data = std::slice::from_raw_parts(pointer, size).to_vec();
        GlobalUnlock(handle);
        Some(data)
    }
}

/// Moves `data` into movable global memory for SetClipboardData.
pub fn global(data: &[u8]) -> Option<*mut c_void> {
    // SAFETY: A fresh allocation of the data's size, written while locked.
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, data.len().max(1));
        if handle.is_null() {
            return None;
        }
        let pointer = GlobalLock(handle).cast::<u8>();
        if pointer.is_null() {
            GlobalFree(handle);
            return None;
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), pointer, data.len());
        GlobalUnlock(handle);
        Some(handle)
    }
}

/// Starts the window's thread and waits until the window exists.
pub(crate) fn start(guest: Guest) -> Result<(), String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            let window = create("ThufurAgentClipboard", procedure);
            let _ = sender.send(window.is_some());
            if let Some(window) = window {
                guest.state().clipboard_window = window as usize;
                pump();
            }
        })
        .map_err(|error| error.to_string())?;
    match receiver.recv() {
        Ok(true) => Ok(()),
        _ => Err("the clipboard window could not be created".into()),
    }
}

pub type Procedure = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

/// Makes a message-only window of this thread that hears of the clipboard's
/// changes.
pub fn create(class: &str, procedure: Procedure) -> Option<HWND> {
    let class = wide(class);
    // SAFETY: A class of this module with a static window procedure, and a
    // message-only window of that class.
    unsafe {
        let instance = GetModuleHandleW(null());
        let description = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        RegisterClassW(&description);
        let window = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            instance,
            null(),
        );
        if window.is_null() {
            return None;
        }
        check(AddClipboardFormatListener(window)).ok()?;
        Some(window)
    }
}

pub fn pump() {
    // SAFETY: A plain message loop on the window's thread.
    unsafe {
        let mut message = MSG::default();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some((shared, guest)) = AGENT.get() {
        match message {
            WM_CLIPBOARDUPDATE | ANNOUNCE => {
                announce(window, shared, guest);
                return 0;
            }
            HOST_OFFER => {
                take(window, guest);
                return 0;
            }
            WM_RENDERFORMAT => {
                render(shared, guest, wparam as u32);
                return 0;
            }
            WM_DESTROYCLIPBOARD | WM_RENDERALLFORMATS => {
                guest.state().rendering.clear();
                return 0;
            }
            _ => {}
        }
    }
    // SAFETY: The default handling of every other message.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// Offers the guest's clipboard to the host, unless the agent itself put
/// it there.
fn announce(window: HWND, shared: &Shared, guest: &Guest) {
    // SAFETY: Reading the clipboard's owner.
    if unsafe { GetClipboardOwner() } == window || !guest.state().clipboard {
        return;
    }
    let mut formats: Vec<Format> = Vec::new();
    for format in Format::ALL.into_iter().filter(|format| format.available()) {
        if !(formats.iter()).any(|known| known.media_type() == format.media_type()) {
            formats.push(format);
        }
    }
    if formats.is_empty() {
        return;
    }
    let representations = formats
        .iter()
        .map(|format| Representation {
            media_type: format.media_type().into(),
            size: None,
        })
        .collect();
    guest.state().guest = formats;
    let _ = shared.with(|agent| agent.announce(representations));
}

/// Puts the host's offer on the clipboard, each representation rendered
/// only when pasted.
fn take(window: HWND, guest: &Guest) {
    let Some(offer) = guest.state().host.clone() else {
        return;
    };
    let mut rendering = Vec::new();
    for (index, representation) in offer.representations.iter().enumerate() {
        for format in Format::of(&representation.media_type) {
            rendering.push((format.id(), format, index as u16));
        }
    }
    if rendering.is_empty() {
        return;
    }
    if promise(window, rendering.iter().map(|(id, ..)| *id)) {
        guest.state().rendering = rendering;
    }
}

/// Has the clipboard hold the formats `ids`, each asked of `window` once
/// something pastes it.
pub fn promise(window: HWND, ids: impl Iterator<Item = u32>) -> bool {
    let Some(_open) = Open::new(window) else {
        return false;
    };
    // SAFETY: The clipboard is open with this window as its owner; a null
    // handle asks for delayed rendering.
    unsafe {
        EmptyClipboard();
        for id in ids {
            SetClipboardData(id, null_mut());
        }
    }
    true
}

/// Fetches the representation behind `id` and hands it to the paste that
/// asked for it.
fn render(shared: &Shared, guest: &Guest, id: u32) {
    let (offer, format, index) = {
        let state = guest.state();
        let Some(offer) = state.host.as_ref().map(|offer| offer.id) else {
            return;
        };
        let Some(&(_, format, index)) = state.rendering.iter().find(|entry| entry.0 == id) else {
            return;
        };
        (offer, format, index)
    };
    let sink = Bytes::new(MAX_CLIPBOARD);
    let item = Item::Representation(index);
    let deadline = Instant::now() + FETCH;
    let outcome = guest.fetch(shared, offer, item, Box::new(sink.clone()), || {
        Instant::now() < deadline
    });
    if outcome != Some(Outcome::Complete) {
        return;
    }
    render_as(format, &sink.take());
}

/// Answers WM_RENDERFORMAT for `format` with the representation `data`.
pub fn render_as(format: Format, data: &[u8]) {
    let Some(handle) = format.to_clipboard(data).as_deref().and_then(global) else {
        return;
    };
    // SAFETY: The program that asked for the format holds the clipboard
    // open; on success the clipboard owns the memory.
    unsafe {
        if SetClipboardData(format.id(), handle).is_null() {
            GlobalFree(handle);
        }
    }
}
