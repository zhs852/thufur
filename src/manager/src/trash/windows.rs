use std::path::Path;
use windows::{
    Win32::{System::Com::*, UI::Shell::*},
    core::{HSTRING, Result as WinResult},
};

pub(super) fn trash(path: &Path) -> Result<(), String> {
    let name = HSTRING::from(thufur_platform::plain_path(path).as_os_str());
    // Shell file operations need a single-threaded apartment.
    std::thread::spawn(move || {
        // SAFETY: This thread owns the apartment until all shell objects drop.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
            let result = recycle(&name);
            CoUninitialize();
            result
        }
    })
    .join()
    .map_err(|_| "The Recycle Bin could not be opened.")?
    .map_err(|e| e.to_string())
}

fn recycle(path: &HSTRING) -> WinResult<()> {
    // SAFETY: Both objects stay on this apartment's thread.
    unsafe {
        let operation: IFileOperation =
            CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
        let item: IShellItem = SHCreateItemFromParsingName(path, None)?;
        operation.SetOperationFlags(FOFX_RECYCLEONDELETE | FOFX_EARLYFAILURE | FOF_NO_UI)?;
        operation.DeleteItem(&item, None)?;
        operation.PerformOperations()?;
        if operation.GetAnyOperationsAborted()?.as_bool() {
            return Err(windows::core::Error::from(
                windows::Win32::Foundation::E_ABORT,
            ));
        }
    }
    Ok(())
}
