//! Windows has no notification for `ClipCursor` changes, so a thread polls
//! the clip rect and cursor state.
use super::{desktop::AGENT, heads};
use std::{thread, time::Duration};
use thufur_guest_protocol::message::{Hold, Position, Rect};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromWindow},
    UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, GUI_INMOVESIZE, GUITHREADINFO, GetClipCursor, GetCursorInfo,
        GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics, GetWindowRect,
        GetWindowThreadProcessId, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    },
};

const LOOK: Duration = Duration::from_millis(100);
/// Looks a hold may miss before it counts as over: Windows lets go of the
/// pointer for a moment as the foreground changes, and programs take it again.
const MISSES: u32 = 3;

pub(crate) fn start() {
    let _ = thread::Builder::new().name("hold".into()).spawn(|| {
        let (mut reported, mut missed, mut pointer) = (None, 0, None);
        loop {
            let now = match held() {
                Some(hold) => {
                    missed = 0;
                    Some(hold)
                }
                None => {
                    missed += 1;
                    reported.filter(|_| missed < MISSES)
                }
            };
            if let Some((shared, _)) = AGENT.get() {
                // The position goes first, so that it is where a host that
                // hears the hold end takes the pointer up.
                if now.is_some() || reported.is_some() {
                    let at = position();
                    if at != pointer {
                        pointer = at;
                        if let Some(at) = at {
                            shared.with(|agent| agent.pointer_position(at));
                        }
                    }
                }
                if now != reported {
                    shared.with(|agent| agent.pointer_held(now));
                    reported = now;
                }
            }
            if now.is_none() {
                pointer = None;
            }
            thread::sleep(LOOK);
        }
    });
}

fn held() -> Option<Hold> {
    let mut clip = RECT::default();
    // SAFETY: A RECT the call fills, and metrics that only read.
    let desktop = unsafe {
        GetClipCursor(&mut clip).ok()?;
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        RECT {
            left,
            top,
            right: left + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: top + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    };
    let clipped = clip.left > desktop.left
        || clip.top > desktop.top
        || clip.right < desktop.right
        || clip.bottom < desktop.bottom;
    let area = match clipped {
        // Windows clips the pointer to the work area itself while the user
        // moves or sizes a window, which no program holds.
        true if moving_or_sizing() => return None,
        true => clip,
        false => full_screen()?,
    };
    let head = heads::holding(&heads::heads(), &area)?;
    let (left, top) = (area.left.max(head.rect.left), area.top.max(head.rect.top));
    let (right, bottom) = (
        area.right.min(head.rect.right),
        area.bottom.min(head.rect.bottom),
    );
    Some(Hold {
        head: head.id,
        frame: Rect {
            x: left - head.rect.left,
            y: top - head.rect.top,
            width: u32::try_from(right - left).ok().filter(|&w| w > 0)?,
            height: u32::try_from(bottom - top).ok().filter(|&h| h > 0)?,
        },
    })
}

/// A game in full screen clips the pointer to its whole monitor, which on a
/// single head is the whole desktop and so no clip at all, and hides it: a
/// hidden pointer over a foreground window that covers its monitor counts as
/// held on that monitor.
fn full_screen() -> Option<RECT> {
    let mut cursor = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: A sized structure the call fills.
    unsafe { GetCursorInfo(&mut cursor) }.ok()?;
    if cursor.flags.0 & CURSOR_SHOWING.0 != 0 {
        return None;
    }
    // SAFETY: A query that takes nothing.
    let window = unsafe { GetForegroundWindow() };
    // The desktop covers its monitor too, and has the pointer hidden while
    // Windows keeps the display off.
    if window.is_invalid() || super::seamless::desktop(window) {
        return None;
    }
    covered(window)
}

pub(super) fn covered(window: HWND) -> Option<RECT> {
    // SAFETY: Queries of a window, which may be gone by now, into structures
    // the calls fill.
    unsafe {
        let mut frame = RECT::default();
        GetWindowRect(window, &mut frame).ok()?;
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONULL);
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info)
            .as_bool()
            .then_some(())?;
        let screen = info.rcMonitor;
        (frame.left <= screen.left
            && frame.top <= screen.top
            && frame.right >= screen.right
            && frame.bottom >= screen.bottom)
            .then_some(screen)
    }
}

fn moving_or_sizing() -> bool {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: Queries of the foreground window's thread, which may be gone by
    // now, into a sized structure the call fills.
    let known = unsafe {
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        thread != 0 && GetGUIThreadInfo(thread, &mut info).is_ok()
    };
    known && info.flags.contains(GUI_INMOVESIZE)
}

fn position() -> Option<Position> {
    let mut point = POINT::default();
    // SAFETY: A POINT the call fills.
    unsafe { GetCursorPos(&mut point) }.ok()?;
    let head = heads::heads().into_iter().find(|head| {
        (head.rect.left..head.rect.right).contains(&point.x)
            && (head.rect.top..head.rect.bottom).contains(&point.y)
    })?;
    Some(Position {
        head: head.id,
        x: (point.x - head.rect.left) as u32,
        y: (point.y - head.rect.top) as u32,
    })
}
