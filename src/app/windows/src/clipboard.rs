//! This PC's clipboard, which the machines' sessions reach through the
//! desktop crate. A guest's representation is fetched only when something
//! pastes it.
use crate::shell::wide;
use std::sync::{
    Mutex,
    atomic::{AtomicI64, AtomicUsize, Ordering},
};
use thufur_agent::windows::clipboard::{self, Format};
use thufur_manager::desktop::{self, HostClipboard};
use windows_sys::Win32::{
    Foundation::{GlobalFree, HWND, LPARAM, LRESULT, WPARAM},
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardOwner, OpenClipboard, SetClipboardData,
        },
        Ole::CF_UNICODETEXT,
    },
    UI::WindowsAndMessaging::{
        DefWindowProcW, PostMessageW, WM_APP, WM_CLIPBOARDUPDATE, WM_RENDERFORMAT,
    },
};

const OFFER: u32 = WM_APP;

/// Counts the changes others make and the guests' offers. Windows' own
/// count also grows when an offer is pasted.
static CHANGES: AtomicI64 = AtomicI64::new(1);
static WINDOW: AtomicUsize = AtomicUsize::new(0);
/// The latest guest's offer: its token and media types.
static OFFERED: Mutex<Option<(u64, Vec<String>)>> = Mutex::new(None);

/// Lets the sessions reach the clipboard, through a window of its own
/// thread, since a paste waits for the guest there.
pub fn supply() {
    std::thread::spawn(|| {
        if let Some(window) = clipboard::create("ThufurClipboard", procedure) {
            WINDOW.store(window as usize, Ordering::Release);
            desktop::supply_clipboard(Box::new(Host));
            clipboard::pump();
        }
    });
}

pub fn copy(text: &str) {
    let text: Vec<u8> = (wide(text).into_iter())
        .flat_map(u16::to_le_bytes)
        .collect();
    // SAFETY: The memory is the clipboard's once SetClipboardData takes it,
    // and freed here when it does not.
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return;
        }
        EmptyClipboard();
        if let Some(memory) = clipboard::global(&text)
            && SetClipboardData(u32::from(CF_UNICODETEXT), memory).is_null()
        {
            GlobalFree(memory);
        }
        CloseClipboard();
    }
}

struct Host;

impl HostClipboard for Host {
    fn change_count(&self) -> i64 {
        CHANGES.load(Ordering::SeqCst)
    }

    fn types(&self) -> Vec<String> {
        let mut types: Vec<_> = (Format::ALL.into_iter())
            .filter(|format| format.available())
            .map(|format| format.media_type().to_owned())
            .collect();
        types.dedup();
        types
    }

    fn read(&self, kind: &str, limit: usize) -> Option<Vec<u8>> {
        let format = Format::of(kind).find(|format| format.available())?;
        let bytes = format.from_clipboard(&clipboard::read(format)?)?;
        (bytes.len() <= limit).then_some(bytes)
    }

    /// Leaves the offer to the window without waiting, since the window may
    /// itself wait for the session that calls this.
    fn offer(&self, token: u64, kinds: &[&str]) -> i64 {
        let kinds = kinds.iter().map(|&kind| kind.to_owned()).collect();
        *OFFERED.lock().unwrap() = Some((token, kinds));
        let count = CHANGES.fetch_add(1, Ordering::SeqCst) + 1;
        // SAFETY: The window lives as long as the app.
        unsafe { PostMessageW(WINDOW.load(Ordering::Acquire) as HWND, OFFER, 0, 0) };
        count
    }
}

unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        // SAFETY: Only asks for the clipboard's owner.
        WM_CLIPBOARDUPDATE if unsafe { GetClipboardOwner() } != window => {
            CHANGES.fetch_add(1, Ordering::SeqCst);
            0
        }
        OFFER => {
            let offered = OFFERED.lock().unwrap().clone();
            if let Some((_, kinds)) = offered {
                let formats = kinds.iter().flat_map(|kind| Format::of(kind));
                clipboard::promise(window, formats.map(Format::id));
            }
            0
        }
        WM_RENDERFORMAT => {
            let offered = OFFERED.lock().unwrap().clone();
            let format = (Format::ALL.into_iter()).find(|format| format.id() == wparam as u32);
            if let (Some((token, _)), Some(format)) = (offered, format)
                && let Some(bytes) = desktop::provide(token, format.media_type())
            {
                clipboard::render_as(format, &bytes);
            }
            0
        }
        // SAFETY: The arguments are the window's own message.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}
