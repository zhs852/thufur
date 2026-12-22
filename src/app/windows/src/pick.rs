//! Windows' dialogs that choose files and folders.
use crate::i18n::tr;
use std::{ffi::c_void, path::PathBuf};
use windows::{
    Win32::{
        Foundation::HWND,
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
        UI::Shell::{
            Common::COMDLG_FILTERSPEC, FILEOPENDIALOGOPTIONS, FOS_ALLOWMULTISELECT,
            FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog,
            FileSaveDialog, IFileOpenDialog, IFileSaveDialog, IShellItem, SIGDN_FILESYSPATH,
        },
    },
    core::{HSTRING, PCWSTR},
};

pub fn folder(owner: *mut c_void, title: &str) -> Option<PathBuf> {
    pick(owner, title, FOS_PICKFOLDERS, None).into_iter().next()
}

pub fn folders(owner: *mut c_void, title: &str) -> Vec<PathBuf> {
    pick(owner, title, FOS_PICKFOLDERS | FOS_ALLOWMULTISELECT, None)
}

pub fn any_files(owner: *mut c_void, title: &str) -> Vec<PathBuf> {
    let options = FOS_FILEMUSTEXIST | FOS_ALLOWMULTISELECT;
    pick(owner, title, options, None)
}

/// Files with one of the `filter`'s suffixes, under the name it gives them,
/// or any file.
pub fn files(
    owner: *mut c_void,
    title: &str,
    filter: (&str, &[&str]),
    several: bool,
) -> Vec<PathBuf> {
    let several = if several {
        FOS_ALLOWMULTISELECT
    } else {
        FILEOPENDIALOGOPTIONS::default()
    };
    pick(owner, title, FOS_FILEMUSTEXIST | several, Some(filter))
}

pub fn save(owner: *mut c_void, title: &str, kind: (&str, &str)) -> Option<PathBuf> {
    let (name, suffix) = (HSTRING::from(kind.0), HSTRING::from(kind.1));
    let pattern = HSTRING::from(format!("*.{}", kind.1));
    // SAFETY: As in `pick`.
    let saved = || unsafe {
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(dialog.GetOptions()? | FOS_FORCEFILESYSTEM)?;
        dialog.SetTitle(&HSTRING::from(title))?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: PCWSTR(name.as_ptr()),
            pszSpec: PCWSTR(pattern.as_ptr()),
        }])?;
        dialog.SetDefaultExtension(&suffix)?;
        dialog.SetFileName(&HSTRING::from(format!("thufur.{}", kind.1)))?;
        dialog.Show(Some(HWND(owner)))?;
        path(&dialog.GetResult()?)
    };
    saved().ok()
}

/// Nothing when the user cancels.
fn pick(
    owner: *mut c_void,
    title: &str,
    options: FILEOPENDIALOGOPTIONS,
    filter: Option<(&str, &[&str])>,
) -> Vec<PathBuf> {
    // SAFETY: The UI thread is a COM apartment that WinUI set up, and the
    // dialog runs modally over a live window of this thread.
    let picked = || unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(dialog.GetOptions()? | options | FOS_FORCEFILESYSTEM)?;
        dialog.SetTitle(&HSTRING::from(title))?;
        if let Some((kind, suffixes)) = filter {
            let patterns: Vec<_> = suffixes
                .iter()
                .map(|suffix| format!("*.{suffix}"))
                .collect();
            let names = [HSTRING::from(kind), HSTRING::from(tr("AllFiles"))];
            let specs = [HSTRING::from(patterns.join(";")), HSTRING::from("*.*")];
            let filters: [COMDLG_FILTERSPEC; 2] = std::array::from_fn(|index| COMDLG_FILTERSPEC {
                pszName: PCWSTR(names[index].as_ptr()),
                pszSpec: PCWSTR(specs[index].as_ptr()),
            });
            dialog.SetFileTypes(&filters)?;
        }
        dialog.Show(Some(HWND(owner)))?;
        let items = dialog.GetResults()?;
        let mut paths = Vec::new();
        for index in 0..items.GetCount()? {
            paths.push(path(&items.GetItemAt(index)?)?);
        }
        windows::core::Result::Ok(paths)
    };
    picked().unwrap_or_default()
}

unsafe fn path(item: &IShellItem) -> windows::core::Result<PathBuf> {
    // SAFETY: Windows allocates the name, which is read once and freed.
    unsafe {
        let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = name.to_string().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as *const c_void));
        path.map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG))
    }
}
