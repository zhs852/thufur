//! The OLE objects of a drag: the host's files as virtual files, which the
//! guest's drop targets read through streams that fetch from the host as
//! they are read; the source that ends an injected drag when the host's
//! ends; and the target that finds a guest drag leaving for the host.
use super::{desktop::AGENT, drag};
use std::{
    ffi::OsString,
    mem::ManuallyDrop,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    ptr::null_mut,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};
use thufur_guest_protocol::{
    StreamId,
    message::Item,
    tree::{Entry, Kind},
};
use windows::{
    Win32::{
        Foundation::{
            DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC,
            DV_E_LINDEX, DV_E_TYMED, E_NOTIMPL, FILETIME, HGLOBAL, OLE_E_ADVISENOTSUPPORTED,
            POINTL, S_FALSE, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION, STG_E_READFAULT,
        },
        System::{
            Com::{
                CoTaskMemAlloc, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IBindCtx,
                IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA,
                ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATFLAG_NONAME,
                STATSTG, STGC, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR,
                STREAM_SEEK_END, STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
            },
            DataExchange::RegisterClipboardFormatW,
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{
                DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropSource, IDropSource_Impl,
                IDropTarget, IDropTarget_Impl, ReleaseStgMedium,
            },
            SystemServices::MODIFIERKEYS_FLAGS,
        },
        UI::Shell::{
            CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT, DragQueryFileW,
            FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI, FD_UNICODE, FD_WRITESTIME, FILEDESCRIPTORW,
            FILEGROUPDESCRIPTORW, HDROP, IDataObjectAsyncCapability,
            IDataObjectAsyncCapability_Impl, SHCreateStdEnumFmtEtc,
        },
    },
    core::{BOOL, HRESULT, PWSTR, Ref, Result, implement},
};

pub(crate) use crate::runtime::{Pipe, PipeWriter};

const CF_HDROP: u16 = 15;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
/// The longest path a file descriptor holds, without its terminator.
const MAX_NAME: usize = 259;

/// Milliseconds since the Unix epoch as a FILETIME.
fn filetime(modified: Option<u64>) -> FILETIME {
    const EPOCH: u64 = 116_444_736_000_000_000;
    let ticks = modified.map_or(0, |millis| EPOCH + millis * 10_000);
    FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    }
}

fn format(name: windows::core::PCWSTR) -> u16 {
    // SAFETY: A terminated name.
    unsafe { RegisterClipboardFormatW(name) as u16 }
}

/// A file of the host's drag, read by a drop target as it fetches.
#[implement(IStream)]
struct Contents {
    offer: u32,
    index: u32,
    entry: Entry,
    reading: Mutex<Reading>,
}

#[derive(Default)]
struct Reading {
    pipe: Option<(Arc<Pipe>, StreamId)>,
    position: u64,
}

impl Contents {
    fn reading(&self) -> MutexGuard<'_, Reading> {
        self.reading.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Drop for Contents {
    /// A reader that leaves early cancels the fetch.
    fn drop(&mut self) {
        let Some((pipe, stream)) = self.reading().pipe.take() else {
            return;
        };
        pipe.close();
        if !pipe.finished()
            && let Some((shared, _)) = AGENT.get()
        {
            shared.with(|agent| agent.cancel(stream));
        }
    }
}

impl ISequentialStream_Impl for Contents_Impl {
    fn Read(&self, buffer: *mut core::ffi::c_void, length: u32, read: *mut u32) -> HRESULT {
        let mut reading = self.reading();
        if reading.pipe.is_none() {
            let Some((shared, guest)) = AGENT.get() else {
                return STG_E_READFAULT;
            };
            let pipe = Arc::new(Pipe::default());
            let item = Item::File(self.index);
            let Some(stream) = guest.fetch_into_pipe(shared, self.offer, item, &pipe) else {
                return STG_E_READFAULT;
            };
            reading.pipe = Some((pipe, stream));
        }
        let pipe = Arc::clone(&reading.pipe.as_ref().expect("started above").0);
        // SAFETY: The caller's buffer holds `length` bytes.
        let buffer =
            unsafe { std::slice::from_raw_parts_mut(buffer.cast::<u8>(), length as usize) };
        let Ok(count) = pipe.read(buffer) else {
            return STG_E_READFAULT;
        };
        reading.position += count as u64;
        if !read.is_null() {
            // SAFETY: The caller's out count.
            unsafe { *read = count as u32 };
        }
        // A short read is the file's end.
        match count == length as usize {
            true => S_OK,
            false => S_FALSE,
        }
    }

    fn Write(&self, _: *const core::ffi::c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for Contents_Impl {
    /// Reports the position; the stream reads forward only.
    fn Seek(&self, offset: i64, origin: STREAM_SEEK, position: *mut u64) -> Result<()> {
        let current = self.reading().position;
        let target = match origin {
            STREAM_SEEK_SET => Some(offset as u64),
            STREAM_SEEK_CUR => current.checked_add_signed(offset),
            STREAM_SEEK_END => self.entry.size.checked_add_signed(offset),
            _ => None,
        };
        if target != Some(current) {
            return Err(STG_E_INVALIDFUNCTION.into());
        }
        if !position.is_null() {
            // SAFETY: The caller's out position.
            unsafe { *position = current };
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(&self, _: Ref<IStream>, _: u64, _: *mut u64, _: *mut u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }

    fn Revert(&self) -> Result<()> {
        Ok(())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, stat: *mut STATSTG, flags: &STATFLAG) -> Result<()> {
        let modified = filetime(self.entry.modified);
        let mut name = PWSTR::null();
        if *flags != STATFLAG_NONAME {
            let file = self.entry.path.rsplit('/').next().unwrap_or_default();
            let wide: Vec<u16> = file.encode_utf16().chain([0]).collect();
            // SAFETY: A fresh allocation the caller frees, filled whole.
            unsafe {
                let copy = CoTaskMemAlloc(wide.len() * 2).cast::<u16>();
                if !copy.is_null() {
                    std::ptr::copy_nonoverlapping(wide.as_ptr(), copy, wide.len());
                    name = PWSTR(copy);
                }
            }
        }
        // SAFETY: The caller's out structure.
        unsafe {
            *stat = STATSTG {
                pwcsName: name,
                r#type: STGTY_STREAM.0 as u32,
                cbSize: self.entry.size,
                mtime: modified,
                ctime: modified,
                atime: modified,
                ..Default::default()
            };
        }
        Ok(())
    }

    fn Clone(&self) -> Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

/// The host's drag as virtual files: a descriptor of the tree and each
/// file's contents as a stream. A target copies them on a thread of its
/// own, so that its progress stays responsive and can cancel, and the drag
/// ends as soon as it drops.
#[implement(IDataObject, IDataObjectAsyncCapability)]
pub(crate) struct Files {
    offer: u32,
    /// The tree's entries a descriptor can name, with their places in it.
    entries: Vec<(u32, Entry)>,
    descriptor: u16,
    contents: u16,
    /// What the shell keeps on the drag, such as its image and the effect
    /// it performed, by format.
    stored: Mutex<Vec<(u16, Stored)>>,
    /// Whether the target copies on its own thread, and is copying.
    asynchronous: AtomicBool,
    copying: AtomicBool,
}

/// A format the shell set on the drag.
enum Stored {
    Global(Vec<u8>),
    Stream(IStream),
}

/// `bytes` in movable global memory.
fn global(bytes: &[u8]) -> Result<HGLOBAL> {
    // SAFETY: A fresh allocation of the bytes' length, written while locked.
    unsafe {
        let global = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let base = GlobalLock(global).cast::<u8>();
        if base.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), base, bytes.len());
        let _ = GlobalUnlock(global);
        Ok(global)
    }
}

impl Files {
    pub(crate) fn new(offer: u32, entries: Vec<Entry>) -> Self {
        let named = entries
            .into_iter()
            .enumerate()
            .filter(|(_, entry)| entry.path.encode_utf16().count() <= MAX_NAME)
            .map(|(index, entry)| (index as u32, entry))
            .collect();
        let copy = DROPEFFECT_COPY.0.to_le_bytes().to_vec();
        Self {
            offer,
            entries: named,
            descriptor: format(CFSTR_FILEDESCRIPTORW),
            contents: format(CFSTR_FILECONTENTS),
            stored: Mutex::new(vec![(
                format(CFSTR_PREFERREDDROPEFFECT),
                Stored::Global(copy),
            )]),
            asynchronous: AtomicBool::new(true),
            copying: AtomicBool::new(false),
        }
    }

    fn formats(&self) -> [FORMATETC; 2] {
        let format = |cf, tymed: i32| FORMATETC {
            cfFormat: cf,
            ptd: null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: tymed as u32,
        };
        [
            format(self.descriptor, TYMED_HGLOBAL.0),
            format(self.contents, TYMED_ISTREAM.0),
        ]
    }

    /// A FILEGROUPDESCRIPTORW of the tree in movable global memory.
    fn descriptor(&self) -> Result<HGLOBAL> {
        let descriptors: Vec<FILEDESCRIPTORW> = self
            .entries
            .iter()
            .map(|(_, entry)| {
                // The structure is packed, so its name is built apart.
                let mut name = [0; 260];
                let path = entry.path.replace('/', "\\");
                for (slot, unit) in name.iter_mut().zip(path.encode_utf16()) {
                    *slot = unit;
                }
                FILEDESCRIPTORW {
                    dwFlags: (FD_ATTRIBUTES.0
                        | FD_FILESIZE.0
                        | FD_WRITESTIME.0
                        | FD_PROGRESSUI.0
                        | FD_UNICODE.0) as u32,
                    dwFileAttributes: match entry.kind {
                        Kind::Directory => FILE_ATTRIBUTE_DIRECTORY,
                        Kind::File => FILE_ATTRIBUTE_NORMAL,
                    },
                    ftLastWriteTime: filetime(entry.modified),
                    nFileSizeHigh: (entry.size >> 32) as u32,
                    nFileSizeLow: entry.size as u32,
                    cFileName: name,
                    ..Default::default()
                }
            })
            .collect();
        let mut bytes = vec![0; std::mem::offset_of!(FILEGROUPDESCRIPTORW, fgd)];
        bytes[..4].copy_from_slice(&(descriptors.len() as u32).to_le_bytes());
        // SAFETY: The descriptors are plain data, read as their bytes.
        bytes.extend_from_slice(unsafe {
            std::slice::from_raw_parts(
                descriptors.as_ptr().cast::<u8>(),
                std::mem::size_of_val(descriptors.as_slice()),
            )
        });
        global(&bytes)
    }
}

impl IDataObject_Impl for Files_Impl {
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        // SAFETY: The caller's format.
        let format = unsafe { &*format };
        if format.cfFormat == self.descriptor && format.tymed & TYMED_HGLOBAL.0 as u32 != 0 {
            return Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 {
                    hGlobal: self.descriptor()?,
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        if format.cfFormat == self.contents && format.tymed & TYMED_ISTREAM.0 as u32 != 0 {
            let file = usize::try_from(format.lindex)
                .ok()
                .and_then(|place| self.entries.get(place))
                .filter(|(_, entry)| entry.kind == Kind::File);
            let Some((index, entry)) = file else {
                return Err(DV_E_LINDEX.into());
            };
            let stream: IStream = Contents {
                offer: self.offer,
                index: *index,
                entry: entry.clone(),
                reading: Mutex::default(),
            }
            .into();
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        let stored = self.stored.lock().unwrap_or_else(|p| p.into_inner());
        match stored.iter().find(|(cf, _)| *cf == format.cfFormat) {
            Some((_, Stored::Global(bytes))) if format.tymed & TYMED_HGLOBAL.0 as u32 != 0 => {
                Ok(STGMEDIUM {
                    tymed: TYMED_HGLOBAL.0 as u32,
                    u: STGMEDIUM_0 {
                        hGlobal: global(bytes)?,
                    },
                    pUnkForRelease: ManuallyDrop::new(None),
                })
            }
            Some((_, Stored::Stream(stream))) if format.tymed & TYMED_ISTREAM.0 as u32 != 0 => {
                Ok(STGMEDIUM {
                    tymed: TYMED_ISTREAM.0 as u32,
                    u: STGMEDIUM_0 {
                        pstm: ManuallyDrop::new(Some(stream.clone())),
                    },
                    pUnkForRelease: ManuallyDrop::new(None),
                })
            }
            _ => Err(DV_E_FORMATETC.into()),
        }
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        // SAFETY: The caller's format.
        let format = unsafe { &*format };
        let known = self
            .formats()
            .iter()
            .any(|ours| ours.cfFormat == format.cfFormat && ours.tymed & format.tymed != 0)
            || self
                .stored
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .any(|(cf, _)| *cf == format.cfFormat);
        match known {
            true => S_OK,
            false => DV_E_FORMATETC,
        }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if !out.is_null() {
            // SAFETY: The caller's out format, whose device must be null.
            unsafe { (*out).ptd = null_mut() };
        }
        E_NOTIMPL
    }

    /// Keeps what the shell sets, in a copy, so that it reads it back.
    fn SetData(
        &self,
        format: *const FORMATETC,
        medium: *const STGMEDIUM,
        release: BOOL,
    ) -> Result<()> {
        // SAFETY: The caller's format and medium, which the object owns once
        // `release` says so and frees here after copying.
        unsafe {
            let (format, medium) = (&*format, &*medium);
            let stored = match medium.tymed {
                tymed if tymed == TYMED_HGLOBAL.0 as u32 => {
                    let global = medium.u.hGlobal;
                    let base = GlobalLock(global).cast::<u8>();
                    let bytes = match base.is_null() {
                        true => Vec::new(),
                        false => std::slice::from_raw_parts(base, GlobalSize(global)).to_vec(),
                    };
                    let _ = GlobalUnlock(global);
                    Some(Stored::Global(bytes))
                }
                tymed if tymed == TYMED_ISTREAM.0 as u32 => {
                    (*medium.u.pstm).clone().map(Stored::Stream)
                }
                _ => None,
            };
            if release.as_bool() {
                ReleaseStgMedium(medium as *const STGMEDIUM as *mut STGMEDIUM);
            }
            let stored = stored.ok_or(windows::core::Error::from(DV_E_TYMED))?;
            let mut kept = self.stored.lock().unwrap_or_else(|p| p.into_inner());
            kept.retain(|(cf, _)| *cf != format.cfFormat);
            kept.push((format.cfFormat, stored));
            Ok(())
        }
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        match direction == DATADIR_GET.0 as u32 {
            // SAFETY: Formats the enumerator copies.
            true => unsafe { SHCreateStdEnumFmtEtc(&self.formats()) },
            false => Err(E_NOTIMPL.into()),
        }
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

impl IDataObjectAsyncCapability_Impl for Files_Impl {
    fn SetAsyncMode(&self, asynchronous: BOOL) -> Result<()> {
        self.asynchronous
            .store(asynchronous.as_bool(), Ordering::SeqCst);
        Ok(())
    }

    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(self.asynchronous.load(Ordering::SeqCst).into())
    }

    fn StartOperation(&self, _: Ref<IBindCtx>) -> Result<()> {
        self.copying.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn InOperation(&self) -> Result<BOOL> {
        Ok(self.copying.load(Ordering::SeqCst).into())
    }

    fn EndOperation(&self, _: HRESULT, _: Ref<IBindCtx>, _: u32) -> Result<()> {
        self.copying.store(false, Ordering::SeqCst);
        Ok(())
    }
}

/// The source of a drag the agent injects: it drops or cancels when the
/// host's drag does, whatever the buttons say.
#[implement(IDropSource)]
pub(crate) struct Source;

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, _: MODIFIERKEYS_FLAGS) -> HRESULT {
        match drag::injected() {
            drag::Injected::Drop => DRAGDROP_S_DROP,
            drag::Injected::Cancel => DRAGDROP_S_CANCEL,
            _ if escape.as_bool() => DRAGDROP_S_CANCEL,
            _ => S_OK,
        }
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// The paths a drag carries as files.
pub fn dropped(data: &IDataObject) -> Vec<PathBuf> {
    let format = FORMATETC {
        cfFormat: CF_HDROP,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    // SAFETY: Asking for the drop's file list in global memory.
    let Ok(mut medium) = (unsafe { data.GetData(&format) }) else {
        return Vec::new();
    };
    // SAFETY: CF_HDROP comes as an HDROP in global memory, released below.
    unsafe {
        let drop = HDROP(medium.u.hGlobal.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        let paths = (0..count)
            .map(|index| {
                let length = DragQueryFileW(drop, index, None) as usize;
                let mut path = vec![0; length + 1];
                DragQueryFileW(drop, index, Some(&mut path));
                PathBuf::from(OsString::from_wide(&path[..length]))
            })
            .collect();
        ReleaseStgMedium(&mut medium);
        paths
    }
}

/// The window that finds a guest drag leaving for the host: a drag that
/// enters it becomes the guest's drag offer, and it accepts no drop, so
/// the drag's source keeps its files.
#[implement(IDropTarget)]
pub(crate) struct Target;

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        let entered = data
            .as_ref()
            .is_some_and(|data| drag::guest_entered(dropped(data)));
        let shown = match entered {
            true => DROPEFFECT_COPY,
            false => DROPEFFECT_NONE,
        };
        // SAFETY: The caller's out effect.
        unsafe { *effect = shown };
        Ok(())
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let shown = match drag::guest_dragging() {
            true => DROPEFFECT_COPY,
            false => DROPEFFECT_NONE,
        };
        // SAFETY: The caller's out effect.
        unsafe { *effect = shown };
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        drag::guest_ended();
        Ok(())
    }

    fn Drop(
        &self,
        _: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        // SAFETY: The caller's out effect.
        unsafe { *effect = DROPEFFECT_NONE };
        drag::guest_ended();
        Ok(())
    }
}
