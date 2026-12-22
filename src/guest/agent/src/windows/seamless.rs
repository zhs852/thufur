//! Seamless mode: while the host shows the guest's windows, a thread lists
//! the visible top-level windows front-most first, each on the head that
//! holds most of it, with the minimized ones the taskbar would show, and sends
//! the list and the pointer's shape when they
//! change; it carries out the host's requests on them. Outside seamless mode
//! the thread sleeps until the host asks for the list once, or for one window
//! on a head of its own, which leaves the taskbar and the rest as they are.
//! The desktop's own windows and the taskbar with its own, which [`shell`]
//! keeps out meanwhile, stay out, and an input desktop other than the
//! user's, such as the secure desktop, sends no list. Each window names the
//! head that shows it, when [`capture`] can show it on its own.
use super::{
    applications, capture,
    desktop::AGENT,
    heads::{self, Head},
    shell, system,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};
use thufur_guest_protocol::message::{
    Answer, MAX_REASON, MAX_WINDOWS, PointerShape, Query, Rect, Window, WindowControl, WindowKind,
};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, RECT, WPARAM},
        Graphics::Dwm::{
            DWM_WINDOW_CORNER_PREFERENCE, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
            DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND, DWMWCP_ROUNDSMALL,
            DwmGetWindowAttribute,
        },
        System::{
            Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, SetThreadExecutionState},
            StationsAndDesktops::{
                CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
                GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
            },
            Threading::{AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId},
        },
        UI::{
            Input::KeyboardAndMouse::MOUSEEVENTF_MOVE,
            WindowsAndMessaging::{
                ANIMATIONINFO, BringWindowToTop, CURSOR_SHOWING, CURSORINFO, EnumWindows,
                FindWindowExW, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetCursorInfo,
                GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect,
                GetWindowThreadProcessId, HCURSOR, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND,
                IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE,
                IDC_WAIT, InternalGetWindowText, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
                LoadCursorW, PostMessageW, SC_CLOSE, SPI_GETANIMATION, SPI_SETANIMATION,
                SPIF_SENDCHANGE, SW_MINIMIZE, SW_RESTORE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
                SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetForegroundWindow,
                SetWindowPos, ShowWindowAsync, SystemParametersInfoW, WM_SYSCOMMAND, WS_CAPTION,
                WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
                WS_EX_TRANSPARENT, WS_THICKFRAME,
            },
        },
    },
    core::{BOOL, w},
};

/// How often the windows are listed while the host shows them.
const POLL: Duration = Duration::from_millis(16);
/// How long a window may take to show its first frame on a head of its own.
const FIRST_FRAME: Duration = Duration::from_secs(3);
/// How long a new window may stay off the list waiting for that frame.
const FIRST_PICTURE: Duration = Duration::from_millis(1500);
/// How long a window whose capture ended or starts over keeps naming the
/// head it had, which the host shows until a new one holds its picture.
const LAST_PICTURE: Duration = Duration::from_millis(1500);
/// Windows 11's corner radii at 96 DPI, for windows and for small ones.
const RADIUS: u32 = 8;
const RADIUS_SMALL: u32 = 4;
/// The first build of Windows 11, which rounds windows' corners.
const ROUNDED: u32 = 22000;

/// A window capture should follow.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Target {
    pub id: u64,
    /// Whether the content of a packaged app's frame has joined it. A capture
    /// begun before it did keeps the splash screen, so this starts a new one.
    pub hosted: bool,
}

impl Target {
    fn of(id: u64) -> Self {
        let window = HWND(id as usize as *mut _);
        // SAFETY: Reading a window's children, which fails harmlessly once it
        // is gone; no call sends the window a message.
        let hosted = class(window) == "ApplicationFrameWindow"
            && unsafe {
                FindWindowExW(Some(window), None, w!("Windows.UI.Core.CoreWindow"), None).is_ok()
            };
        Self { id, hosted }
    }
}

enum Request {
    Seamless(bool),
    Control(u64, WindowControl),
    Query(u32, Query),
}

static REQUESTS: OnceLock<Mutex<mpsc::Sender<Request>>> = OnceLock::new();

fn request(request: Request) {
    if let Some(sender) = REQUESTS.get() {
        let _ = sender
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .send(request);
    }
}

pub(crate) fn seamless(on: bool) {
    request(Request::Seamless(on));
}

pub(crate) fn control(id: u64, control: WindowControl) {
    request(Request::Control(id, control));
}

pub(crate) fn query(id: u32, query: Query) {
    request(Request::Query(id, query));
}

pub fn start() -> Result<(), String> {
    let (sender, requests) = mpsc::channel();
    let _ = REQUESTS.set(Mutex::new(sender));
    let rounded = super::system::build() >= ROUNDED;
    thread::Builder::new()
        .name("windows".into())
        .spawn(move || run(&requests, rounded))
        .map(drop)
        .map_err(|e| format!("cannot start the windows' thread: {e}"))
}

fn run(requests: &mpsc::Receiver<Request>, rounded: bool) {
    let mut on = false;
    let mut sent: Option<Option<Vec<Window>>> = None;
    let mut targets: Vec<Target> = Vec::new();
    let mut iconed: HashSet<u64> = HashSet::new();
    let mut pictures = HashMap::new();
    let shapes = shapes();
    let mut shape = None;
    // An agent that ended during seamless mode left the cursors blank and
    // the animation off.
    super::pointer::hide(false);
    animate(true);
    loop {
        let request = match on {
            true => requests.recv_timeout(POLL),
            false => requests
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match request {
            Ok(Request::Seamless(seamless)) => {
                if on != seamless {
                    super::pointer::hide(seamless);
                    display_kept(seamless);
                    shell::seamless(seamless);
                }
                // Each session begins with seamless mode off, which gives
                // back the animation an agent that ended in it turned off.
                if on != seamless || !seamless {
                    animate(!seamless);
                }
                on = seamless;
                sent = None;
                shape = None;
                targets.clear();
                iconed.clear();
                pictures.clear();
                capture::want(Vec::new());
            }
            Ok(Request::Control(id, control)) => carry_out(id, control),
            Ok(Request::Query(id, query)) => {
                let answer = answer(query, on, rounded);
                if let Some((shared, _)) = AGENT.get() {
                    shared.with(|agent| agent.answer(id, answer));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        let Some((shared, _)) = AGENT.get().filter(|_| on) else {
            continue;
        };
        let mut windows = list(rounded);
        let alone = windows.as_deref().and_then(full_screen);
        let mut wanted: Vec<&Window> = windows
            .iter()
            .flatten()
            .filter(|window| !window.minimized && Some(window.id) != alone)
            .collect();
        // Heads go first to windows that may be transparent, whose crops would
        // show the desktop behind them, and last to those that pass the
        // pointer through, which the user does not work in.
        wanted.sort_by_key(|window| match window.kind {
            WindowKind::Overlay => 2,
            _ if window.resizable || window.maximized => 1,
            _ => 0,
        });
        let wanted: Vec<Target> = wanted.iter().map(|w| Target::of(w.id)).collect();
        if wanted != targets {
            capture::want(wanted.clone());
            targets = wanted;
        }
        for window in windows.iter_mut().flatten() {
            window.surface = picture(window, alone);
        }
        if let Some(windows) = &mut windows {
            keep_pictures(windows, &mut pictures);
            iconed.retain(|id| windows.iter().any(|window| window.id == *id));
            for window in windows.iter().filter(|w| w.kind == WindowKind::Normal) {
                if iconed.insert(window.id) {
                    applications::window_icon(window.id);
                }
            }
        }
        if sent.as_ref() != Some(&windows) {
            shared.with(|agent| agent.windows(windows.clone()));
            sent = Some(windows);
        }
        let now = pointer(&shapes);
        if shape != Some(now) {
            shape = Some(now);
            shared.with(|agent| agent.pointer(now));
        }
    }
}

/// What the list has told the host of one window's picture.
struct Picture {
    /// When the window came, or last had its head.
    since: Instant,
    head: Option<u32>,
    listed: bool,
}

/// Keeps the host from showing a crop of the desktop, wallpaper and all, where
/// a window should show only itself. A new or restored window stays off the
/// list until it has a head, and a window whose capture ends first, as when
/// it closes, or starts over, as when the capture's device is lost, keeps
/// naming the head it had unless another window has taken it. One that stays
/// without a head, or that Windows will not capture, goes on as that crop.
fn keep_pictures(windows: &mut Vec<Window>, pictures: &mut HashMap<u64, Picture>) {
    let now = Instant::now();
    pictures.retain(|id, _| windows.iter().any(|window| window.id == *id));
    let taken: Vec<u32> = windows.iter().filter_map(|window| window.surface).collect();
    windows.retain_mut(|window| {
        let new = Picture {
            since: now,
            head: None,
            listed: false,
        };
        let picture = pictures.entry(window.id).or_insert(new);
        if window.minimized {
            *picture = Picture {
                since: now,
                head: None,
                listed: false,
            };
            return true;
        }
        if window.surface.is_some() {
            *picture = Picture {
                since: now,
                // A window's own display head, which showed it in full
                // screen, is no picture to keep once it leaves.
                head: window.surface.filter(|&head| head != window.head),
                listed: true,
            };
            return true;
        }
        if picture.head.is_some_and(|head| !taken.contains(&head))
            && now - picture.since < LAST_PICTURE
            && !capture::refused(window.id)
        {
            window.surface = picture.head;
            return true;
        }
        let waits =
            !picture.listed && now - picture.since < FIRST_PICTURE && !capture::refused(window.id);
        if !waits {
            picture.head = None;
            picture.listed = true;
        }
        !waits
    });
}

/// What the host asked once. In seamless mode every window that can already
/// has its head, and leaving it ends that, so a capture only reads which.
fn answer(query: Query, on: bool, rounded: bool) -> Answer {
    match query {
        Query::Windows => {
            let mut windows = list(rounded);
            let alone = windows.as_deref().and_then(full_screen);
            for window in windows.iter_mut().flatten() {
                window.surface = picture(window, alone);
            }
            Answer::Windows(windows)
        }
        // A window in exclusive full screen has no capture of its own.
        Query::Capture(id) if holds_full_screen(id) => Answer::Captured(None),
        Query::Capture(id) if on => Answer::Captured(capture::surface(id)),
        // SAFETY: Reading a window's state, which fails harmlessly if it is gone.
        Query::Capture(id) if unsafe { IsIconic(HWND(id as usize as *mut _)) }.as_bool() => {
            Answer::Captured(None)
        }
        Query::Capture(id) => {
            capture::want(vec![Target::of(id)]);
            let head = capture::shown(id, FIRST_FRAME);
            if head.is_none() {
                capture::want(Vec::new());
            }
            Answer::Captured(head)
        }
        Query::EndCapture => {
            if !on {
                capture::want(Vec::new());
                capture::released(FIRST_FRAME);
            }
            Answer::Captured(None)
        }
        // The applications' thread answers these.
        Query::Applications => Answer::Applications(Vec::new()),
    }
}

/// Keeps the guest's display on while seamless mode is on, and turns it on
/// if Windows had turned it off: the windows show on the host, whose own
/// display decides when they go dark, while a guest display that went off
/// takes the desktop's head away and leaves nothing on the host to click
/// that would wake it. The request belongs to the windows' thread, which
/// lives as long as the agent, and keeps a display on without turning one
/// on, which takes input: a move that goes nowhere.
fn display_kept(kept: bool) {
    let state = match kept {
        true => ES_CONTINUOUS | ES_DISPLAY_REQUIRED,
        false => ES_CONTINUOUS,
    };
    // SAFETY: A request about the calling thread only.
    unsafe { SetThreadExecutionState(state) };
    if kept {
        super::drag::mouse(MOUSEEVENTF_MOVE);
    }
}

/// Turns off the animation of windows opening, closing and minimizing,
/// during which a window fades over what lies behind it, or gives the user's
/// back: the setting in their profile, which a change for the session leaves
/// as it is, so an agent started again after one that ended in seamless mode
/// gives it back too.
fn animate(animated: bool) {
    let wanted = match animated {
        true => system::get_user(r"Control Panel\Desktop\WindowMetrics", "MinAnimate")
            .and_then(|values| values.first()?.parse().ok())
            .unwrap_or(1),
        false => 0,
    };
    if animation() != Some(wanted) {
        set_animation(wanted);
    }
}

fn animation() -> Option<u32> {
    let mut info = ANIMATIONINFO {
        cbSize: size_of::<ANIMATIONINFO>() as u32,
        iMinAnimate: 0,
    };
    // SAFETY: A sized structure the call fills.
    unsafe {
        SystemParametersInfoW(
            SPI_GETANIMATION,
            info.cbSize,
            Some((&raw mut info).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .ok()?;
    Some(info.iMinAnimate as u32)
}

/// Sets the animation for the session, writing nothing to the user's profile.
fn set_animation(animate: u32) {
    let mut info = ANIMATIONINFO {
        cbSize: size_of::<ANIMATIONINFO>() as u32,
        iMinAnimate: animate as i32,
    };
    // SAFETY: A sized structure the call reads.
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_SETANIMATION,
            info.cbSize,
            Some((&raw mut info).cast()),
            SPIF_SENDCHANGE,
        )
    };
}

fn shapes() -> Vec<(HCURSOR, PointerShape)> {
    [
        (IDC_ARROW, PointerShape::Arrow),
        (IDC_IBEAM, PointerShape::Text),
        (IDC_HAND, PointerShape::Hand),
        (IDC_CROSS, PointerShape::Cross),
        (IDC_WAIT, PointerShape::Wait),
        (IDC_APPSTARTING, PointerShape::Wait),
        (IDC_NO, PointerShape::NotAllowed),
        (IDC_SIZEALL, PointerShape::Move),
        (IDC_SIZENS, PointerShape::ResizeVertical),
        (IDC_SIZEWE, PointerShape::ResizeHorizontal),
        (IDC_SIZENWSE, PointerShape::ResizeDown),
        (IDC_SIZENESW, PointerShape::ResizeUp),
    ]
    .into_iter()
    // SAFETY: Loads a shared system cursor by its identifier.
    .filter_map(|(name, shape)| Some((unsafe { LoadCursorW(None, name) }.ok()?, shape)))
    .collect()
}

fn pointer(shapes: &[(HCURSOR, PointerShape)]) -> PointerShape {
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: A sized structure Windows fills.
    if unsafe { GetCursorInfo(&mut info) }.is_err() {
        return PointerShape::Arrow;
    }
    // A game that draws its own pointer hides the system's.
    if info.flags.0 & CURSOR_SHOWING.0 == 0 || info.hCursor.is_invalid() {
        return PointerShape::Hidden;
    }
    let shape = shapes.iter().find(|(cursor, _)| *cursor == info.hCursor);
    shape.map_or(PointerShape::Arrow, |(_, shape)| *shape)
}

/// Whether the input desktop is the user's, where its windows are.
fn users_desktop() -> bool {
    // SAFETY: A desktop handle closed before return and a buffer of its size.
    unsafe {
        let Ok(desktop) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)
        else {
            return false;
        };
        let mut name = [0u16; 64];
        let mut needed = 0;
        let read = GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            Some(&mut needed),
        );
        let _ = CloseDesktop(desktop);
        let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        read.is_ok() && String::from_utf16_lossy(&name[..end]).eq_ignore_ascii_case("Default")
    }
}

/// The windows the host shows, front-most first, or none off the user's
/// desktop.
fn list(rounded: bool) -> Option<Vec<Window>> {
    unsafe extern "system" fn each(window: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` is the list `list` passed.
        let windows = unsafe { &mut *(data.0 as *mut Vec<HWND>) };
        windows.push(window);
        (windows.len() < 4 * MAX_WINDOWS).into()
    }
    if !users_desktop() {
        return None;
    }
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: The callback fills the list, which outlives the call.
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&raw mut handles as isize));
    }
    let heads = heads::heads();
    // SAFETY: Reading the foreground window, this process's identity and the
    // taskbar's thread.
    let (foreground, process, taskbar) = unsafe {
        let taskbar = shell::primary().map_or(0, |taskbar| GetWindowThreadProcessId(taskbar, None));
        (GetForegroundWindow(), GetCurrentProcessId(), taskbar)
    };
    let windows = handles
        .into_iter()
        .filter_map(|handle| describe(handle, &heads, foreground, (process, taskbar), rounded))
        .take(MAX_WINDOWS)
        .collect();
    Some(windows)
}

/// Whether `window` is the shell's desktop, behind every other window.
pub(super) fn desktop(window: HWND) -> bool {
    matches!(class(window).as_str(), "Progman" | "WorkerW")
}

pub(super) fn class(window: HWND) -> String {
    let mut name = [0u16; 64];
    // SAFETY: A buffer of its length.
    let length = unsafe { GetClassNameW(window, &mut name) };
    String::from_utf16_lossy(&name[..length.max(0) as usize])
}

pub(super) fn process(window: HWND) -> u32 {
    let mut process = 0;
    // SAFETY: Reading a window's process into a local.
    unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    process
}

/// A window's visible frame on the desktop: DWM's, without its shadow.
pub(super) fn visible_frame(window: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: A RECT of the attribute's size.
    let dwm = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
    };
    // SAFETY: The window's rectangle into a RECT.
    if dwm.is_err() && unsafe { GetWindowRect(window, &mut rect) }.is_err() {
        return None;
    }
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

fn describe(
    window: HWND,
    heads: &[Head],
    foreground: HWND,
    (process, taskbar): (u32, u32),
    rounded: bool,
) -> Option<Window> {
    // SAFETY: Reading a window's state, which fails harmlessly once it is
    // gone; no call sends the window a message.
    unsafe {
        let mut owner_process = 0;
        let thread = GetWindowThreadProcessId(window, Some(&mut owner_process));
        if !IsWindowVisible(window).as_bool() {
            return None;
        }
        // The agent's own windows are its drags' and clipboard's, and the
        // taskbar's, such as its buttons' tooltips, come up as the pointer
        // passes the hidden taskbar, whose place the launcher takes.
        if owner_process == process || thread == taskbar {
            return None;
        }
        if shell::tray(window) {
            return None;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return None;
        }
        // The desktop is hidden by not being shown.
        if desktop(window) {
            return None;
        }
        let class = class(window);
        let style = GetWindowLongW(window, GWL_STYLE) as u32;
        let extended = GetWindowLongW(window, GWL_EXSTYLE) as u32;
        let owner = GetWindow(window, GW_OWNER)
            .ok()
            .filter(|owner| !owner.is_invalid());
        let minimized = IsIconic(window).as_bool();
        // The taskbar shows no minimized tool window or owned one.
        if minimized && (owner.is_some() || extended & WS_EX_TOOLWINDOW.0 != 0) {
            return None;
        }
        let (head, frame) = if minimized {
            let empty = Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            };
            (heads.first()?.id, empty)
        } else {
            let rect = visible_frame(window)?;
            let head = heads::holding(heads, &rect)?;
            let frame = Rect {
                x: rect.left - head.rect.left,
                y: rect.top - head.rect.top,
                width: (rect.right - rect.left) as u32,
                height: (rect.bottom - rect.top) as u32,
            };
            (head.id, frame)
        };
        let framed = style & WS_CAPTION.0 == WS_CAPTION.0 || style & WS_THICKFRAME.0 != 0;
        let through = WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0;
        // A window Windows never activates, as a program's own tooltip, is no
        // window to bring forward or focus.
        let aside = WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0;
        let kind = match class.as_str() {
            _ if extended & through == through => WindowKind::Overlay,
            "#32768" => WindowKind::Menu,
            "tooltips_class32" | "Xaml_WindowedPopupClass" if !framed => WindowKind::Tooltip,
            _ if !framed && (owner.is_some() || extended & aside != 0) => WindowKind::Popup,
            _ => WindowKind::Normal,
        };
        let maximized = IsZoomed(window).as_bool();
        let radius = match rounded && !maximized {
            true => corner(window, kind, framed) * dpi(window) / 96,
            false => 0,
        };
        let mut title = [0u16; 256];
        let length = InternalGetWindowText(window, &mut title).max(0) as usize;
        Some(Window {
            id: window.0 as usize as u64,
            head,
            frame,
            radius: radius.min(u32::from(u16::MAX)) as u16,
            kind,
            owner: owner.map(|owner| owner.0 as usize as u64),
            title: display(&String::from_utf16_lossy(&title[..length])),
            maximized,
            minimized,
            resizable: style & WS_THICKFRAME.0 != 0 && !maximized,
            topmost: extended & WS_EX_TOPMOST.0 != 0,
            focused: window == foreground,
            surface: None,
        })
    }
}

/// Whether `window` holds its display in exclusive full screen. Windows then
/// scans the window's own pictures out without composing them, and a capture
/// of it shows black.
fn exclusive(window: HWND) -> bool {
    super::hold::covered(window).is_some() && super::resolution::full_screen()
}

/// The listed window that holds its display in exclusive full screen, if one
/// does: the focused one.
fn full_screen(windows: &[Window]) -> Option<u64> {
    let window = windows
        .iter()
        .find(|window| window.focused && !window.minimized)?;
    exclusive(HWND(window.id as usize as *mut _)).then_some(window.id)
}

/// The head showing only `window`: its own display head while it holds that
/// in exclusive full screen, which covers the head, and else its capture's.
fn picture(window: &Window, alone: Option<u64>) -> Option<u32> {
    if alone == Some(window.id) {
        Some(window.head)
    } else {
        capture::surface(window.id)
    }
}

/// Whether window `id` is the foreground window and holds its display in
/// exclusive full screen.
fn holds_full_screen(id: u64) -> bool {
    // SAFETY: A query that takes nothing.
    let foreground = unsafe { GetForegroundWindow() };
    foreground.0 as usize as u64 == id && exclusive(foreground)
}

/// The window's DPI, which Windows 11, the one that rounds windows, names.
fn dpi(window: HWND) -> u32 {
    type GetDpiForWindow = unsafe extern "system" fn(HWND) -> u32;
    static GET: OnceLock<Option<GetDpiForWindow>> = OnceLock::new();
    // SAFETY: GetDpiForWindow's type, from Windows 10 1607.
    let get = GET.get_or_init(|| unsafe { system::procedure("user32.dll", c"GetDpiForWindow") });
    // SAFETY: Any window handle; a stale one gives 0.
    get.map_or(96, |get| unsafe { get(window) }.max(96))
}

/// Windows 11's corner radius for a window at 96 DPI: what the window asked
/// for, or else what Windows gives its kind.
fn corner(window: HWND, kind: WindowKind, framed: bool) -> u32 {
    let mut preference = DWM_WINDOW_CORNER_PREFERENCE::default();
    // SAFETY: The attribute's type.
    let read = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw mut preference).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        )
    };
    match preference {
        _ if read.is_err() => 0,
        DWMWCP_DONOTROUND => 0,
        DWMWCP_ROUND => RADIUS,
        DWMWCP_ROUNDSMALL => RADIUS_SMALL,
        _ => match kind {
            WindowKind::Normal if framed => RADIUS,
            WindowKind::Menu | WindowKind::Tooltip => RADIUS_SMALL,
            _ => 0,
        },
    }
}

/// A title as a display string: no control characters, and within the
/// protocol's bound.
fn display(title: &str) -> String {
    let mut text = String::new();
    for c in title.chars() {
        let c = if c.is_control() { ' ' } else { c };
        if text.len() + c.len_utf8() > MAX_REASON {
            break;
        }
        text.push(c);
    }
    text
}

fn carry_out(id: u64, control: WindowControl) {
    let window = HWND(id as usize as *mut _);
    // SAFETY: A handle the agent listed; every call checks it again, and
    // nothing waits on the window's thread.
    unsafe {
        if !IsWindow(Some(window)).as_bool() {
            return;
        }
        match control {
            WindowControl::Activate => activate(window),
            WindowControl::Frame(rect) => {
                let heads = heads::heads();
                let (Some(frame), Some(head)) = (
                    visible_frame(window),
                    visible_frame(window).and_then(|frame| heads::holding(&heads, &frame)),
                ) else {
                    return;
                };
                let mut outer = RECT::default();
                if GetWindowRect(window, &mut outer).is_err() {
                    return;
                }
                // The window's rectangle holds its invisible borders as well.
                let left = rect.x + head.rect.left - (frame.left - outer.left);
                let top = rect.y + head.rect.top - (frame.top - outer.top);
                let width =
                    rect.width as i32 + (frame.left - outer.left) + (outer.right - frame.right);
                let height =
                    rect.height as i32 + (frame.top - outer.top) + (outer.bottom - frame.bottom);
                let _ = SetWindowPos(
                    window,
                    None,
                    left,
                    top,
                    width,
                    height,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                );
            }
            WindowControl::Minimize => {
                let _ = ShowWindowAsync(window, SW_MINIMIZE);
            }
            WindowControl::Close => {
                let _ = PostMessageW(
                    Some(window),
                    WM_SYSCOMMAND,
                    WPARAM(SC_CLOSE as usize),
                    LPARAM(0),
                );
            }
        }
    }
}

/// Brings a window to the front with the focus. Windows lets only the
/// foreground's own input take the foreground, so the thread joins the
/// foreground window's input for the call.
pub(super) unsafe fn activate(window: HWND) {
    // SAFETY: The caller's window; the thread detaches before returning.
    unsafe {
        if IsIconic(window).as_bool() {
            let _ = ShowWindowAsync(window, SW_RESTORE);
        }
        let foreground = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let this = GetCurrentThreadId();
        let attached = foreground != 0
            && foreground != this
            && AttachThreadInput(this, foreground, true).as_bool();
        let _ = BringWindowToTop(window);
        let _ = SetForegroundWindow(window);
        if attached {
            let _ = AttachThreadInput(this, foreground, false);
        }
    }
}
