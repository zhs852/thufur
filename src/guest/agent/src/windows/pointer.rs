//! Windows software-composes its cursor into the desktop over captured windows,
//! which would show a second pointer in desktop-cropped windows. Blanking
//! system cursors for the session hides it without touching the user's profile
//! while preserving cursor handles for shape detection.
use windows::Win32::UI::WindowsAndMessaging::{
    CreateCursor, OCR_APPSTARTING, OCR_CROSS, OCR_HAND, OCR_HELP, OCR_IBEAM, OCR_NO, OCR_NORMAL,
    OCR_SIZEALL, OCR_SIZENESW, OCR_SIZENS, OCR_SIZENWSE, OCR_SIZEWE, OCR_UP, OCR_WAIT,
    SPI_SETCURSORS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetSystemCursor, SystemParametersInfoW,
};

const SIZE: usize = 32;

pub(crate) fn hide(hidden: bool) {
    if !hidden {
        // SAFETY: A request without a buffer.
        let _ = unsafe {
            SystemParametersInfoW(
                SPI_SETCURSORS,
                0,
                None,
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        return;
    }
    // Every pixel keeps what lies under it.
    let and = [0xffu8; SIZE * SIZE / 8];
    let xor = [0u8; SIZE * SIZE / 8];
    for id in [
        OCR_NORMAL,
        OCR_IBEAM,
        OCR_WAIT,
        OCR_CROSS,
        OCR_UP,
        OCR_SIZENWSE,
        OCR_SIZENESW,
        OCR_SIZEWE,
        OCR_SIZENS,
        OCR_SIZEALL,
        OCR_NO,
        OCR_HAND,
        OCR_APPSTARTING,
        OCR_HELP,
    ] {
        // SAFETY: Two planes of the cursor's size; Windows takes the new
        // cursor, destroying it once its image is copied.
        unsafe {
            if let Ok(cursor) = CreateCursor(
                None,
                0,
                0,
                SIZE as i32,
                SIZE as i32,
                and.as_ptr().cast(),
                xor.as_ptr().cast(),
            ) {
                let _ = SetSystemCursor(cursor, id);
            }
        }
    }
}
