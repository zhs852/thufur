//! Seamless mode: each of the guest's windows in a window of this PC, while
//! the console shows what the guest can open.
//!
//! Each of the guest's displays stands for what the taskbar leaves of one of
//! this PC's monitors, so every point of the guest's desktop has its place
//! here. The guest moves, sizes, snaps and stacks its windows itself under
//! the pointer it is given, and the windows here follow its list.
mod picture;
mod tray;
mod window;

use super::{display::REFRESH, drop, input::Input, send};
use crate::{
    app::shared,
    keys,
    monitor::Monitor,
    pointer::{self, Motion},
    screen::{self, Viewport},
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::c_void,
    ptr::null_mut,
    rc::Rc,
    time::{Duration, Instant},
};
use thufur_manager::{
    MachineView, Request, WindowControl,
    display::Info,
    guest::{PointerShape, Window, WindowKind},
};
use tray::Tray;
use uuid::Uuid;
use window::{Edges, Icon, Kind};
use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, POINT, WPARAM},
    Graphics::Gdi::{ClientToScreen, InvalidateRect},
    UI::{
        Input::KeyboardAndMouse::{GetKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_MENU},
        WindowsAndMessaging::{
            GW_HWNDNEXT, GetForegroundWindow, GetTopWindow, GetWindow, HWND_TOP, IDC_ARROW,
            IDC_CROSS, IDC_HAND, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS,
            IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, IsIconic, IsWindow, LoadCursorW, SC_MINIMIZE,
            SC_RESTORE, SW_MINIMIZE, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SetCursor, SetForegroundWindow, SetWindowPos, ShowWindow,
            WA_CLICKACTIVE, WM_ACTIVATE, WM_CLOSE, WM_ERASEBKGND, WM_INPUT, WM_KEYDOWN, WM_KEYUP,
            WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL,
            WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
            WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

/// How long the guest has to bring a window to the front that was asked for.
const RAISE: Duration = Duration::from_secs(1);
/// How long an application the user opened has to show its window.
const LAUNCH: Duration = Duration::from_secs(15);

pub struct Seamless {
    id: Uuid,
    input: Rc<Input>,
    screen: screen::Shared,
    /// The console's window.
    console: Cell<usize>,
    /// Whether the guest's displays take the monitors' sizes.
    resizes: Cell<bool>,
    on: Cell<bool>,
    /// The guest's windows, front-most first, or none while it cannot list
    /// them, as at a secure desktop.
    listed: RefCell<Option<Vec<Window>>>,
    windows: RefCell<HashMap<u64, Shown>>,
    pointer: Cell<PointerShape>,
    /// The window the guest was asked to focus, until its list says so.
    asked: Cell<Option<(u64, Instant)>>,
    focused: Cell<Option<u64>>,
    /// Until when a new window comes forward, since the user asked for it.
    launching: Cell<Option<Instant>>,
    tray: RefCell<Option<Tray>>,
    /// The state's number for the guest's notification-area icons.
    icons: Cell<u64>,
    /// Whether the click that ends now was a double one.
    double: Cell<bool>,
    /// What the guest's displays were offered: each one's number, size and
    /// refresh.
    offered: RefCell<Vec<[u32; 4]>>,
}

/// A window here with what it shows of the guest's.
struct Shown {
    window: usize,
    guest: Option<Window>,
    sequence: u64,
    icon: Option<(String, Icon)>,
}

impl Drop for Shown {
    fn drop(&mut self) {
        window::destroy(self.window);
    }
}

impl Seamless {
    pub fn new(id: Uuid, input: Rc<Input>, screen: screen::Shared) -> Rc<Self> {
        Rc::new(Self {
            id,
            input,
            screen,
            console: Cell::default(),
            resizes: Cell::default(),
            on: Cell::default(),
            listed: RefCell::default(),
            windows: RefCell::default(),
            pointer: Cell::default(),
            asked: Cell::default(),
            focused: Cell::default(),
            launching: Cell::default(),
            tray: RefCell::default(),
            icons: Cell::default(),
            double: Cell::default(),
            offered: RefCell::default(),
        })
    }

    pub fn on(&self) -> bool {
        self.on.get()
    }

    /// Whether the guest's windows show, rather than its screen whole.
    pub fn shows(&self) -> bool {
        self.listed.borrow().is_some()
    }

    pub fn start(&self, view: &MachineView, console: usize) {
        self.console.set(console);
        self.resizes.set(view.machine.config.graphics.resizes());
        self.on.set(true);
        send(Request::Seamless {
            id: self.id,
            on: true,
        });
    }

    pub fn stop(&self) {
        if self.on.replace(false) {
            self.hide();
            self.offered.take();
            self.icons.take();
            drop(self.tray.take());
            send(Request::Seamless {
                id: self.id,
                on: false,
            });
        }
    }

    fn hide(&self) {
        self.listed.take();
        self.focused.take();
        // Destroying a window sends it messages that look here.
        drop(self.windows.take());
    }

    /// Follows the guest's windows, pointer and picture.
    pub fn follow(self: &Rc<Self>) {
        let Some(desktop) = (shared().manager.desktop(self.id)).filter(|_| self.on()) else {
            return;
        };
        self.pointer.set(desktop.pointer);
        self.offer();
        let Some(windows) = desktop.windows else {
            let active = self.holds(foreground());
            self.hide();
            if active {
                crate::window::activate(self.console.get());
            }
            return;
        };
        self.listed.replace(Some(windows));
        self.place();
    }

    /// Offers the guest's displays the sizes of their monitors.
    fn offer(&self) {
        if !self.resizes.get() {
            return;
        }
        let physical = shared().settings.lock().unwrap().physical_resolution();
        let sizes: Vec<_> = (self.displays())
            .map(|((head, ..), monitor)| {
                let scale = if physical { 1.0 } else { monitor.scale };
                let [.., width, height] = monitor.work;
                let [width, height] =
                    [width, height].map(|pixels| (f64::from(pixels) / scale).round() as u32);
                [head, width, height, monitor.refresh.unwrap_or(REFRESH)]
            })
            .collect();
        for size @ &[head, width, height, refresh] in &sizes {
            if !self.offered.borrow().contains(size) {
                send(Request::DisplayInfo {
                    id: self.id,
                    info: Info {
                        head,
                        width,
                        height,
                        refresh,
                    },
                });
            }
        }
        self.offered.replace(sizes);
    }

    fn place(self: &Rc<Self>) {
        let Some(listed) = self.listed.borrow().clone() else {
            return;
        };
        let viewports = self.viewports();
        // The front-most comes last, over the others.
        for guest in listed.iter().rev() {
            if guest.kind != WindowKind::Overlay {
                self.place_one(guest, &viewports);
            }
        }
        self.stack(&listed);
        self.show_icons();
        // The focus passes on before its window goes, or Windows would choose.
        self.follow_focus();
        let gone: Vec<Shown> = {
            let mut windows = self.windows.borrow_mut();
            // SAFETY: Only asks about a window.
            let lives = |window: usize| unsafe { IsWindow(window as *mut c_void) } != 0;
            (windows.extract_if(|id, shown| {
                !lives(shown.window) || !listed.iter().any(|guest| guest.id == *id)
            }))
            .map(|(_, shown)| shown)
            .collect()
        };
        drop(gone);
    }

    fn place_one(self: &Rc<Self>, guest: &Window, viewports: &[(u32, Monitor, Viewport)]) {
        let picture = self.picture(guest);
        let kind = Self::kind(guest);
        let shown = (self.windows.borrow().get(&guest.id))
            .map(|shown| (shown.window, shown.guest.clone(), shown.sequence));
        let new = shown.is_none();
        if new
            && (if guest.minimized {
                kind != Kind::Main
            } else {
                picture.is_none()
            })
        {
            return;
        }
        let Some((window, before, drawn)) =
            shown.or_else(|| Some((self.open(guest.id, kind)?, None, 0)))
        else {
            return;
        };
        let handle = window as *mut c_void;
        let changed = |part: fn(&Window) -> u64| before.as_ref().map(part) != Some(part(guest));
        if before.as_ref().map(|before| &before.title) != Some(&guest.title) {
            window::set_title(window, &guest.title);
        }
        if new || changed(|guest| guest.owner.unwrap_or(0)) {
            let owner = guest.owner.and_then(|id| self.window(id));
            window::set_owner(window, owner.unwrap_or(0));
        }
        // SAFETY: Only reads the window's state.
        let minimized = unsafe { IsIconic(handle) } != 0;
        if guest.minimized {
            if new || !minimized {
                let command = if foreground() == window {
                    SW_MINIMIZE
                } else {
                    SW_SHOWMINNOACTIVE
                };
                // SAFETY: The window is this thread's.
                unsafe { ShowWindow(handle, command) };
            }
        } else if let Some((.., viewport)) = viewports.iter().find(|(head, ..)| *head == guest.head)
        {
            if new || minimized {
                // SAFETY: As above.
                unsafe { ShowWindow(handle, SW_SHOWNOACTIVATE) };
            }
            let style = |guest: &Window| {
                u64::from(guest.maximized)
                    | u64::from(guest.resizable) << 1
                    | u64::from(guest.radius) << 2
            };
            if changed(style) {
                window::round(window, f64::from(guest.radius) * viewport.scale);
                if kind != Kind::Menu {
                    window::set_edges(
                        window,
                        // A program in full screen has its display's surface.
                        match (
                            guest.maximized || guest.surface == Some(guest.head),
                            guest.resizable,
                        ) {
                            (true, _) => Edges::None,
                            (_, true) => Edges::Resizable,
                            (_, false) => Edges::Fixed,
                        },
                    );
                }
            }
            if new || changed(|guest| guest.topmost.into()) {
                window::set_topmost(window, guest.topmost || kind == Kind::Menu);
            }
            window::place(window, self.frame(guest, viewport));
        }
        let sequence = picture.map_or(0, |(frame, _)| frame.sequence());
        if sequence != drawn || before.as_ref() != Some(guest) {
            // SAFETY: As above.
            unsafe { InvalidateRect(handle, std::ptr::null(), 0) };
        }
        if let Some(shown) = self.windows.borrow_mut().get_mut(&guest.id) {
            shown.guest = Some(guest.clone());
            shown.sequence = sequence;
        }
    }

    fn kind(guest: &Window) -> Kind {
        match guest.kind {
            WindowKind::Normal if guest.owner.is_some() => Kind::Owned,
            WindowKind::Normal => Kind::Main,
            _ => Kind::Menu,
        }
    }

    fn open(self: &Rc<Self>, id: u64, kind: Kind) -> Option<usize> {
        let seamless = Rc::downgrade(self);
        let window = window::create(
            kind,
            Box::new(move |message, wparam, lparam| {
                seamless.upgrade()?.handle(id, message, wparam, lparam)
            }),
        )?;
        if kind == Kind::Main {
            window::stand_alone(window, &format!("moe.zhs.Thufur.{}.{id}", self.id));
        }
        let seamless = Rc::downgrade(self);
        drop::accept(self.id, window, move |point| {
            seamless.upgrade()?.head_at((point.x, point.y))
        });
        self.windows.borrow_mut().insert(
            id,
            Shown {
                window,
                guest: None,
                sequence: 0,
                icon: None,
            },
        );
        Some(window)
    }

    fn show_icons(&self) {
        for icon in shared().manager.window_icons(self.id) {
            let window = (self.windows.borrow().get(&icon.window))
                .filter(|shown| shown.icon.as_ref().is_none_or(|(png, _)| *png != icon.icon))
                .map(|shown| shown.window);
            let Some(window) = window else {
                continue;
            };
            let made = Icon::new(&icon.icon);
            if let Some(made) = &made {
                made.show(window);
            }
            if let Some(shown) = self.windows.borrow_mut().get_mut(&icon.window) {
                shown.icon = made.map(|made| (icon.icon, made));
            }
        }
    }

    /// Stacks the windows as the guest does, moving only those out of order,
    /// so that the rest stay where they are among other apps'.
    fn stack(&self, listed: &[Window]) {
        let asked = self.asked.get().map(|(id, _)| id);
        let mut order: Vec<_> = {
            let windows = self.windows.borrow();
            (listed.iter().filter(|guest| !guest.minimized))
                .filter_map(|guest| {
                    let topmost = guest.topmost || Self::kind(guest) == Kind::Menu;
                    let window = windows.get(&guest.id)?.window;
                    Some((!topmost, asked != Some(guest.id), window))
                })
                .collect()
        };
        order.sort_by_key(|&(behind, later, _)| (behind, later));
        let mut reached = 0;
        let mut settled = Vec::new();
        // SAFETY: Only walks this PC's windows.
        let mut next = unsafe { GetTopWindow(null_mut()) };
        while !next.is_null() {
            let at = order
                .iter()
                .position(|&(.., window)| window == next as usize);
            if let Some(at) = at.filter(|&at| at >= reached) {
                settled.push(next as usize);
                reached = at;
            }
            // SAFETY: As above.
            next = unsafe { GetWindow(next, GW_HWNDNEXT) };
        }
        let mut above = None;
        for (behind, _, window) in order {
            if !settled.contains(&window) {
                let after = match above {
                    Some((band, after)) if band == behind => after as *mut c_void,
                    _ => HWND_TOP,
                };
                let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                // SAFETY: The windows are this thread's.
                unsafe { SetWindowPos(window as *mut c_void, after, 0, 0, 0, 0, keep) };
            }
            above = Some((behind, window));
        }
    }

    /// The window here that shows the guest's window `id`.
    fn window(&self, id: u64) -> Option<usize> {
        self.windows.borrow().get(&id).map(|shown| shown.window)
    }

    /// Whether `window` is one of the guest's here.
    fn holds(&self, window: usize) -> bool {
        self.tray_window() == Some(window)
            || (self.windows.borrow().values()).any(|shown| shown.window == window)
    }

    /// Follows the focus from one of the guest's windows to another, as when
    /// a program brings one forward, while the user is in the guest or waits
    /// for what they opened.
    fn follow_focus(&self) {
        let focused = (self.listed.borrow().iter().flatten())
            .find(|window| window.focused && window.kind == WindowKind::Normal)
            .map(|window| window.id);
        if let Some((asked, until)) = self.asked.get() {
            if focused != Some(asked) && Instant::now() < until {
                return;
            }
            self.asked.set(None);
        }
        if self.focused.replace(focused) == focused {
            return;
        }
        let window = focused.and_then(|id| self.window(id));
        let front = foreground();
        let waits = front == self.console.get()
            && (self.launching.get()).is_some_and(|until| Instant::now() < until);
        if let Some(window) = window
            && window != front
            && (self.holds(front) || waits)
        {
            self.launching.set(None);
            // SAFETY: A window that has gone makes the call fail.
            unsafe { SetForegroundWindow(window as *mut c_void) };
        }
    }

    fn control(&self, window: u64, control: WindowControl) {
        send(Request::Window {
            id: self.id,
            window,
            control,
        });
    }

    pub fn launch(&self, application: u32) {
        self.launching.set(Some(Instant::now() + LAUNCH));
        send(Request::Launch {
            id: self.id,
            application,
        });
    }

    fn handle(&self, id: u64, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let window = self.window(id)?;
        let [low, high] = [lparam, lparam >> 16].map(|half| i32::from(half as i16));
        match message {
            WM_PAINT => self.paint(id, window),
            WM_ERASEBKGND => return Some(1),
            WM_SETCURSOR => {
                // SAFETY: The system's own cursors, or none.
                unsafe {
                    SetCursor(match self.cursor() {
                        Some(cursor) => LoadCursorW(null_mut(), cursor),
                        None => null_mut(),
                    })
                };
                return Some(1);
            }
            WM_ACTIVATE => {
                let active = wparam & 0xffff != 0;
                self.activate(window, active, lparam as usize);
                if active && self.focused.get() != Some(id) {
                    self.asked.set(Some((id, Instant::now() + RAISE)));
                    // A click reaches the guest, which acts on it itself.
                    if wparam & 0xffff != WA_CLICKACTIVE as usize {
                        self.control(id, WindowControl::Activate);
                    }
                }
            }
            WM_CLOSE => self.control(id, WindowControl::Close),
            WM_SYSCOMMAND => match wparam as u32 & 0xfff0 {
                SC_MINIMIZE => self.control(id, WindowControl::Minimize),
                SC_RESTORE => self.control(id, WindowControl::Activate),
                _ => return None,
            },
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
            | WM_MBUTTONDOWN | WM_MBUTTONUP => {
                self.point(window, wparam, (low, high));
            }
            WM_MOUSEWHEEL => self.input.turn(i32::from((wparam >> 16) as i16), 0),
            WM_MOUSEHWHEEL => self.input.turn(0, i32::from((wparam >> 16) as i16)),
            WM_INPUT => {
                if let Some(motion) = pointer::motion(lparam) {
                    self.input.mouse(Motion {
                        up: 0,
                        right: 0,
                        ..motion
                    });
                }
                return None;
            }
            _ => return self.key(message, wparam, lparam),
        }
        Some(0)
    }

    /// Follows the focus to or from one of the guest's windows; `other` is
    /// the window it comes from or goes to.
    fn activate(&self, window: usize, active: bool, other: usize) {
        if active || !self.holds(other) {
            self.input.activate(window, active);
            self.input.enter(active);
        }
    }

    fn key(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let down = match message {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            _ => return None,
        };
        let bit = |bit: u32| lparam >> bit & 1 != 0;
        // A key that repeats is down already.
        if !(down && bit(30)) {
            let usage = keys::usage((lparam >> 16) as u32 & 0xff, bit(24), wparam as u32);
            // SAFETY: Only reads the keyboard's state.
            let held = |key: u16| unsafe { GetKeyState(key.into()) } < 0;
            let release = held(VK_CONTROL) && held(VK_MENU);
            self.input.press(usage, down, release);
        }
        Some(0)
    }

    /// The pointer's shape over the guest's windows: the guest's.
    fn cursor(&self) -> Option<windows_sys::core::PCWSTR> {
        if self.input.holding() {
            return None;
        }
        Some(match self.pointer.get() {
            PointerShape::Arrow => IDC_ARROW,
            PointerShape::Text => IDC_IBEAM,
            PointerShape::Hand => IDC_HAND,
            PointerShape::Cross => IDC_CROSS,
            PointerShape::Wait => IDC_WAIT,
            PointerShape::NotAllowed => IDC_NO,
            PointerShape::Move => IDC_SIZEALL,
            PointerShape::ResizeVertical => IDC_SIZENS,
            PointerShape::ResizeHorizontal => IDC_SIZEWE,
            PointerShape::ResizeDown => IDC_SIZENWSE,
            PointerShape::ResizeUp => IDC_SIZENESW,
            PointerShape::Hidden => return None,
        })
    }

    fn point(&self, window: usize, held: WPARAM, (x, y): (i32, i32)) {
        const BUTTONS: [(WPARAM, u8); 3] = [(0x01, 1), (0x10, 2), (0x02, 4)];
        let buttons = (BUTTONS.into_iter())
            .filter(|(mask, _)| held & mask != 0)
            .fold(0, |buttons, (_, button)| buttons | button);
        let mut at = POINT { x, y };
        // SAFETY: The window is this thread's and the point is live.
        unsafe {
            if buttons != 0 {
                SetCapture(window as *mut c_void);
            } else {
                ReleaseCapture();
            }
            ClientToScreen(window as *mut c_void, &mut at);
        }
        let (x, y) = (f64::from(at.x), f64::from(at.y));
        if let Some(viewport) = self.viewport_at(x, y) {
            self.input.move_to(viewport.normalized(x, y), buttons);
        }
    }
}

fn foreground() -> usize {
    // SAFETY: Only names a window.
    unsafe { GetForegroundWindow() as usize }
}
