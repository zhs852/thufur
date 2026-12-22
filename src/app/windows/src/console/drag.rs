//! Files dragged out of the guest. They are fetched into a folder as their
//! drag begins, and whoever takes them waits for them once they are dropped.
use std::{
    cell::Cell,
    fs,
    path::PathBuf,
    ptr::null_mut,
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use thufur_agent::windows::clipboard;
use thufur_manager::{Drag, Request, desktop};
use uuid::Uuid;
use windows::{
    Win32::{
        Foundation::{
            DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC,
            E_NOTIMPL, E_OUTOFMEMORY, HGLOBAL, LPARAM, OLE_E_ADVISENOTSUPPORTED, POINT, S_OK,
            STG_E_READFAULT, WPARAM,
        },
        Graphics::Gdi::ScreenToClient,
        System::{
            Com::{
                DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject,
                IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0,
                TYMED_HGLOBAL,
            },
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropSource,
                IDropSource_Impl,
            },
            SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
            Threading::GetCurrentThreadId,
        },
        UI::{
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, VIRTUAL_KEY, VK_ESCAPE, VK_LBUTTON, VK_RBUTTON,
            },
            Shell::SHCreateStdEnumFmtEtc,
            WindowsAndMessaging::{
                DispatchMessageW, GUITHREADINFO, GetCursorPos, GetGUIThreadInfo, GetSystemMetrics,
                MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, PostMessageW, QS_ALLINPUT,
                SM_SWAPBUTTON, TranslateMessage, WM_LBUTTONUP, WM_MOUSEMOVE,
            },
        },
    },
    core::{BOOL, HRESULT, Ref, Result, implement},
};

pub fn send(id: Uuid, event: Drag) {
    super::send(Request::Drag { id, event });
}

/// Drags the files of the guest's drag `token` as this PC's until they are
/// dropped or the drag is given up.
pub fn leave(token: u64) {
    let Some(fetch) = Fetch::start(token) else {
        return;
    };
    let dropped = Rc::new(Cell::new(false));
    let files: IDataObject = Files {
        fetch,
        dropped: Rc::clone(&dropped),
    }
    .into();
    let source: IDropSource = Source { dropped }.into();
    let mut effect = DROPEFFECT_NONE;
    let dragging = AtomicBool::new(true);
    // SAFETY: Only reads which thread this is.
    let thread = unsafe { GetCurrentThreadId() };
    std::thread::scope(|scope| {
        scope.spawn(|| follow(thread, &dragging));
        // SAFETY: Live objects of this thread, which is an OLE apartment.
        let _ = unsafe { DoDragDrop(&files, &source, DROPEFFECT_COPY, &mut effect) };
        dragging.store(false, Ordering::Relaxed);
    });
}

/// Tells the window of `thread` that captures the mouse for a drag where the
/// mouse is, since it stays with WinUI until the button that began the drag
/// goes up.
fn follow(thread: u32, dragging: &AtomicBool) {
    const TICK: Duration = Duration::from_millis(10);
    let mut windows = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let mut at = POINT::default();
    while dragging.load(Ordering::Relaxed) {
        let (message, keys) = if is_down(VK_LBUTTON) {
            (WM_MOUSEMOVE, MK_LBUTTON.0 as usize)
        } else {
            (WM_LBUTTONUP, 0)
        };
        // SAFETY: Live structures, and a message without pointers.
        unsafe {
            if GetGUIThreadInfo(thread, &mut windows).is_ok()
                && !windows.hwndCapture.is_invalid()
                && GetCursorPos(&mut at).is_ok()
                && ScreenToClient(windows.hwndCapture, &mut at).as_bool()
            {
                let at = (at.y as u16 as isize) << 16 | at.x as u16 as isize;
                let window = Some(windows.hwndCapture);
                let _ = PostMessageW(window, message, WPARAM(keys), LPARAM(at));
            }
        }
        std::thread::sleep(TICK);
    }
}

/// Whether `key` is down now, whichever window hears of it.
fn is_down(key: VIRTUAL_KEY) -> bool {
    // SAFETY: Both only read the state of the system.
    unsafe {
        let swapped = key == VK_LBUTTON && GetSystemMetrics(SM_SWAPBUTTON) != 0;
        let key = if swapped { VK_RBUTTON } else { key };
        GetAsyncKeyState(i32::from(key.0)) < 0
    }
}

/// The files of a guest's drag, fetched into a folder that the next drag
/// clears.
struct Fetch {
    paths: Vec<PathBuf>,
    /// Whether all arrived, once that is known.
    arrived: OnceLock<bool>,
}

impl Fetch {
    fn start(token: u64) -> Option<Arc<Self>> {
        let items = desktop::guest_items(token)?;
        let dragged = thufur_mcp::package::folder()?.join("Dragged");
        let _ = fs::remove_dir_all(&dragged);
        let folder = dragged.join(format!("{token:016x}"));
        fs::create_dir_all(&folder).ok()?;
        let fetch = Arc::new(Self {
            paths: items.iter().map(|(name, _)| folder.join(name)).collect(),
            arrived: OnceLock::new(),
        });
        let fetching = Arc::downgrade(&fetch);
        let paths = fetch.paths.clone();
        std::thread::spawn(move || {
            // A drag that was given up leaves nobody to fetch for.
            let cancelled = |_, _| fetching.strong_count() == 0;
            let arrived = (paths.iter().enumerate()).all(|(index, path)| {
                desktop::write_guest_item(token, index, path, &cancelled).is_ok()
            });
            if let Some(fetch) = fetching.upgrade() {
                let _ = fetch.arrived.set(arrived);
            }
            if !arrived {
                let _ = fs::remove_dir_all(&folder);
            }
        });
        Some(fetch)
    }

    /// Waits until the files arrived or failed to, while this thread's
    /// windows go on.
    fn wait(&self) -> bool {
        const TICK: u32 = 50;
        loop {
            if let Some(arrived) = self.arrived.get() {
                return *arrived;
            }
            let mut message = MSG::default();
            // SAFETY: This thread's own messages.
            unsafe {
                MsgWaitForMultipleObjects(None, false, TICK, QS_ALLINPUT);
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    }

    /// A DROPFILES of the paths.
    fn list(&self) -> Vec<u8> {
        const HEADER: u32 = 20;
        let mut list = Vec::new();
        for field in [HEADER, 0, 0, 0, 1] {
            list.extend(field.to_le_bytes());
        }
        for path in &self.paths {
            let path = path.to_string_lossy();
            list.extend(path.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        }
        list.extend([0, 0]);
        list
    }
}

#[implement(IDataObject)]
struct Files {
    fetch: Arc<Fetch>,
    dropped: Rc<Cell<bool>>,
}

const FORMAT: FORMATETC = FORMATETC {
    cfFormat: CF_HDROP.0,
    ptd: null_mut(),
    dwAspect: DVASPECT_CONTENT.0,
    lindex: -1,
    tymed: TYMED_HGLOBAL.0 as u32,
};

impl IDataObject_Impl for Files_Impl {
    /// Targets that look at the files before the drop get their names alone.
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        self.QueryGetData(format).ok()?;
        if self.dropped.get() && !self.fetch.wait() {
            return Err(STG_E_READFAULT.into());
        }
        let list = clipboard::global(&self.fetch.list()).ok_or(E_OUTOFMEMORY)?;
        Ok(STGMEDIUM {
            tymed: FORMAT.tymed,
            u: STGMEDIUM_0 {
                hGlobal: HGLOBAL(list),
            },
            pUnkForRelease: Default::default(),
        })
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        // SAFETY: The caller's format.
        let format = unsafe { &*format };
        if format.cfFormat == FORMAT.cfFormat && format.tymed & FORMAT.tymed != 0 {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        // SAFETY: The caller's out format, whose device must be null.
        unsafe { (*out).ptd = null_mut() };
        E_NOTIMPL
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: Formats the enumerator copies.
        unsafe { SHCreateStdEnumFmtEtc(&[FORMAT]) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[implement(IDropSource)]
struct Source {
    dropped: Rc<Cell<bool>>,
}

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, _: BOOL, _: MODIFIERKEYS_FLAGS) -> HRESULT {
        if is_down(VK_ESCAPE) {
            DRAGDROP_S_CANCEL
        } else if !is_down(VK_LBUTTON) {
            self.dropped.set(true);
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}
