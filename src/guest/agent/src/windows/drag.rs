//! Files dragged between the guest and the host, on a thread of their own
//! with OLE. The host's drag becomes a drag the agent starts at the host's
//! position, of virtual files a drop target reads as it fetches them. When
//! the host's pointer leaves the guest with a button held, a small window
//! appears under the guest's pointer: a guest drag that enters it becomes
//! the guest's drag offer, and the host takes the drag from there.
use super::{
    desktop::{AGENT, DragEvent},
    ole,
};
use crate::Drag;
use std::{
    cell::Cell,
    sync::Arc,
    sync::atomic::{AtomicU8, AtomicU32, Ordering},
    thread,
    time::{Duration, Instant},
};
use thufur_guest_protocol::{
    listing::Listing,
    message::{self, Item, Outcome, Position, Purpose},
    transfer::Bytes,
    tree,
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::ScreenToClient,
        System::{
            LibraryLoader::GetModuleHandleW,
            Ole::{
                DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropTarget, OleInitialize,
                RegisterDragDrop,
            },
            SystemServices::MK_LBUTTON,
            Threading::GetCurrentThreadId,
        },
        UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTDOWN,
            MOUSEEVENTF_LEFTUP, MOUSEINPUT, SendInput,
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GUITHREADINFO, GetCursorPos,
            GetGUIThreadInfo, GetMessageW, HWND_TOPMOST, KillTimer, LWA_ALPHA, MSG,
            MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, PostMessageW, QS_ALLINPUT,
            RegisterClassW, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetCursorPos,
            SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, WM_APP, WM_LBUTTONDOWN,
            WM_MOUSEMOVE, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_POPUP,
        },
    },
    core::w,
};

/// The host's drag events wait in the desktop's queue.
pub(crate) const EVENTS: u32 = WM_APP + 1;
/// The timer that hides the window when no guest drag enters it.
const HIDE: usize = 1;
/// How long the window waits for a guest drag.
const QUERY: u32 = 1500;
const SIDE: i32 = 48;
/// How long the window waits for the press an injected drag holds.
const PRESS: Duration = Duration::from_millis(300);
/// How long a drag's listing may take to arrive.
const LISTING: Duration = Duration::from_secs(10);

/// How the drag the agent injects for the host stands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Injected {
    None,
    Going,
    Drop,
    Cancel,
}

/// The injected drag's state, which the host's events change from the
/// carrier's thread while the drag's own loop runs on the drags' thread.
static INJECTED: AtomicU8 = AtomicU8::new(Injected::None as u8);
/// The drags' thread, whose loop runs the injected drag.
static THREAD: AtomicU32 = AtomicU32::new(0);

fn set_injected(state: Injected) {
    INJECTED.store(state as u8, Ordering::SeqCst);
}

thread_local! {
    static WINDOW: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    /// Where the host asked about a guest drag, until the window hides.
    static ASKED: Cell<Option<Position>> = const { Cell::new(None) };
    /// Whether a guest drag is over the window as the guest's drag offer.
    static DRAGGING: Cell<bool> = const { Cell::new(false) };
    /// Whether the window took the left button an injected drag holds.
    static PRESSED: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn injected() -> Injected {
    match INJECTED.load(Ordering::SeqCst) {
        1 => Injected::Going,
        2 => Injected::Drop,
        3 => Injected::Cancel,
        _ => Injected::None,
    }
}

/// Moves or ends the injected drag as the host's drag does, from the
/// carrier's thread. The drag's loop gets a message of its own each time,
/// after which it looks for the target under the pointer and asks the
/// source whether to go on; the left button stays down until the drop is
/// done, since targets read it as the drag's.
pub(crate) fn host_event(event: Drag) {
    if injected() != Injected::Going {
        return;
    }
    match event {
        Drag::Move(position) => {
            if let Some(point) = screen(position) {
                pointer(point);
            }
        }
        Drag::Drop => set_injected(Injected::Drop),
        Drag::Leave => set_injected(Injected::Cancel),
        Drag::Enter(_) => return,
    }
    // The loop reads the message as Windows would send it: to the window
    // that captured the pointer, in its client pixels.
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let mut at = POINT::default();
    // SAFETY: Reading the drags' thread's capture and the cursor, and
    // posting to that window.
    unsafe {
        if GetGUIThreadInfo(THREAD.load(Ordering::SeqCst), &mut info).is_err()
            || info.hwndCapture.is_invalid()
            || GetCursorPos(&mut at).is_err()
        {
            return;
        }
        let _ = ScreenToClient(info.hwndCapture, &mut at);
        let position = (at.y as u16 as isize) << 16 | at.x as u16 as isize;
        let held = WPARAM(MK_LBUTTON.0 as usize);
        let _ = PostMessageW(Some(info.hwndCapture), WM_MOUSEMOVE, held, LPARAM(position));
    }
}

pub(crate) fn guest_dragging() -> bool {
    DRAGGING.get()
}

/// Starts the drags' thread and waits until its window exists.
pub fn start() -> Result<(), String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::Builder::new()
        .name("drags".into())
        .spawn(move || {
            // SAFETY: Naming this thread.
            THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
            let window = create();
            let _ = sender.send(window.is_ok());
            if let Ok(window) = window {
                WINDOW.set(window);
                if let Some((_, guest)) = AGENT.get() {
                    guest.state().drag_window = window.0 as usize;
                }
                pump();
            }
        })
        .map_err(|error| error.to_string())?;
    match receiver.recv() {
        Ok(true) => Ok(()),
        _ => Err("the drag window could not be created".into()),
    }
}

fn create() -> windows::core::Result<HWND> {
    // SAFETY: OLE on this thread, a class of this module with a static
    // window procedure, and a hidden layered popup of that class that is
    // nearly transparent, so that it still takes drags.
    unsafe {
        OleInitialize(None)?;
        let instance = GetModuleHandleW(None)?;
        let class = w!("ThufurAgentDrag");
        let description = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&description);
        let window = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            class,
            WS_POPUP,
            0,
            0,
            SIDE,
            SIDE,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        SetLayeredWindowAttributes(window, Default::default(), 1, LWA_ALPHA)?;
        let target: IDropTarget = ole::Target.into();
        RegisterDragDrop(window, &target)?;
        Ok(window)
    }
}

fn pump() {
    // SAFETY: A plain message loop on the window's thread.
    unsafe {
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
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
    match message {
        EVENTS => {
            events();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            PRESSED.set(true);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == HIDE => {
            if !DRAGGING.get() {
                hide();
            }
            LRESULT(0)
        }
        // SAFETY: The default handling of every other message.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

/// Starts the host's drags and answers its questions, in order.
fn events() {
    let Some((_, guest)) = AGENT.get() else {
        return;
    };
    loop {
        let Some(event) = guest.state().drag_events.pop_front() else {
            return;
        };
        match event {
            DragEvent::Enter(drag) if injected() == Injected::None => inject(drag),
            DragEvent::Enter(_) => {}
            DragEvent::Query(position) => ask(position),
            // A guest drag over the window enters the next epoch's host
            // only once it enters the window again.
            DragEvent::Reset => hide(),
        }
    }
}

/// Drags the host's files in the guest from where the host's drag
/// entered, until the host's drag drops or leaves.
fn inject(drag: message::Drag) {
    let Some((shared, guest)) = AGENT.get() else {
        return;
    };
    if guest.state().host_drag != Some(drag.offer) {
        return;
    }
    let listing = Bytes::new(usize::MAX);
    let deadline = Instant::now() + LISTING;
    let outcome = guest.fetch(
        shared,
        drag.offer,
        Item::Tree,
        Box::new(listing.clone()),
        || Instant::now() < deadline,
    );
    let entries = match outcome {
        Some(Outcome::Complete) => tree::decode(&listing.take()).ok(),
        _ => None,
    };
    let position = Position {
        head: drag.head,
        x: drag.x,
        y: drag.y,
    };
    let (Some(entries), Some(point)) = (entries, screen(position)) else {
        return;
    };
    let data: windows::Win32::System::Com::IDataObject =
        ole::Files::new(drag.offer, entries).into();
    let source: windows::Win32::System::Ole::IDropSource = ole::Source.into();
    // Drop targets take a drag only while a button holds it. The window
    // takes the press, so that nothing under it sees a click, and hides
    // before the drag's loop captures the pointer, which the press makes
    // its own thread's.
    pointer(point);
    show(point);
    PRESSED.set(false);
    mouse(MOUSEEVENTF_LEFTDOWN);
    let deadline = Instant::now() + PRESS;
    while !PRESSED.get() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let mut message = MSG::default();
        // SAFETY: Handling this thread's messages while the press arrives,
        // and sleeping until another does or the press is late.
        unsafe {
            if PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            } else {
                MsgWaitForMultipleObjects(None, false, left.as_millis() as u32, QS_ALLINPUT);
            }
        }
    }
    hide();
    set_injected(Injected::Going);
    let mut effect = DROPEFFECT_NONE;
    // SAFETY: Live objects; the drag's loop runs on this OLE thread.
    let _ = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) };
    mouse(MOUSEEVENTF_LEFTUP);
    set_injected(Injected::None);
}

/// Shows the window under the guest's pointer where the host's left, for a
/// guest drag to enter.
fn ask(position: Position) {
    let Some(point) = screen(position) else {
        return;
    };
    ASKED.set(Some(position));
    show(point);
    // SAFETY: The thread's own window.
    unsafe { SetTimer(Some(WINDOW.get()), HIDE, QUERY, None) };
    // The source's drag loop looks for a target only as the pointer moves.
    pointer(POINT {
        x: point.x + 1,
        ..point
    });
    pointer(point);
}

/// Shows the window centered on `point`, above every other.
fn show(point: POINT) {
    // SAFETY: The thread's own window.
    unsafe {
        let _ = SetWindowPos(
            WINDOW.get(),
            Some(HWND_TOPMOST),
            point.x - SIDE / 2,
            point.y - SIDE / 2,
            SIDE,
            SIDE,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

fn hide() {
    let window = WINDOW.get();
    ASKED.set(None);
    DRAGGING.set(false);
    // SAFETY: The thread's own window.
    unsafe {
        let _ = KillTimer(Some(window), HIDE);
        let _ = ShowWindow(window, SW_HIDE);
    }
}

/// A guest drag of `paths` entered the window: it becomes the guest's drag
/// offer, entering the host where the host asked.
pub(crate) fn guest_entered(paths: Vec<std::path::PathBuf>) -> bool {
    // The agent's own drag passes over the window as it starts.
    if injected() != Injected::None {
        return false;
    }
    let (Some((shared, guest)), Some(position)) = (AGENT.get(), ASKED.get()) else {
        return false;
    };
    let Ok(listing) = Listing::walk(&paths) else {
        return false;
    };
    let entries = listing.entries.clone();
    let Ok(Some(offer)) =
        shared.with(|agent| agent.offer(Purpose::Drag, Vec::new(), Some(entries)))
    else {
        return false;
    };
    guest.state().guest_drag = Some((offer, Arc::new(listing)));
    let entered = message::Drag {
        offer,
        head: position.head,
        x: position.x,
        y: position.y,
    };
    shared.with(|agent| agent.drag(Drag::Enter(entered)));
    DRAGGING.set(true);
    true
}

/// The guest drag left the window or dropped on it: the host's drag no
/// longer follows it, though its files stay for the host to fetch.
pub(crate) fn guest_ended() {
    if DRAGGING.get()
        && let Some((shared, _)) = AGENT.get()
    {
        shared.with(|agent| agent.drag(Drag::Leave));
    }
    hide();
}

/// The desktop point of a position on a head.
fn screen(position: Position) -> Option<POINT> {
    let heads = super::heads::heads();
    let head = heads.iter().find(|head| head.id == position.head)?;
    Some(head.point(position.x, position.y))
}

/// Sends the mouse input `flags` where the pointer is: a press or release of
/// the left button, or a move that goes nowhere.
pub(super) fn mouse(flags: MOUSE_EVENT_FLAGS) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    // SAFETY: One input of its own size.
    unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
}

/// Moves the pointer to `point`, which the window under it, or the one
/// that captured the pointer, sees as a mouse move.
fn pointer(point: POINT) {
    // SAFETY: Moving the cursor on this session's input desktop.
    let _ = unsafe { SetCursorPos(point.x, point.y) };
}
