//! Notification-area proxy for seamless mode.
//!
//! `Shell_NotifyIcon` sends `WM_COPYDATA` to the front-most `Shell_TrayWnd`
//! and blocks for a reply, so a hidden topmost `Shell_TrayWnd` on a dedicated
//! thread intercepts and forwards each message to Explorer's taskbar. Because
//! Explorer keeps every icon, destroying the stand-in requires no cleanup.
//! A newly starting Explorer mistakes our window for an existing taskbar and
//! fails, so the stand-in is torn down when Explorer exits and recreated only
//! after the new taskbar settles. Explorer's own icons are excluded (the host
//! provides volume/network).
//!
//! On click, the agent takes foreground and calls `AllowSetForegroundWindow`
//! so the program's menu opens in front; because clicks elsewhere on the host
//! never reach the guest, the host explicitly dismisses the menu.
use super::{
    applications,
    desktop::AGENT,
    heads,
    seamless::{self, process},
    shell::{self, TASKBAR_CREATED},
    system::{self, UserKey},
};
use crate::convert;
use std::{
    cell::RefCell,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use thufur_guest_protocol::message::{
    Feature, MAX_ICON, MAX_REASON, MAX_TRAY, Position, TrayClick, TrayIcon,
};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WAIT_OBJECT_0, WPARAM},
        Graphics::Gdi::{
            BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS,
            DeleteDC, DeleteObject, GetDIBits, GetObjectW, HBITMAP, HDC,
        },
        System::{
            Com::CoTaskMemFree,
            DataExchange::COPYDATASTRUCT,
            LibraryLoader::GetModuleHandleW,
            Threading::{GetCurrentThreadId, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE},
        },
        UI::{
            Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath},
            WindowsAndMessaging::{
                AllowSetForegroundWindow, ChangeWindowMessageFilterEx, CreateWindowExW,
                DefWindowProcW, DestroyWindow, DispatchMessageW, GUI_INMENUMODE, GUITHREADINFO,
                GW_OWNER, GWL_EXSTYLE, GetForegroundWindow, GetGUIThreadInfo, GetIconInfo,
                GetMessageW, GetWindow, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId,
                HICON, HWND_BROADCAST, ICONINFO, IsWindow, IsWindowVisible, KillTimer, MSG,
                MSGFLT_ALLOW, MsgWaitForMultipleObjects, PM_NOREMOVE, PeekMessageW, PostMessageW,
                PostThreadMessageW, QS_ALLINPUT, RegisterClassW, SMTO_ABORTIFHUNG,
                SendMessageTimeoutW, SetCursorPos, SetTimer, WM_APP, WM_CANCELMODE, WM_CLOSE,
                WM_CONTEXTMENU, WM_COPYDATA, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
                WM_RBUTTONDOWN, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
                WS_POPUP,
            },
        },
    },
    core::{GUID, w},
};

/// Wakes the shell's thread for the requests, beside its own message.
const REQUEST: u32 = WM_APP + 1;
const STAND: u32 = WM_APP;
const SIT: u32 = WM_APP + 1;
/// Timer IDs share `shell::window()`'s namespace with `shell::AGAIN`.
const SETTLE: usize = shell::AGAIN + 1;
const SETTLED: u32 = 3000;
/// Debounces bursts of icon updates (e.g., after `TaskbarCreated`).
const SEND: usize = shell::AGAIN + 2;
const QUIET: u32 = 50;
/// How long a program's change may wait for Explorer, as `Shell_NotifyIcon`
/// itself waits.
const FORWARD: u32 = 4000;
/// How long the agent's own announcement of the taskbar takes to come back.
const ECHO: Duration = Duration::from_secs(2);
/// The most programs whose end the thread watches, beside Explorer's.
const WATCHED: usize = 62;

/// `Shell_NotifyIcon`'s message: its signature, then the message and the
/// icon's data with 32-bit handles.
const SIGNATURE: u32 = 0x3475_3423;
const NOTIFY: usize = 1;
const MESSAGE: usize = 4;
const OWNER: usize = 12;
const ID: usize = 16;
const FLAGS: usize = 20;
const CALLBACK: usize = 24;
const ICON: usize = 28;
const TIP: usize = 32;
const TIP_CHARS: usize = 128;
const STATE: usize = 288;
const STATE_MASK: usize = 292;
const VERSION: usize = 808;
const ITEM: usize = 944;
const LENGTH: usize = 960;
const ADD: u32 = 0;
const MODIFY: u32 = 1;
const DELETE: u32 = 2;
const SET_VERSION: u32 = 4;
const HAS_MESSAGE: u32 = 0x1;
const HAS_ICON: u32 = 0x2;
const HAS_TIP: u32 = 0x4;
const HAS_STATE: u32 = 0x8;
const HAS_ITEM: u32 = 0x20;
const HIDDEN: u32 = 0x1;
/// What a program of version 3 or later hears after a click.
const SELECT: u32 = 0x400;
const SETTINGS: &str = r"Control Panel\NotifyIconSettings";

static REQUESTS: Mutex<Vec<Request>> = Mutex::new(Vec::new());
static STAND_IN: OnceLock<u32> = OnceLock::new();
static EXPLORER: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static TRAY: RefCell<Tray> = RefCell::default();
}

enum Request {
    /// A program's change, which Explorer took or refused.
    Change(Change, bool),
    Click(u32, TrayClick, Position),
    Dismiss,
}

struct Explorer {
    tray: HWND,
    id: u32,
    process: OwnedHandle,
}

#[derive(Clone, Copy)]
struct Program {
    owner: HWND,
    number: u32,
    process: u32,
    callback: u32,
    version: u32,
}

struct Icon {
    id: u32,
    item: Option<[u8; 16]>,
    program: Program,
    /// The program's executable, in lower case.
    path: String,
    hidden: bool,
    tip: String,
    image: Option<Vec<u8>>,
    /// Whether the host has its image.
    shown: bool,
}

#[derive(Default)]
struct Tray {
    on: bool,
    standing: bool,
    explorer: Option<Explorer>,
    announced: Option<Instant>,
    icons: Vec<Icon>,
    next: u32,
    watched: Vec<(u32, OwnedHandle)>,
    sent: Option<Vec<TrayIcon>>,
    menu: Option<Menu>,
    settings: Option<(UserKey, OwnedHandle)>,
    known: Vec<Setting>,
}

struct Setting {
    path: String,
    number: Option<u32>,
    item: Option<[u8; 16]>,
    promoted: bool,
}

struct Change {
    message: u32,
    /// The owner's handle as a number, which crosses to the shell's thread.
    owner: isize,
    number: u32,
    item: Option<[u8; 16]>,
    flags: u32,
    callback: u32,
    version: u32,
    hidden: Option<bool>,
    tip: String,
    image: Option<Vec<u8>>,
}

pub(crate) fn click(id: u32, click: TrayClick, at: Position) {
    request(Request::Click(id, click, at));
}

pub(crate) fn dismiss() {
    request(Request::Dismiss);
}

fn request(request: Request) {
    REQUESTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(request);
    // SAFETY: Posting needs no live window; a stale handle fails.
    unsafe {
        let _ = PostMessageW(Some(shell::window()), REQUEST, WPARAM(0), LPARAM(0));
    }
}

pub fn start() -> Result<(), String> {
    // SAFETY: A class with a static window procedure.
    unsafe {
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(standing),
            hInstance: GetModuleHandleW(None).map_err(|e| e.to_string())?.into(),
            lpszClassName: w!("Shell_TrayWnd"),
            ..Default::default()
        });
    }
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("tray".into())
        .spawn(move || {
            let mut message = MSG::default();
            // SAFETY: Peeking makes the thread's queue before its identity
            // goes out, so that no request is lost.
            unsafe {
                let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                let _ = sender.send(GetCurrentThreadId());
            }
            let mut window = None;
            // SAFETY: A plain message loop; the requests are the thread's own
            // messages, without a window.
            while unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool() {
                match message.message {
                    STAND if message.hwnd.is_invalid() && window.is_none() => {
                        window = stand(HWND(message.wParam.0 as *mut _));
                    }
                    SIT if message.hwnd.is_invalid() => {
                        EXPLORER.store(0, Ordering::Release);
                        if let Some(window) = window.take() {
                            // SAFETY: The window this thread made.
                            let _ = unsafe { DestroyWindow(window) };
                        }
                    }
                    // SAFETY: A message this thread took.
                    _ => unsafe {
                        DispatchMessageW(&message);
                    },
                }
            }
        })
        .map_err(|e| format!("cannot start the notification area's thread: {e}"))?;
    let thread = receiver
        .recv()
        .map_err(|_| "the notification area's thread ended".to_string())?;
    let _ = STAND_IN.set(thread);
    Ok(())
}

/// Matches `tray`'s bounds because some programs measure `Shell_TrayWnd`.
fn stand(tray: HWND) -> Option<HWND> {
    let mut rect = RECT::default();
    // SAFETY: Reading a window's place, then a window of this thread.
    let window = unsafe {
        let _ = GetWindowRect(tray, &mut rect);
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("Shell_TrayWnd"),
            None,
            WS_POPUP,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            GetModuleHandleW(None).ok().map(Into::into),
            None,
        )
    }
    .ok()?;
    // SAFETY: Programs of lower integrity may change their icons too.
    let _ = unsafe { ChangeWindowMessageFilterEx(window, WM_COPYDATA, MSGFLT_ALLOW, None) };
    EXPLORER.store(tray.0 as usize, Ordering::Release);
    if let Some(&created) = TASKBAR_CREATED.get() {
        // SAFETY: A broadcast with no data.
        let _ = unsafe { PostMessageW(Some(HWND_BROADCAST), created, WPARAM(0), LPARAM(0)) };
    }
    Some(window)
}

fn stand_in(message: u32, tray: HWND) {
    if let Some(&thread) = STAND_IN.get() {
        // SAFETY: Posting to a thread that lives as long as the agent.
        let _ = unsafe { PostThreadMessageW(thread, message, WPARAM(tray.0 as usize), LPARAM(0)) };
    }
}

pub(super) fn keep(on: bool) {
    TRAY.with_borrow_mut(|tray| tray.keep(on));
}

pub(super) fn wait() {
    let handles: Vec<HANDLE> = TRAY.with_borrow(Tray::handles);
    // SAFETY: Handles the state owns while the call waits on them.
    let woken = unsafe { MsgWaitForMultipleObjects(Some(&handles), false, INFINITE, QS_ALLINPUT) };
    let ended = woken.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
    if ended < handles.len() {
        TRAY.with_borrow_mut(|tray| tray.ended(ended));
    }
}

pub(super) fn message(message: u32, wparam: WPARAM) {
    match message {
        REQUEST => {
            let requests = std::mem::take(&mut *REQUESTS.lock().unwrap_or_else(|p| p.into_inner()));
            for request in requests {
                match request {
                    Request::Change(change, taken) => {
                        TRAY.with_borrow_mut(|tray| tray.apply(change, taken));
                    }
                    Request::Click(id, click, at) => {
                        let program = TRAY.with_borrow(|tray| tray.program(id));
                        let menu = program.and_then(|program| program.click(click, at));
                        TRAY.with_borrow_mut(|tray| tray.menu = menu);
                    }
                    Request::Dismiss => {
                        if let Some(menu) = TRAY.with_borrow_mut(|tray| tray.menu.take()) {
                            menu.dismiss();
                        }
                    }
                }
            }
        }
        WM_TIMER if matches!(wparam.0, SETTLE | SEND) => {
            // SAFETY: The timer this module set.
            let _ = unsafe { KillTimer(Some(shell::window()), wparam.0) };
            TRAY.with_borrow_mut(|tray| match wparam.0 {
                SETTLE => tray.stand(),
                _ => tray.send(),
            });
        }
        _ if TASKBAR_CREATED.get() == Some(&message) => {
            TRAY.with_borrow_mut(Tray::taskbar_created);
        }
        _ => {}
    }
}

unsafe extern "system" fn standing(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_COPYDATA => {
            // SAFETY: The system hands a copy of the sender's data, which
            // lasts until this returns.
            let data = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
            let bytes = match data.lpData.is_null() {
                true => &[][..],
                // SAFETY: The copy's bytes, of the length the system gives.
                false => unsafe {
                    std::slice::from_raw_parts(data.lpData.cast::<u8>(), data.cbData as usize)
                },
            };
            // The icon's handle is good only until the program goes on.
            let change = (data.dwData == NOTIFY).then(|| decode(bytes)).flatten();
            let explorer = HWND(EXPLORER.load(Ordering::Acquire) as *mut _);
            if explorer.is_invalid() {
                return LRESULT(0);
            }
            let mut answer = 0;
            // SAFETY: The message as it came, to Explorer's taskbar; the
            // system copies its data again. Other programs' messages may
            // come meanwhile.
            unsafe {
                SendMessageTimeoutW(
                    explorer,
                    WM_COPYDATA,
                    wparam,
                    lparam,
                    SMTO_ABORTIFHUNG,
                    FORWARD,
                    Some(&mut answer),
                )
            };
            if let Some(change) = change {
                request(Request::Change(change, answer != 0));
            }
            LRESULT(answer as isize)
        }
        // Nobody closes the taskbar.
        WM_CLOSE => LRESULT(0),
        // SAFETY: The window's own message, passed on.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

fn decode(bytes: &[u8]) -> Option<Change> {
    let word = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    if bytes.len() < LENGTH || word(0)? != SIGNATURE {
        return None;
    }
    let flags = word(FLAGS)?;
    // Handles are 32 bits wide and sign-extended.
    let handle = |at: usize| word(at).map(|value| value as i32 as isize);
    let item: [u8; 16] = bytes[ITEM..ITEM + 16].try_into().ok()?;
    let tip: Vec<u16> = bytes[TIP..TIP + TIP_CHARS * 2]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .take_while(|&unit| unit != 0)
        .collect();
    let mask = word(STATE_MASK)?;
    Some(Change {
        message: word(MESSAGE)?,
        owner: handle(OWNER)?,
        number: word(ID)?,
        item: (flags & HAS_ITEM != 0 && item != [0; 16]).then_some(item),
        flags,
        callback: word(CALLBACK)?,
        version: word(VERSION)?,
        hidden: (flags & HAS_STATE != 0 && mask & HIDDEN != 0)
            .then(|| word(STATE).is_some_and(|state| state & HIDDEN != 0)),
        tip: tooltip(&String::from_utf16_lossy(&tip)),
        image: match (flags & HAS_ICON != 0, handle(ICON)?) {
            (true, icon) if icon != 0 => image(HICON(icon as *mut _)),
            _ => None,
        },
    })
}

fn tooltip(text: &str) -> String {
    let mut tip = String::new();
    for c in text.replace("\r\n", "\n").chars() {
        let c = if c.is_control() && c != '\n' { ' ' } else { c };
        if tip.len() + c.len_utf8() > MAX_REASON {
            break;
        }
        tip.push(c);
    }
    tip
}

fn image(icon: HICON) -> Option<Vec<u8>> {
    let mut info = ICONINFO::default();
    // SAFETY: An icon handle a program passed, which fails harmlessly if it
    // is not one; the bitmaps the call makes are deleted below.
    unsafe { GetIconInfo(icon, &mut info) }.ok()?;
    let pixels = |bitmap: HBITMAP, dc: HDC, width: i32, height: i32| {
        let mut header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        // SAFETY: A buffer of the size the header asks for.
        let rows = unsafe {
            GetDIBits(
                dc,
                bitmap,
                0,
                height as u32,
                Some(pixels.as_mut_ptr().cast()),
                &mut header,
                DIB_RGB_COLORS,
            )
        };
        (rows == height).then_some(pixels)
    };
    let png = (|| {
        // A monochrome icon has no colours of its own.
        if info.hbmColor.is_invalid() {
            return None;
        }
        let mut bitmap = BITMAP::default();
        // SAFETY: A bitmap's description into a buffer of its size.
        let described = unsafe {
            GetObjectW(
                info.hbmColor.into(),
                size_of::<BITMAP>() as i32,
                Some((&raw mut bitmap).cast()),
            )
        };
        let (width, height) = (bitmap.bmWidth, bitmap.bmHeight);
        if described == 0 || !(1..=256).contains(&width) || !(1..=256).contains(&height) {
            return None;
        }
        // SAFETY: A memory context for the copies, deleted below.
        let dc = unsafe { CreateCompatibleDC(None) };
        let colours = pixels(info.hbmColor, dc, width, height);
        let mask = pixels(info.hbmMask, dc, width, height);
        // SAFETY: The context made above.
        let _ = unsafe { DeleteDC(dc) };
        let colours = colours?;
        let alpha = colours.chunks(4).any(|pixel| pixel[3] != 0);
        let mut rgba = Vec::with_capacity(colours.len());
        for (at, pixel) in colours.chunks(4).enumerate() {
            // The mask is set where the icon is transparent.
            let opacity = match (alpha, &mask) {
                (true, _) => pixel[3],
                (false, Some(mask)) if mask[at * 4] != 0 => 0,
                (false, _) => 255,
            };
            rgba.extend([pixel[2], pixel[1], pixel[0], opacity]);
        }
        convert::png(width as u32, height as u32, &rgba)
    })();
    // SAFETY: The bitmaps GetIconInfo made.
    unsafe {
        let _ = DeleteObject(info.hbmColor.into());
        let _ = DeleteObject(info.hbmMask.into());
    }
    png.filter(|png| png.len() <= MAX_ICON)
}

fn exists(window: HWND) -> bool {
    // SAFETY: Checking a handle.
    unsafe { IsWindow(Some(window)) }.as_bool()
}

/// A path as Windows keeps it, whose first part may name a known folder by
/// its identity, as `{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}\Steam\steam.exe`.
fn known_path(path: &str) -> Option<String> {
    let Some((folder, rest)) = path.strip_prefix('{').and_then(|path| path.split_once('}')) else {
        return Some(path.to_string());
    };
    let folder = GUID::try_from(folder).ok()?;
    // SAFETY: A known folder's path, freed once copied.
    let base = unsafe {
        let base = SHGetKnownFolderPath(&folder, KF_FLAG_DEFAULT, None).ok()?;
        let copy = base.to_string().ok();
        CoTaskMemFree(Some(base.0.cast()));
        copy?
    };
    Some(base + rest)
}

/// A GUID as text, `{…}`, in the byte order `Shell_NotifyIcon` carries it.
fn guid(text: &str) -> Option<[u8; 16]> {
    let guid = GUID::try_from(text.trim_start_matches('{').trim_end_matches('}')).ok()?;
    let mut bytes = [0; 16];
    bytes[..4].copy_from_slice(&guid.data1.to_le_bytes());
    bytes[4..6].copy_from_slice(&guid.data2.to_le_bytes());
    bytes[6..8].copy_from_slice(&guid.data3.to_le_bytes());
    bytes[8..].copy_from_slice(&guid.data4);
    Some(bytes)
}

fn open(process: u32) -> Option<OwnedHandle> {
    // SAFETY: A handle the caller owns from here.
    unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, process) }
        .ok()
        .map(|handle| unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

impl Tray {
    fn handles(&self) -> Vec<HANDLE> {
        self.explorer
            .iter()
            .map(|explorer| &explorer.process)
            .chain(self.watched.iter().map(|(_, process)| process))
            .chain(self.settings.iter().map(|(_, event)| event))
            .map(|handle| HANDLE(handle.as_raw_handle()))
            .collect()
    }

    fn ended(&mut self, index: usize) {
        let index = match self.explorer {
            Some(_) if index == 0 => {
                // A new Explorer must not meet the window.
                self.forget();
                return;
            }
            Some(_) => index - 1,
            None => index,
        };
        if index < self.watched.len() {
            let (process, _) = self.watched.swap_remove(index);
            self.icons.retain(|icon| icon.program.process != process);
        } else {
            self.reread();
        }
        self.changed();
    }

    fn reread(&mut self) {
        let Some((key, event)) = &self.settings else {
            return;
        };
        key.notify(event);
        self.known = key
            .subkeys()
            .iter()
            .filter_map(|icon| {
                Some(Setting {
                    path: known_path(&key.text(icon, "ExecutablePath")?)?.to_lowercase(),
                    number: key.number(icon, "UID"),
                    item: key.text(icon, "IconGuid").and_then(|item| guid(&item)),
                    promoted: key.number(icon, "IsPromoted") == Some(1),
                })
            })
            .collect();
    }

    fn promoted(&self, icon: &Icon) -> bool {
        self.settings.is_none()
            || self.known.iter().any(|setting| {
                setting.promoted
                    && setting.path == icon.path
                    && match icon.item {
                        Some(item) => setting.item == Some(item),
                        None => setting.number == Some(icon.program.number),
                    }
            })
    }

    fn keep(&mut self, on: bool) {
        let on = on
            && AGENT
                .get()
                .is_some_and(|(shared, _)| shared.with(|agent| agent.allows(Feature::TRAY)));
        if self.on == on {
            return;
        }
        self.on = on;
        match on {
            true => {
                self.settings =
                    UserKey::open(SETTINGS).and_then(|key| Some((key, system::event()?)));
                self.reread();
                self.stand();
            }
            false => {
                self.sit();
                // SAFETY: The thread's own timers.
                unsafe {
                    let _ = KillTimer(Some(shell::window()), SETTLE);
                    let _ = KillTimer(Some(shell::window()), SEND);
                }
                *self = Self {
                    next: self.next,
                    ..Self::default()
                };
            }
        }
    }

    fn stand(&mut self) {
        if !self.on || self.standing {
            return;
        }
        let Some(tray) = shell::primary() else {
            return;
        };
        let id = process(tray);
        let Some(process) = open(id) else {
            return;
        };
        stand_in(STAND, tray);
        self.explorer = Some(Explorer { tray, id, process });
        self.standing = true;
        self.announced = Some(Instant::now());
    }

    fn sit(&mut self) {
        if std::mem::take(&mut self.standing) {
            stand_in(SIT, HWND::default());
        }
    }

    fn forget(&mut self) {
        self.sit();
        self.explorer = None;
        self.icons.clear();
        self.watched.clear();
        self.changed();
    }

    fn taskbar_created(&mut self) {
        if !self.on {
            return;
        }
        let current = shell::primary();
        let echo = self.announced.is_some_and(|at| at.elapsed() < ECHO);
        if self.standing && self.explorer.as_ref().map(|e| e.tray) == current && echo {
            return;
        }
        // Explorer made its taskbar again in the same process.
        if self
            .explorer
            .as_ref()
            .is_some_and(|e| Some(e.tray) != current)
        {
            self.forget();
        }
        if !self.standing {
            // SAFETY: A timer on this thread's window.
            unsafe { SetTimer(Some(shell::window()), SETTLE, SETTLED, None) };
        }
    }

    fn apply(&mut self, change: Change, taken: bool) {
        let explorer = self.explorer.as_ref().map(|explorer| explorer.id);
        let owner = HWND(change.owner as *mut _);
        let process = process(owner);
        if !self.on || Some(process) == explorer || process == 0 {
            return;
        }
        let found = self.icons.iter().position(|icon| match change.item {
            Some(item) => icon.item == Some(item),
            None => {
                icon.item.is_none()
                    && icon.program.owner == owner
                    && icon.program.number == change.number
            }
        });
        let at = match (change.message, found) {
            (DELETE, Some(at)) => {
                self.icons.remove(at);
                self.changed();
                return;
            }
            (SET_VERSION, Some(at)) => {
                self.icons[at].program.version = change.version;
                return;
            }
            (ADD | MODIFY, Some(at)) => at,
            // Explorer refuses to add an icon it has, which a program adds
            // again as the window comes.
            (ADD, None) | (MODIFY, None) if taken || change.message == ADD => {
                if self.icons.len() >= MAX_TRAY || !exists(owner) {
                    return;
                }
                let id = self.next;
                self.next = self.next.wrapping_add(1);
                self.icons.push(Icon {
                    id,
                    item: change.item,
                    program: Program {
                        owner,
                        number: change.number,
                        process,
                        callback: 0,
                        version: 0,
                    },
                    path: applications::executable(process)
                        .unwrap_or_default()
                        .to_lowercase(),
                    hidden: false,
                    tip: String::new(),
                    image: None,
                    shown: false,
                });
                self.watch(process);
                self.icons.len() - 1
            }
            _ => return,
        };
        let icon = &mut self.icons[at];
        if change.item.is_some() {
            icon.program.owner = owner;
            icon.program.number = change.number;
        }
        if change.flags & HAS_MESSAGE != 0 {
            icon.program.callback = change.callback;
        }
        if change.flags & HAS_TIP != 0 {
            icon.tip = change.tip;
        }
        if let Some(hidden) = change.hidden {
            icon.hidden = hidden;
        }
        if change.flags & HAS_ICON != 0 {
            icon.image = change.image;
            icon.shown = false;
        }
        self.changed();
    }

    fn watch(&mut self, process: u32) {
        if self.watched.len() < WATCHED
            && !self.watched.iter().any(|(watched, _)| *watched == process)
            && let Some(handle) = open(process)
        {
            self.watched.push((process, handle));
        }
    }

    fn changed(&self) {
        // SAFETY: A timer on this thread's window, set again on each call.
        unsafe { SetTimer(Some(shell::window()), SEND, QUIET, None) };
    }

    fn send(&mut self) {
        let Some((shared, _)) = AGENT.get() else {
            return;
        };
        // A program that ended without removing its icons.
        self.icons.retain(|icon| exists(icon.program.owner));
        let listed: Vec<TrayIcon> = self
            .icons
            .iter()
            .filter(|icon| !icon.hidden)
            .map(|icon| TrayIcon {
                id: icon.id,
                tip: icon.tip.clone(),
                promoted: self.promoted(icon),
            })
            .collect();
        if self.sent.as_ref() != Some(&listed) {
            shared.with(|agent| agent.tray_icons(listed.clone()));
            self.sent = Some(listed);
        }
        for icon in self
            .icons
            .iter_mut()
            .filter(|icon| !icon.hidden && !icon.shown)
        {
            icon.shown = true;
            if let Some(png) = icon.image.clone() {
                shared.with(|agent| agent.tray_image(icon.id, png));
            }
        }
    }

    fn program(&self, id: u32) -> Option<Program> {
        self.icons
            .iter()
            .find(|icon| icon.id == id && !icon.hidden && icon.program.callback != 0)
            .map(|icon| icon.program)
    }
}

impl Program {
    /// Version 4 icons read coordinates from wparam; older ones read the cursor.
    /// Primary clicks can also open a menu (e.g., Steam).
    fn click(&self, click: TrayClick, at: Position) -> Option<Menu> {
        if !exists(self.owner) {
            return None;
        }
        let heads = heads::heads();
        let head = heads
            .iter()
            .find(|head| head.id == at.head)
            .or(heads.first())?;
        let point = head.point(at.x, at.y);
        let then = match click {
            TrayClick::Right => WM_CONTEXTMENU,
            TrayClick::Left | TrayClick::Double => SELECT,
        };
        let messages: &[u32] = match click {
            TrayClick::Left => &[WM_LBUTTONDOWN, WM_LBUTTONUP],
            TrayClick::Right => &[WM_RBUTTONDOWN, WM_RBUTTONUP],
            TrayClick::Double => &[WM_LBUTTONDBLCLK, WM_LBUTTONUP],
        };
        let then = (self.version >= 3).then_some(then);
        // SAFETY: Reading which window has the foreground.
        let previous = unsafe { GetForegroundWindow() };
        // SAFETY: Moving the pointer, taking the foreground with the agent's
        // hidden window and letting the program take it, then posting to a
        // window that may have gone, which fails harmlessly.
        unsafe {
            let _ = SetCursorPos(point.x, point.y);
            seamless::activate(shell::window());
            let _ = AllowSetForegroundWindow(self.process);
            for &message in messages.iter().chain(then.iter()) {
                let (wparam, lparam) = match self.version >= 4 {
                    true => (
                        (point.x as u16 as usize) | (point.y as u16 as usize) << 16,
                        (message as u16 as isize) | (self.number as u16 as isize) << 16,
                    ),
                    false => (self.number as usize, message as isize),
                };
                let _ = PostMessageW(
                    Some(self.owner),
                    self.callback,
                    WPARAM(wparam),
                    LPARAM(lparam),
                );
            }
        }
        Some(Menu {
            owner: self.owner,
            process: self.process,
            previous,
        })
    }
}

struct Menu {
    owner: HWND,
    process: u32,
    previous: HWND,
}

impl Menu {
    fn dismiss(&self) {
        // SAFETY: Reading which window has the foreground, its thread's
        // state, its visibility, styles and owner.
        let open = unsafe {
            let foreground = GetForegroundWindow();
            let mut state = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let thread = GetWindowThreadProcessId(foreground, None);
            let in_menu = GetGUIThreadInfo(thread, &mut state).is_ok()
                && state.flags.contains(GUI_INMENUMODE);
            // A menu's owner is hidden, and a program's own popup has an
            // owner; a window it opened from the menu is neither. The menu
            // is the program's, or top-most in another of its processes, as
            // a browser's menu such as Steam's is.
            let menu = in_menu
                || !IsWindowVisible(foreground).as_bool()
                || GetWindow(foreground, GW_OWNER).is_ok();
            let topmost = GetWindowLongW(foreground, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
            menu && (process(foreground) == self.process || topmost)
        };
        if !open {
            return;
        }
        let back = match exists(self.previous) && process(self.previous) != self.process {
            true => self.previous,
            false => shell::window(),
        };
        // SAFETY: Posting to a window that may have gone, which fails
        // harmlessly, and giving the foreground back to the window that had
        // it, which ends a menu that follows the foreground.
        unsafe {
            let _ = PostMessageW(Some(self.owner), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            seamless::activate(back);
        }
    }
}
