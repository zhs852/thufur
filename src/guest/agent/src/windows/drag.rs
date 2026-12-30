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

pub(crate) const EVENTS: u32 = WM_APP + 1;
const HIDE: usize = 1;
const QUERY: u32 = 1500;
const SIDE: i32 = 48;
const PRESS: Duration = Duration::from_millis(300);
const LISTING: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Injected {
    None,
    Going,
    Drop,
    Cancel,
}

static INJECTED: AtomicU8 = AtomicU8::new(Injected::None as u8);
static THREAD: AtomicU32 = AtomicU32::new(0);

fn set_injected(state: Injected) {
    INJECTED.store(state as u8, Ordering::SeqCst);
}

thread_local! {
    static WINDOW: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static ASKED: Cell<Option<Position>> = const { Cell::new(None) };
    static DRAGGING: Cell<bool> = const { Cell::new(false) };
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

/// Wakes the drag loop on the drags thread with a synthetic WM_MOUSEMOVE so it
/// re-queries the drop target and source; MK_LBUTTON stays set because targets
/// require it.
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

/// Leaves `guest_drag` intact so the host can still fetch dropped files.
pub(crate) fn guest_ended() {
    if DRAGGING.get()
        && let Some((shared, _)) = AGENT.get()
    {
        shared.with(|agent| agent.drag(Drag::Leave));
    }
    hide();
}

fn screen(position: Position) -> Option<POINT> {
    let heads = super::heads::heads();
    let head = heads.iter().find(|head| head.id == position.head)?;
    Some(head.point(position.x, position.y))
}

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

fn pointer(point: POINT) {
    // SAFETY: Moving the cursor on this session's input desktop.
    let _ = unsafe { SetCursorPos(point.x, point.y) };
}
