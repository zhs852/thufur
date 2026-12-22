//! This PC's mouse and its pointer, as WinUI leaves them out: the wheel and
//! the mouse's own motion, the pointer held in place, and the guest's as
//! its shape.
use crate::sdk::Shape;
use std::{cell::Cell, ffi::c_void, ptr::null_mut};
use thufur_manager::display::Pointer;
use windows_sys::Win32::{
    Foundation::{POINT, RECT},
    Graphics::Gdi::{
        BI_BITFIELDS, BITMAPV5HEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
    },
    UI::{
        Input::{
            GetRawInputData, HRAWINPUT,
            KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
            },
            MOUSE_MOVE_ABSOLUTE, MOUSE_VIRTUAL_DESKTOP, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
            RID_INPUT, RIM_TYPEMOUSE, RegisterRawInputDevices,
        },
        WindowsAndMessaging::{
            ClipCursor, CopyImage, CreateIconIndirect, DestroyCursor, GetCursorPos,
            GetSystemMetrics, HCURSOR, ICONINFO, IMAGE_CURSOR, LR_COPYDELETEORG, RI_MOUSE_HWHEEL,
            RI_MOUSE_WHEEL, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
        },
    },
};

/// What the mouse did: its motion, and the wheel's turn up and to the right.
#[derive(Clone, Copy, Default)]
pub struct Motion {
    pub dx: i32,
    pub dy: i32,
    pub up: i32,
    pub right: i32,
}

/// Sends the mouse's own reports to `window`, which has to be active.
pub fn follow(window: usize) {
    let mouse = RAWINPUTDEVICE {
        usUsagePage: 1,
        usUsage: 2,
        dwFlags: 0,
        hwndTarget: window as *mut c_void,
    };
    // SAFETY: One live structure of the size given.
    unsafe { RegisterRawInputDevices(&mouse, 1, size_of::<RAWINPUTDEVICE>() as u32) };
}

thread_local! {
    /// Where a tablet, such as a remote session's, last was.
    static TABLET: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
}

/// Reads the report a WM_INPUT message names.
pub fn motion(report: isize) -> Option<Motion> {
    let mut input = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    // SAFETY: The buffer is of the size given, and holds a mouse's report
    // where the header says so.
    let mouse = unsafe {
        let read = GetRawInputData(
            report as HRAWINPUT,
            RID_INPUT,
            (&raw mut input).cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        );
        if read == u32::MAX || input.header.dwType != RIM_TYPEMOUSE {
            return None;
        }
        input.data.mouse
    };
    let (mut dx, mut dy) = (mouse.lLastX, mouse.lLastY);
    if mouse.usFlags & MOUSE_MOVE_ABSOLUTE != 0 {
        let axes = if mouse.usFlags & MOUSE_VIRTUAL_DESKTOP != 0 {
            [SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN]
        } else {
            [SM_CXSCREEN, SM_CYSCREEN]
        };
        // SAFETY: Only reads the screens' sizes.
        let [width, height] = axes.map(|axis| i64::from(unsafe { GetSystemMetrics(axis) }));
        let at = |value: i32, size: i64| (i64::from(value) * size / 65536) as i32;
        let now = (at(dx, width), at(dy, height));
        let last = TABLET.replace(Some(now)).unwrap_or(now);
        (dx, dy) = (now.0 - last.0, now.1 - last.1);
    }
    // SAFETY: Both views of the union are plain numbers.
    let buttons = unsafe { mouse.Anonymous.Anonymous };
    let turned = i32::from(buttons.usButtonData as i16);
    let wheel = |bit: u32| {
        if u32::from(buttons.usButtonFlags) & bit != 0 {
            turned
        } else {
            0
        }
    };
    Some(Motion {
        dx,
        dy,
        up: wheel(RI_MOUSE_WHEEL),
        right: wheel(RI_MOUSE_HWHEEL),
    })
}

/// Keeps the pointer about where it is, or lets it go.
pub fn hold(on: bool) {
    const ROOM: i32 = 4;
    let mut at = POINT::default();
    // SAFETY: Live structures of this call's.
    unsafe {
        if on && GetCursorPos(&mut at) != 0 {
            ClipCursor(&RECT {
                left: at.x - ROOM,
                top: at.y - ROOM,
                right: at.x + ROOM,
                bottom: at.y + ROOM,
            });
        } else {
            ClipCursor(std::ptr::null());
        }
    }
}

/// Moves the mouse there and back, since WinUI gives the pointer an
/// element's shape only as the mouse moves, by a pixel at the least.
pub fn nudge() {
    let moves = [4, -4].map(|dx| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dwFlags: MOUSEEVENTF_MOVE,
                ..Default::default()
            },
        },
    });
    // SAFETY: Live structures of the count and size given.
    unsafe { SendInput(2, moves.as_ptr(), size_of::<INPUT>() as i32) };
}

/// A shape for this PC's pointer.
pub struct Cursor {
    handle: HCURSOR,
    pub shape: Shape,
}

impl Cursor {
    /// The guest's pointer, each of whose pixels covers `magnification` of
    /// this PC's.
    pub fn new(pointer: &Pointer, magnification: f64) -> Option<Self> {
        if !pointer.visible() {
            return Self::empty();
        }
        let size = [pointer.width(), pointer.height()];
        let pixels = (pointer.pixels().chunks(pointer.stride() as usize))
            .flat_map(|line| &line.as_chunks().0[..size[0] as usize])
            .map(|pixel| straight(*pixel));
        Self::draw(size, pointer.hot(), magnification, pixels)
    }

    pub fn empty() -> Option<Self> {
        Self::draw([32, 32], [0, 0], 1.0, std::iter::empty())
    }

    fn draw(
        [width, height]: [u32; 2],
        [x, y]: [u32; 2],
        magnification: f64,
        pixels: impl Iterator<Item = [u8; 4]>,
    ) -> Option<Self> {
        let header = BITMAPV5HEADER {
            bV5Size: size_of::<BITMAPV5HEADER>() as u32,
            bV5Width: width as i32,
            bV5Height: -(height as i32),
            bV5Planes: 1,
            bV5BitCount: 32,
            bV5Compression: BI_BITFIELDS,
            bV5RedMask: 0x00ff_0000,
            bV5GreenMask: 0x0000_ff00,
            bV5BlueMask: 0x0000_00ff,
            bV5AlphaMask: 0xff00_0000,
            ..Default::default()
        };
        let mut drawn: *mut c_void = null_mut();
        // Without alpha anywhere the mask counts, which leaves the screen.
        let mask = vec![0xffu8; (width.div_ceil(16) * 2 * height) as usize];
        // SAFETY: The header and the mask describe live bitmaps of the size
        // given, whose pixels are written before use, and each object is
        // deleted once.
        let handle = unsafe {
            let color = CreateDIBSection(
                null_mut(),
                (&raw const header).cast(),
                DIB_RGB_COLORS,
                &mut drawn,
                null_mut(),
                0,
            );
            if color.is_null() {
                return None;
            }
            std::slice::from_raw_parts_mut(drawn.cast::<[u8; 4]>(), (width * height) as usize)
                .iter_mut()
                .zip(pixels)
                .for_each(|(to, from)| *to = from);
            let mask = CreateBitmap(width as i32, height as i32, 1, 1, mask.as_ptr().cast());
            let cursor = CreateIconIndirect(&ICONINFO {
                fIcon: 0,
                xHotspot: x,
                yHotspot: y,
                hbmMask: mask,
                hbmColor: color,
            });
            DeleteObject(color);
            DeleteObject(mask);
            let scaled = |size: u32| (f64::from(size) * magnification).round().max(1.0) as i32;
            CopyImage(
                cursor,
                IMAGE_CURSOR,
                scaled(width),
                scaled(height),
                LR_COPYDELETEORG,
            )
        };
        let shape = Shape::new(handle).ok()?;
        Some(Self { handle, shape })
    }
}

impl Drop for Cursor {
    fn drop(&mut self) {
        // SAFETY: The cursor was made here and the window no longer uses it.
        unsafe { DestroyCursor(self.handle) };
    }
}

/// A pixel without its alpha multiplied into its colors, as Windows takes it.
fn straight([blue, green, red, alpha]: [u8; 4]) -> [u8; 4] {
    let color = |value: u8| match alpha {
        0 => 0,
        _ => (u32::from(value) * 255 / u32::from(alpha)).min(255) as u8,
    };
    [color(blue), color(green), color(red), alpha]
}
