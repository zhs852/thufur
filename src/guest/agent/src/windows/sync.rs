//! The shared folder on Windows: a Cloud Files sync root in the user's
//! profile, where the host's items appear as placeholders that list their
//! folders as Explorer opens them and fill with the host's bytes as
//! programs read them. A directory watcher sends the guest's new and
//! changed files to the host, Cloud Files reports deletes and renames,
//! and the host's change notices update the placeholders.
//!
//! A placeholder's identity is the host's time for the version it holds,
//! which a write sends as its base, so the host finds a conflict.
use super::{
    desktop::AGENT,
    ole::{Pipe, PipeWriter},
    system::{self, wide, wide_path},
};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use thufur_guest_protocol::{
    message::{FolderAnswer, FolderChange, Shared},
    tree::{self, Entry, Kind},
};
use windows::{
    Storage::{
        Provider::{
            StorageProviderHardlinkPolicy, StorageProviderHydrationPolicy,
            StorageProviderInSyncPolicy, StorageProviderPopulationPolicy,
            StorageProviderSyncRootInfo, StorageProviderSyncRootManager,
        },
        StorageFolder,
    },
    Win32::{
        Foundation::{HANDLE, NTSTATUS},
        Storage::{
            CloudFilters::{
                CF_CALLBACK_INFO, CF_CALLBACK_PARAMETERS, CF_CALLBACK_REGISTRATION,
                CF_CALLBACK_TYPE_FETCH_DATA, CF_CALLBACK_TYPE_FETCH_PLACEHOLDERS,
                CF_CALLBACK_TYPE_NONE, CF_CALLBACK_TYPE_NOTIFY_DELETE,
                CF_CALLBACK_TYPE_NOTIFY_RENAME, CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH,
                CF_CONNECTION_KEY, CF_CONVERT_FLAG_MARK_IN_SYNC, CF_CREATE_FLAG_NONE,
                CF_FS_METADATA, CF_OPERATION_INFO, CF_OPERATION_PARAMETERS,
                CF_OPERATION_PARAMETERS_0, CF_OPERATION_PARAMETERS_0_0,
                CF_OPERATION_PARAMETERS_0_4, CF_OPERATION_PARAMETERS_0_6,
                CF_OPERATION_PARAMETERS_0_7,
                CF_OPERATION_TRANSFER_PLACEHOLDERS_FLAG_DISABLE_ON_DEMAND_POPULATION,
                CF_OPERATION_TYPE, CF_OPERATION_TYPE_ACK_DELETE, CF_OPERATION_TYPE_ACK_RENAME,
                CF_OPERATION_TYPE_TRANSFER_DATA, CF_OPERATION_TYPE_TRANSFER_PLACEHOLDERS,
                CF_PLACEHOLDER_BASIC_INFO, CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC,
                CF_PLACEHOLDER_CREATE_INFO, CF_PLACEHOLDER_INFO_BASIC,
                CF_PLACEHOLDER_STATE_IN_SYNC, CF_PLACEHOLDER_STATE_PARTIAL,
                CF_PLACEHOLDER_STATE_PLACEHOLDER, CF_UPDATE_FLAG_DEHYDRATE,
                CF_UPDATE_FLAG_MARK_IN_SYNC, CfConnectSyncRoot, CfConvertToPlaceholder,
                CfCreatePlaceholders, CfDisconnectSyncRoot, CfExecute, CfGetPlaceholderInfo,
                CfGetPlaceholderStateFromAttributeTag, CfUpdatePlaceholder,
            },
            FileSystem::{
                FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_OLD_NAME, FILE_ATTRIBUTE_TAG_INFO,
                FILE_BASIC_INFO, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
                FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION,
                FileAttributeTagInfo, GetFileInformationByHandleEx, ReadDirectoryChangesW,
            },
        },
        System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
    },
    core::{HSTRING, PCWSTR, w},
};

/// The folder's name in the user's profile.
const FOLDER: &str = "Thufur";
/// The agent's icon group, which its build embeds.
const ICON: u32 = 1;
const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_ALL: u32 = 0x7;
const SHARING_VIOLATION: i32 = 32;
const STATUS_SUCCESS: NTSTATUS = NTSTATUS(0);
const STATUS_UNSUCCESSFUL: NTSTATUS = NTSTATUS(0xC000_0001_u32 as i32);
const STATUS_ACCESS_DENIED: NTSTATUS = NTSTATUS(0xC000_0022_u32 as i32);
/// Bytes of a file's data in one transfer; Cloud Files takes whole 4 KiB
/// pages but at the file's end.
const CHUNK: usize = 1 << 20;
/// How long a change rests before it is sent, so that a file being written
/// goes once it is complete.
const SETTLE: Duration = Duration::from_millis(800);
/// How long a request waits for the host.
const ANSWER: Duration = Duration::from_secs(120);

pub(crate) enum Event {
    Share(Vec<Shared>),
    Changed(Vec<String>),
    Disconnected,
    /// Paths the guest changed, from the directory watcher.
    Local(Vec<String>),
}

static EVENTS: OnceLock<Mutex<mpsc::Sender<Event>>> = OnceLock::new();

pub(crate) fn event(event: Event) {
    if let Some(sender) = EVENTS.get() {
        let _ = sender.lock().unwrap_or_else(|p| p.into_inner()).send(event);
    }
}

/// The connected sync root and what the callbacks need of it.
struct Root {
    path: PathBuf,
    /// The root's path below its volume, as callbacks name files.
    normalized: String,
    items: Vec<Shared>,
    /// Paths the agent itself deletes or moves, whose notifications it
    /// answers without asking the host.
    own: HashSet<String>,
}

static ROOT: Mutex<Option<Root>> = Mutex::new(None);

fn root() -> MutexGuard<'static, Option<Root>> {
    ROOT.lock().unwrap_or_else(|p| p.into_inner())
}

/// Whether this Windows has Cloud Files, from 10 1709 on. The agent links
/// its library delayed, so that it loads on the Windows before.
pub fn available() -> bool {
    // SAFETY: A terminated name, searched for in System32 alone; the library
    // stays loaded for the delayed calls.
    unsafe { LoadLibraryExW(w!("cldapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.is_ok()
}

pub fn start() -> Result<(), String> {
    let (sender, events) = mpsc::channel();
    EVENTS
        .set(Mutex::new(sender))
        .map_err(|_| "the shared folder started twice".to_string())?;
    thread::Builder::new()
        .name("shared folder".into())
        .spawn(move || run(events))
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn run(events: mpsc::Receiver<Event>) {
    let mut connection: Option<CF_CONNECTION_KEY> = None;
    let mut local: Vec<String> = Vec::new();
    let mut since = Instant::now();
    loop {
        let event = match events.recv_timeout(SETTLE) {
            Ok(event) => Some(event),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        match event {
            Some(Event::Share(items)) => {
                let sharing = !items.is_empty();
                // Windows shows placeholders as such only once connected.
                if connection.is_none() && (sharing || folder().is_dir()) {
                    connection = connect().ok();
                }
                let leaving = leaving(&items);
                if let Some(root) = root().as_mut() {
                    root.items = items;
                }
                // An item no longer shared leaves the folder: its files are
                // the host's, and the guest's copy has nowhere to go.
                for path in leaving {
                    let _ = match path.is_dir() {
                        true => fs::remove_dir_all(&path),
                        false => fs::remove_file(&path),
                    };
                }
                if !sharing {
                    disconnect(&mut connection);
                    retire();
                    continue;
                }
                // A new epoch or new items: both sides may have moved on.
                reconcile_all();
            }
            Some(Event::Changed(paths)) => paths.iter().for_each(|path| reconcile(path)),
            Some(Event::Disconnected) => {}
            Some(Event::Local(paths)) => {
                local.extend(paths);
                since = Instant::now();
            }
            None => {}
        }
        if !local.is_empty() && since.elapsed() >= SETTLE {
            local.sort();
            local.dedup();
            let retry: Vec<String> = std::mem::take(&mut local)
                .into_iter()
                .filter(|path| !upload(path))
                .collect();
            if !retry.is_empty() {
                local = retry;
                since = Instant::now();
            }
        }
    }
}

/// The sync root's identity for this user, in the `provider!SID!account`
/// form Windows keeps its sync roots under.
fn sync_root_id(sid: &str) -> HSTRING {
    HSTRING::from(format!("{FOLDER}!{sid}!{FOLDER}"))
}

/// Registers `path` as this user's sync root the way OneDrive's is, so
/// Explorer shows it in its navigation pane with a name and an icon.
fn register(path: &Path) -> windows::core::Result<()> {
    let sid = system::user_sid().ok_or_else(windows::core::Error::from_thread)?;
    let info = StorageProviderSyncRootInfo::new()?;
    info.SetId(&sync_root_id(&sid))?;
    info.SetPath(
        &StorageFolder::GetFolderFromPathAsync(&HSTRING::from(path.as_os_str()))?.join()?,
    )?;
    info.SetDisplayNameResource(&HSTRING::from(FOLDER))?;
    let agent = std::env::current_exe().unwrap_or_default();
    info.SetIconResource(&HSTRING::from(format!("{},-{ICON}", agent.display())))?;
    info.SetVersion(&HSTRING::from(thufur_guest_protocol::AGENT_VERSION))?;
    info.SetHydrationPolicy(StorageProviderHydrationPolicy::Progressive)?;
    info.SetPopulationPolicy(StorageProviderPopulationPolicy::Full)?;
    // Every timestamp and attribute a change can touch.
    info.SetInSyncPolicy(StorageProviderInSyncPolicy(0x3ff))?;
    info.SetHardlinkPolicy(StorageProviderHardlinkPolicy::None)?;
    StorageProviderSyncRootManager::Register(&info)
}

/// With nothing shared, the sync root goes, so Explorer shows no folder,
/// as before anything was shared; an empty folder goes with it.
fn retire() {
    if let Some(sid) = system::user_sid() {
        let _ = StorageProviderSyncRootManager::Unregister(&sync_root_id(&sid));
    }
    let _ = fs::remove_dir(folder());
}

/// Removes the sync roots Thufur Tools registered, as the tools are
/// uninstalled.
pub(super) fn unregister() {
    let prefix = format!("{FOLDER}!");
    let Ok(roots) = StorageProviderSyncRootManager::GetCurrentSyncRoots() else {
        return;
    };
    for root in roots {
        if let Ok(id) = root.Id()
            && id.to_string_lossy().starts_with(&prefix)
        {
            let _ = StorageProviderSyncRootManager::Unregister(&id);
        }
    }
}

fn folder() -> PathBuf {
    let profile = std::env::var_os("USERPROFILE").unwrap_or_default();
    PathBuf::from(profile).join(FOLDER)
}

/// The host's items at the sync root's top that are none of `items`. What
/// is no placeholder is the user's own.
fn leaving(items: &[Shared]) -> Vec<PathBuf> {
    let Ok(children) = fs::read_dir(folder()) else {
        return Vec::new();
    };
    children
        .filter_map(Result::ok)
        .filter(|child| {
            let name = child.file_name();
            !items
                .iter()
                .any(|item| name.to_string_lossy().eq_ignore_ascii_case(&item.name))
        })
        .map(|child| child.path())
        .filter(|path| {
            state(path).is_some_and(|(_, state)| state & CF_PLACEHOLDER_STATE_PLACEHOLDER.0 != 0)
        })
        .collect()
}

fn in_item(path: &str) -> bool {
    let top = path.split('/').next().unwrap_or_default();
    root().as_ref().is_some_and(|root| {
        root.items
            .iter()
            .any(|item| item.name.eq_ignore_ascii_case(top))
    })
}

/// Registers the sync root, connects its callbacks and starts the watcher
/// once.
fn connect() -> windows::core::Result<CF_CONNECTION_KEY> {
    static WATCHING: AtomicBool = AtomicBool::new(false);
    let path = folder();
    fs::create_dir_all(&path)?;
    register(&path)?;
    let target = wide_path(&path);
    let table = [
        callback(CF_CALLBACK_TYPE_FETCH_PLACEHOLDERS, fetch_placeholders),
        callback(CF_CALLBACK_TYPE_FETCH_DATA, fetch_data),
        callback(CF_CALLBACK_TYPE_NOTIFY_DELETE, notify_delete),
        callback(CF_CALLBACK_TYPE_NOTIFY_RENAME, notify_rename),
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_NONE,
            Callback: None,
        },
    ];
    let normalized = path.to_string_lossy().split_once(':').map_or_else(
        || path.to_string_lossy().into_owned(),
        |(_, rest)| rest.to_string(),
    );
    *root() = Some(Root {
        path: path.clone(),
        normalized,
        items: Vec::new(),
        own: HashSet::new(),
    });
    // SAFETY: A terminated path and a table that lives through the call,
    // which copies it.
    let key = unsafe {
        CfConnectSyncRoot(
            PCWSTR(target.as_ptr()),
            table.as_ptr(),
            None,
            CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH,
        )?
    };
    if !WATCHING.swap(true, Ordering::Relaxed) {
        thread::Builder::new()
            .name("shared folder watch".into())
            .spawn(move || watch(&path))?;
    }
    Ok(key)
}

fn disconnect(connection: &mut Option<CF_CONNECTION_KEY>) {
    if let Some(key) = connection.take() {
        // SAFETY: A connection this thread made.
        let _ = unsafe { CfDisconnectSyncRoot(key) };
    }
}

type Callback = unsafe extern "system" fn(*const CF_CALLBACK_INFO, *const CF_CALLBACK_PARAMETERS);

fn callback(
    kind: windows::Win32::Storage::CloudFilters::CF_CALLBACK_TYPE,
    function: Callback,
) -> CF_CALLBACK_REGISTRATION {
    CF_CALLBACK_REGISTRATION {
        Type: kind,
        Callback: Some(function),
    }
}

/// The shared folder's path of a file Cloud Files names below its volume.
fn shared_path(normalized: PCWSTR) -> Option<String> {
    // SAFETY: Cloud Files passes a terminated path.
    let full = unsafe { normalized.to_string() }.ok()?;
    let guard = root();
    let root = guard.as_ref()?;
    let rest = full
        .get(root.normalized.len()..)
        .filter(|_| full[..root.normalized.len()].eq_ignore_ascii_case(&root.normalized))?;
    Some(rest.trim_start_matches('\\').replace('\\', "/"))
}

fn host_path(path: &str) -> Option<PathBuf> {
    let guard = root();
    let root = guard.as_ref()?;
    Some(root.path.join(path.replace('/', "\\")))
}

fn read_only(path: &str) -> bool {
    let top = path.split('/').next().unwrap_or_default();
    root().as_ref().is_some_and(|root| {
        root.items
            .iter()
            .any(|item| item.name == top && !item.writable)
    })
}

/// Takes `path` out of the agent's own changes, returning whether it was.
fn own(path: &str) -> bool {
    root().as_mut().is_some_and(|root| root.own.remove(path))
}

fn execute(
    info: &CF_CALLBACK_INFO,
    kind: CF_OPERATION_TYPE,
    parameters: CF_OPERATION_PARAMETERS_0,
) {
    let operation = CF_OPERATION_INFO {
        StructSize: size_of::<CF_OPERATION_INFO>() as u32,
        Type: kind,
        ConnectionKey: info.ConnectionKey,
        TransferKey: info.TransferKey,
        RequestKey: info.RequestKey,
        ..Default::default()
    };
    let mut parameters = CF_OPERATION_PARAMETERS {
        ParamSize: size_of::<CF_OPERATION_PARAMETERS>() as u32,
        Anonymous: parameters,
    };
    // SAFETY: The callback's own keys and parameters that live through
    // the call.
    let _ = unsafe { CfExecute(&operation, &mut parameters) };
}

/// Milliseconds since the Unix epoch as a FILETIME's ticks.
fn ticks(millis: Option<u64>) -> i64 {
    const EPOCH: i64 = 116_444_736_000_000_000;
    millis.map_or(0, |millis| EPOCH + millis as i64 * 10_000)
}

fn metadata(entry: &Entry, read_only: bool) -> CF_FS_METADATA {
    let time = ticks(entry.modified);
    let mut attributes = match entry.kind {
        Kind::Directory => FILE_ATTRIBUTE_DIRECTORY,
        Kind::File => FILE_ATTRIBUTE_NORMAL,
    };
    if read_only && entry.kind == Kind::File {
        attributes = FILE_ATTRIBUTE_READONLY;
    }
    CF_FS_METADATA {
        BasicInfo: FILE_BASIC_INFO {
            CreationTime: time,
            LastAccessTime: time,
            LastWriteTime: time,
            ChangeTime: time,
            FileAttributes: attributes,
        },
        FileSize: entry.size as i64,
    }
}

fn list(path: &str) -> Option<Vec<Entry>> {
    let (shared, guest) = AGENT.get()?;
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let sink = Box::new(Collect(Arc::clone(&bytes)));
    let start = |agent: &mut crate::Agent<_>| agent.folder_read(path, None, sink);
    let deadline = Instant::now() + ANSWER;
    let outcome = guest.wait(shared, start, || Instant::now() < deadline)?;
    if outcome != thufur_guest_protocol::message::Outcome::Complete {
        return None;
    }
    let bytes = bytes.lock().unwrap_or_else(|p| p.into_inner());
    tree::decode(&bytes).ok()
}

struct Collect(Arc<Mutex<Vec<u8>>>);

impl io::Write for Collect {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Placeholders for a listing's entries, with the names they point at.
fn placeholders(
    entries: &[Entry],
    parent: &str,
    names: &mut Vec<Vec<u16>>,
    identities: &mut Vec<[u8; 8]>,
) -> Vec<CF_PLACEHOLDER_CREATE_INFO> {
    let locked = read_only(parent);
    names.extend(entries.iter().map(|entry| wide(&entry.path)));
    identities.extend(
        entries
            .iter()
            .map(|entry| entry.modified.unwrap_or(0).to_le_bytes()),
    );
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let top_locked = parent.is_empty() && read_only(&entry.path);
            CF_PLACEHOLDER_CREATE_INFO {
                RelativeFileName: PCWSTR(names[index].as_ptr()),
                FsMetadata: metadata(entry, locked || top_locked),
                FileIdentity: identities[index].as_ptr().cast(),
                FileIdentityLength: 8,
                Flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC,
                ..Default::default()
            }
        })
        .collect()
}

unsafe extern "system" fn fetch_placeholders(
    info: *const CF_CALLBACK_INFO,
    _: *const CF_CALLBACK_PARAMETERS,
) {
    // SAFETY: Cloud Files passes its information for the call.
    let info = unsafe { &*info };
    let entries = shared_path(info.NormalizedPath).and_then(|path| Some((list(&path)?, path)));
    let (mut names, mut identities) = (Vec::new(), Vec::new());
    let (status, mut created) = match &entries {
        Some((entries, path)) => (
            STATUS_SUCCESS,
            placeholders(entries, path, &mut names, &mut identities),
        ),
        None => (STATUS_UNSUCCESSFUL, Vec::new()),
    };
    let transfer = CF_OPERATION_PARAMETERS_0_4 {
        Flags: CF_OPERATION_TRANSFER_PLACEHOLDERS_FLAG_DISABLE_ON_DEMAND_POPULATION,
        CompletionStatus: status,
        PlaceholderTotalCount: created.len() as i64,
        PlaceholderArray: created.as_mut_ptr(),
        PlaceholderCount: created.len() as u32,
        EntriesProcessed: 0,
    };
    let parameters = CF_OPERATION_PARAMETERS_0 {
        TransferPlaceholders: transfer,
    };
    execute(info, CF_OPERATION_TYPE_TRANSFER_PLACEHOLDERS, parameters);
}

fn transfer(info: &CF_CALLBACK_INFO, status: NTSTATUS, bytes: &[u8], offset: i64) {
    let data = CF_OPERATION_PARAMETERS_0_0 {
        CompletionStatus: status,
        Buffer: bytes.as_ptr().cast(),
        Offset: offset,
        Length: bytes.len() as i64,
        ..Default::default()
    };
    let parameters = CF_OPERATION_PARAMETERS_0 { TransferData: data };
    execute(info, CF_OPERATION_TYPE_TRANSFER_DATA, parameters);
}

unsafe extern "system" fn fetch_data(
    info: *const CF_CALLBACK_INFO,
    parameters: *const CF_CALLBACK_PARAMETERS,
) {
    // SAFETY: Cloud Files passes its information and this callback's
    // parameters for the call.
    let (info, fetch) = unsafe { (&*info, (*parameters).Anonymous.FetchData) };
    let mut offset = fetch.RequiredFileOffset;
    let length = fetch.RequiredLength as u64;
    let started = shared_path(info.NormalizedPath).and_then(|path| {
        let (shared, guest) = AGENT.get()?;
        let pipe = Arc::new(Pipe::default());
        let range = Some((offset as u64, length));
        let start = |agent: &mut crate::Agent<_>| {
            agent.folder_read(&path, range, Box::new(PipeWriter(Arc::clone(&pipe))))
        };
        guest.pipe(shared, start, &pipe).map(|_| pipe)
    });
    let Some(pipe) = started else {
        transfer(info, STATUS_UNSUCCESSFUL, &[], offset);
        return;
    };
    let mut chunk = vec![0; CHUNK];
    let end = offset + length as i64;
    while offset < end {
        let wanted = CHUNK.min((end - offset) as usize);
        match pipe.read(&mut chunk[..wanted]) {
            Ok(0) | Err(_) => {
                transfer(info, STATUS_UNSUCCESSFUL, &[], offset);
                return;
            }
            Ok(read) => {
                transfer(info, STATUS_SUCCESS, &chunk[..read], offset);
                offset += read as i64;
            }
        }
    }
}

/// Answers a delete or rename Cloud Files reports, after the host did it.
fn acknowledge(info: &CF_CALLBACK_INFO, answer: FolderAnswer, rename: bool) {
    let status = match answer {
        FolderAnswer::Done(_) | FolderAnswer::NotFound => STATUS_SUCCESS,
        FolderAnswer::ReadOnly => STATUS_ACCESS_DENIED,
        _ => STATUS_UNSUCCESSFUL,
    };
    let parameters = match rename {
        true => CF_OPERATION_PARAMETERS_0 {
            AckRename: CF_OPERATION_PARAMETERS_0_6 {
                CompletionStatus: status,
                ..Default::default()
            },
        },
        false => CF_OPERATION_PARAMETERS_0 {
            AckDelete: CF_OPERATION_PARAMETERS_0_7 {
                CompletionStatus: status,
                ..Default::default()
            },
        },
    };
    let kind = match rename {
        true => CF_OPERATION_TYPE_ACK_RENAME,
        false => CF_OPERATION_TYPE_ACK_DELETE,
    };
    execute(info, kind, parameters);
}

fn change(change: FolderChange) -> FolderAnswer {
    let Some((shared, guest)) = AGENT.get() else {
        return FolderAnswer::Failed;
    };
    let Some(id) = shared.with(|agent| agent.folder_change(change)) else {
        return FolderAnswer::Failed;
    };
    guest.answer(id, ANSWER).unwrap_or(FolderAnswer::Failed)
}

unsafe extern "system" fn notify_delete(
    info: *const CF_CALLBACK_INFO,
    _: *const CF_CALLBACK_PARAMETERS,
) {
    // SAFETY: Cloud Files passes its information for the call.
    let info = unsafe { &*info };
    let answer = match shared_path(info.NormalizedPath) {
        Some(path) if own(&path) => FolderAnswer::Done(None),
        // What lies in no shared item is not the host's to delete.
        Some(path) if !path.is_empty() && !in_item(&path) => FolderAnswer::Done(None),
        Some(path) if !path.is_empty() => change(FolderChange::Delete(path)),
        _ => FolderAnswer::ReadOnly,
    };
    acknowledge(info, answer, false);
}

unsafe extern "system" fn notify_rename(
    info: *const CF_CALLBACK_INFO,
    parameters: *const CF_CALLBACK_PARAMETERS,
) {
    // SAFETY: Cloud Files passes its information and this callback's
    // parameters for the call.
    let (info, rename) = unsafe { (&*info, (*parameters).Anonymous.Rename) };
    let from = shared_path(info.NormalizedPath);
    let to = shared_path(rename.TargetPath);
    let answer = match (from, to) {
        (Some(from), _) if own(&from) => FolderAnswer::Done(None),
        (Some(from), Some(to)) if !from.is_empty() && !to.is_empty() => {
            change(FolderChange::Rename { from, to })
        }
        // Moved out of the shared folder: gone from the host's side.
        (Some(from), None) if !from.is_empty() => change(FolderChange::Delete(from)),
        _ => FolderAnswer::ReadOnly,
    };
    acknowledge(info, answer, true);
}

/// A local file's attributes and its placeholder state.
fn state(path: &Path) -> Option<(u32, u32)> {
    let file = OpenOptions::new()
        .access_mode(0x80)
        .share_mode(FILE_SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: A live handle and a structure of the class's size.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileAttributeTagInfo,
            (&raw mut tag).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
        .ok()?;
        let state = CfGetPlaceholderStateFromAttributeTag(tag.FileAttributes, tag.ReparseTag);
        Some((tag.FileAttributes, state.0))
    }
}

/// The host's time a placeholder holds as its identity.
fn identity(file: &File) -> Option<u64> {
    let mut buffer = [0u8; size_of::<CF_PLACEHOLDER_BASIC_INFO>() + 16];
    // SAFETY: A live handle and a buffer for the basic information with
    // an eight-byte identity.
    unsafe {
        CfGetPlaceholderInfo(
            HANDLE(file.as_raw_handle()),
            CF_PLACEHOLDER_INFO_BASIC,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
            None,
        )
        .ok()?;
        let info = &*buffer.as_ptr().cast::<CF_PLACEHOLDER_BASIC_INFO>();
        let start = std::mem::offset_of!(CF_PLACEHOLDER_BASIC_INFO, FileIdentity);
        let length = info.FileIdentityLength as usize;
        let bytes = buffer.get(start..start + length)?;
        Some(u64::from_le_bytes(bytes.try_into().ok()?)).filter(|time| *time != 0)
    }
}

fn millis(time: SystemTime) -> Option<u64> {
    Some(time.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

/// Marks a local file or folder as holding the host's version of `time`.
fn settle(path: &Path, placeholder: bool, time: Option<u64>) {
    let directory = path.is_dir();
    let mut options = OpenOptions::new();
    options.read(true).share_mode(FILE_SHARE_ALL);
    if !directory {
        options.write(true);
    }
    options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    let Ok(file) = options.open(path) else {
        return;
    };
    let identity = time.unwrap_or(0).to_le_bytes();
    let handle = HANDLE(file.as_raw_handle());
    // SAFETY: A live handle and an identity that outlives the call.
    unsafe {
        let _ = match placeholder {
            true => CfUpdatePlaceholder(
                handle,
                None,
                Some(identity.as_ptr().cast()),
                8,
                None,
                CF_UPDATE_FLAG_MARK_IN_SYNC,
                None,
                None,
            ),
            false => CfConvertToPlaceholder(
                handle,
                Some(identity.as_ptr().cast()),
                8,
                CF_CONVERT_FLAG_MARK_IN_SYNC,
                None,
                None,
            ),
        };
    }
}

/// Sends a guest change at `path` to the host, returning false when it
/// should be tried again, as for a file still being written.
fn upload(path: &str) -> bool {
    let Some(local) = host_path(path) else {
        return true;
    };
    let Some((attributes, state)) = state(&local) else {
        return true;
    };
    let placeholder = state & CF_PLACEHOLDER_STATE_PLACEHOLDER.0 != 0;
    if placeholder && state & CF_PLACEHOLDER_STATE_IN_SYNC.0 != 0 {
        return true;
    }
    if read_only(path) || !in_item(path) {
        return true;
    }
    if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        let answer = change(FolderChange::MakeDirectory(path.into()));
        if matches!(answer, FolderAnswer::Done(_) | FolderAnswer::Exists) {
            settle(&local, placeholder, None);
            // What the folder already holds goes too.
            if let Ok(children) = fs::read_dir(&local) {
                let names: Vec<String> = children
                    .filter_map(Result::ok)
                    .filter_map(|child| child.file_name().into_string().ok())
                    .map(|name| format!("{path}/{name}"))
                    .collect();
                event(Event::Local(names));
            }
        }
        return true;
    }
    let file = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&local)
    {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(SHARING_VIOLATION) => return false,
        Err(_) => return true,
    };
    let Ok(metadata) = file.metadata() else {
        return true;
    };
    let base = match placeholder {
        true => identity(&file),
        false => None,
    };
    let size = metadata.file_size();
    let modified = metadata.modified().ok().and_then(millis);
    let Some((shared, guest)) = AGENT.get() else {
        return true;
    };
    let source: Box<dyn Read + Send> = Box::new(file);
    let Some(id) = shared.with(|agent| agent.folder_write(path, size, modified, base, source))
    else {
        return false;
    };
    match guest.answer(id, ANSWER) {
        Some(FolderAnswer::Done(time)) => settle(&local, placeholder, time),
        Some(FolderAnswer::Conflict(beside)) => {
            // The guest's version went beside the host's: it takes that
            // name here too, and the host's returns as a placeholder.
            if let Some(target) = host_path(&beside) {
                if let Some(root) = root().as_mut() {
                    root.own.insert(path.to_string());
                }
                if fs::rename(&local, &target).is_ok() {
                    settle(&target, placeholder, None);
                }
            }
            let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
            reconcile(parent);
        }
        Some(FolderAnswer::Failed) | None => return false,
        Some(_) => {}
    }
    true
}

/// Brings a local directory to the host's listing: new host entries become
/// placeholders, changed ones take the host's version where the guest's is
/// in sync, and in-sync ones the host no longer has go.
fn reconcile(path: &str) {
    let Some(local) = host_path(path) else {
        return;
    };
    // A folder never opened is listed when it is, so it needs nothing.
    match state(&local) {
        Some((_, state)) if state & CF_PLACEHOLDER_STATE_PARTIAL.0 != 0 => return,
        None => return,
        _ => {}
    }
    let Some(host) = list(path) else {
        return;
    };
    let children: Vec<(String, PathBuf)> = fs::read_dir(&local)
        .map(|children| {
            children
                .filter_map(Result::ok)
                .filter_map(|child| Some((child.file_name().into_string().ok()?, child.path())))
                .collect()
        })
        .unwrap_or_default();
    let missing: Vec<Entry> = host
        .iter()
        .filter(|entry| {
            !children
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(&entry.path))
        })
        .cloned()
        .collect();
    if !missing.is_empty() {
        let (mut names, mut identities) = (Vec::new(), Vec::new());
        let mut created = placeholders(&missing, path, &mut names, &mut identities);
        let base = wide_path(&local);
        // SAFETY: Placeholders whose names and identities outlive the call.
        let _ = unsafe {
            CfCreatePlaceholders(
                PCWSTR(base.as_ptr()),
                &mut created,
                CF_CREATE_FLAG_NONE,
                None,
            )
        };
    }
    for (name, child) in &children {
        let relative = match path.is_empty() {
            true => name.clone(),
            false => format!("{path}/{name}"),
        };
        let Some((_, state)) = state(child) else {
            continue;
        };
        let synced = state & CF_PLACEHOLDER_STATE_PLACEHOLDER.0 != 0
            && state & CF_PLACEHOLDER_STATE_IN_SYNC.0 != 0;
        match host
            .iter()
            .find(|entry| entry.path.eq_ignore_ascii_case(name))
        {
            None if synced => {
                if let Some(root) = root().as_mut() {
                    root.own.insert(relative.clone());
                }
                let _ = match child.is_dir() {
                    true => fs::remove_dir_all(child),
                    false => fs::remove_file(child),
                };
            }
            // A guest file the host lacks goes there.
            None => event(Event::Local(vec![relative])),
            Some(entry) if synced && entry.kind == Kind::File => refresh(child, entry, path),
            Some(_) => {}
        }
    }
}

/// Gives an in-sync placeholder the host's newer version, dropping the
/// bytes it held.
fn refresh(local: &Path, entry: &Entry, parent: &str) {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_ALL)
        .open(local)
    else {
        return;
    };
    let size = file.metadata().map(|m| m.file_size()).unwrap_or(0);
    if identity(&file) == entry.modified && size == entry.size {
        return;
    }
    let metadata = metadata(entry, read_only(parent));
    let identity = entry.modified.unwrap_or(0).to_le_bytes();
    // SAFETY: A live handle and metadata and an identity that outlive the
    // call.
    let _ = unsafe {
        CfUpdatePlaceholder(
            HANDLE(file.as_raw_handle()),
            Some(&metadata),
            Some(identity.as_ptr().cast()),
            8,
            None,
            CF_UPDATE_FLAG_MARK_IN_SYNC | CF_UPDATE_FLAG_DEHYDRATE,
            None,
            None,
        )
    };
}

/// Reconciles every directory the guest has opened, as after a restore.
fn reconcile_all() {
    let mut pending = vec![String::new()];
    while let Some(path) = pending.pop() {
        reconcile(&path);
        let Some(local) = host_path(&path) else {
            continue;
        };
        let Ok(children) = fs::read_dir(local) else {
            continue;
        };
        for child in children.filter_map(Result::ok) {
            if child.file_type().is_ok_and(|kind| kind.is_dir())
                && let Ok(name) = child.file_name().into_string()
            {
                pending.push(match path.is_empty() {
                    true => name,
                    false => format!("{path}/{name}"),
                });
            }
        }
    }
}

/// Sends the guest's changes below `root` to the shared folder's thread.
fn watch(root: &Path) {
    let Ok(directory) = OpenOptions::new()
        .access_mode(0x1)
        .share_mode(FILE_SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(root)
    else {
        return;
    };
    let mut buffer = vec![0u64; 8192];
    loop {
        let mut returned = 0;
        // SAFETY: A directory handle and an aligned buffer of its length.
        let watched = unsafe {
            ReadDirectoryChangesW(
                HANDLE(directory.as_raw_handle()),
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                true,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE,
                Some(&mut returned),
                None,
                None,
            )
        };
        if watched.is_err() {
            return;
        }
        let mut paths = Vec::new();
        let mut offset = 0usize;
        while returned > 0 && offset < returned as usize {
            // SAFETY: Records Windows wrote into the buffer, each starting
            // at the offset the one before names.
            let record = unsafe {
                &*buffer
                    .as_ptr()
                    .cast::<u8>()
                    .add(offset)
                    .cast::<FILE_NOTIFY_INFORMATION>()
            };
            // SAFETY: The record's name of the length it gives.
            let name = unsafe {
                std::slice::from_raw_parts(
                    record.FileName.as_ptr(),
                    record.FileNameLength as usize / 2,
                )
            };
            let gone = record.Action == FILE_ACTION_REMOVED
                || record.Action == FILE_ACTION_RENAMED_OLD_NAME;
            if !gone {
                let name = std::ffi::OsString::from_wide(name);
                paths.push(name.to_string_lossy().replace('\\', "/"));
            }
            if record.NextEntryOffset == 0 {
                break;
            }
            offset += record.NextEntryOffset as usize;
        }
        if !paths.is_empty() {
            event(Event::Local(paths));
        }
    }
}
