use super::desktop::AGENT;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::Path,
    sync::{Mutex, OnceLock, mpsc},
    thread,
};
use thufur_guest_protocol::message::{Answer, Application, MAX_APPLICATIONS, MAX_ICON, MAX_TEXT};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_SUCCESS, HWND, PROPERTYKEY, SIZE},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
            DeleteObject, GetDIBits,
        },
        Storage::{
            EnhancedStorage::PKEY_AppUserModel_ID, Packaging::Appx::GetApplicationUserModelId,
        },
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree},
            Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
        UI::{
            Shell::{
                BHID_EnumItems, IEnumShellItems, IShellItem, IShellItem2, IShellItemImageFactory,
                PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
                SHCreateItemFromParsingName, SIGDN, SIGDN_NORMALDISPLAY,
                SIGDN_PARENTRELATIVEPARSING, SIIGBF_ICONONLY, ShellExecuteW,
            },
            WindowsAndMessaging::{GetWindowThreadProcessId, SW_SHOWNORMAL},
        },
    },
    core::{GUID, HSTRING, Interface, PCWSTR, PWSTR, Result, w},
};

/// Where a packaged application is installed: `System.AppUserModel.PackageInstallPath`.
const INSTALL_PATH: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 15,
};
/// Its Square44x44Logo within the package: `System.Tile.SmallLogoPath`.
const SMALL_LOGO: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x86d40b4d_9069_443c_819a_2a54090dccec),
    pid: 2,
};

/// The side of a sent icon, in pixels: the launcher's on a Retina display.
const ICON: i32 = 128;

enum Request {
    Send,
    Query(u32),
    Launch(u32),
    WindowIcon(u64),
}

static REQUESTS: OnceLock<Mutex<mpsc::Sender<Request>>> = OnceLock::new();

fn request(request: Request) {
    if let Some(sender) = REQUESTS.get() {
        let sender = sender.lock().unwrap_or_else(|p| p.into_inner());
        let _ = sender.send(request);
    }
}

pub(crate) fn send() {
    request(Request::Send);
}

pub(crate) fn query(id: u32) {
    request(Request::Query(id));
}

pub(crate) fn launch(id: u32) {
    request(Request::Launch(id));
}

pub(crate) fn window_icon(id: u64) {
    request(Request::WindowIcon(id));
}

pub(crate) fn start() {
    let (sender, requests) = mpsc::channel();
    let _ = REQUESTS.set(Mutex::new(sender));
    let _ = thread::Builder::new()
        .name("applications".into())
        .spawn(move || run(&requests));
}

fn run(requests: &mpsc::Receiver<Request>) {
    // SAFETY: Joining the multithreaded apartment on this thread.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let mut parsing: Vec<String> = Vec::new();
    // Icons by owner; one not found is looked for again with the next window.
    let mut icons: HashMap<String, Vec<u8>> = HashMap::new();
    for request in requests {
        match request {
            Request::Query(id) => {
                let found = items().unwrap_or_default();
                let list = listed(&found);
                parsing = found.values().map(|(name, _)| name.clone()).collect();
                if let Some((shared, _)) = AGENT.get() {
                    shared.with(|agent| agent.answer(id, Answer::Applications(list)));
                }
            }
            Request::Send => {
                let found = items().unwrap_or_default();
                let list = listed(&found);
                parsing = found.values().map(|(name, _)| name.clone()).collect();
                let Some((shared, _)) = AGENT.get() else {
                    continue;
                };
                shared.with(|agent| agent.applications(list));
                for ((_, item), id) in found.values().zip(0u32..) {
                    if let Some(png) = icon(item) {
                        shared.with(|agent| agent.application_icon(id, png));
                    }
                }
            }
            Request::WindowIcon(id) => {
                let png = owners(HWND(id as usize as _))
                    .into_iter()
                    .find_map(|owner| {
                        if let Some(png) = icons.get(&owner) {
                            return Some(png.clone());
                        }
                        // SAFETY: A terminated name.
                        let item = unsafe {
                            SHCreateItemFromParsingName::<_, _, IShellItem>(
                                &HSTRING::from(&owner),
                                None,
                            )
                        };
                        let png = icon(&item.ok()?)?;
                        icons.insert(owner, png.clone());
                        Some(png)
                    });
                if let (Some(png), Some((shared, _))) = (png, AGENT.get()) {
                    shared.with(|agent| agent.window_icon(id, png));
                }
            }
            Request::Launch(id) => {
                if let Some(name) = parsing.get(id as usize) {
                    let file = HSTRING::from(format!(r"shell:AppsFolder\{name}"));
                    // SAFETY: Terminated strings that outlive the call, and
                    // no owner window.
                    unsafe {
                        ShellExecuteW(
                            Some(HWND::default()),
                            w!("open"),
                            &file,
                            PCWSTR::null(),
                            PCWSTR::null(),
                            SW_SHOWNORMAL,
                        );
                    }
                }
            }
        }
    }
}

fn listed(found: &BTreeMap<String, (String, IShellItem)>) -> Vec<Application> {
    found
        .keys()
        .zip(0u32..)
        .map(|(name, id)| Application {
            id,
            name: bounded(name),
        })
        .collect()
}

fn bounded(name: &str) -> String {
    let mut end = name.len().min(MAX_TEXT);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

fn name(item: &IShellItem, form: SIGDN) -> Result<String> {
    // SAFETY: The item fills a string this copies and frees.
    unsafe {
        let text = item.GetDisplayName(form)?;
        let name = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0.cast()));
        Ok(name)
    }
}

fn items() -> Result<BTreeMap<String, (String, IShellItem)>> {
    let mut found = BTreeMap::new();
    // SAFETY: A terminated name, and an enumerator that fills one slot a time.
    unsafe {
        let folder: IShellItem = SHCreateItemFromParsingName(w!("shell:AppsFolder"), None)?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        while found.len() < MAX_APPLICATIONS {
            let mut slot = [None];
            let mut fetched = 0;
            if items.Next(&mut slot, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(item) = slot[0].take() else { break };
            let title = name(&item, SIGDN_NORMALDISPLAY)?;
            if title.to_lowercase().contains("uninstall") {
                continue;
            }
            let opens = name(&item, SIGDN_PARENTRELATIVEPARSING)?;
            found.insert(title, (opens, item));
        }
    }
    Ok(found)
}

/// Candidate shell paths for a window's icon, best first. A program like Steam
/// may declare an AppUserModelID absent from AppsFolder, so fall back to its
/// package and executable.
fn owners(window: HWND) -> Vec<String> {
    let packaged = |id: &[u16]| format!(r"shell:AppsFolder\{}", String::from_utf16_lossy(id));
    let mut names = Vec::new();
    // SAFETY: A store and a value that free themselves, and a window that at
    // worst is gone by now.
    let declared = unsafe {
        SHGetPropertyStoreForWindow::<IPropertyStore>(window)
            .and_then(|store| store.GetValue(&PKEY_AppUserModel_ID))
            .map(|value| value.to_string())
    };
    if let Some(id) = declared.ok().filter(|id| !id.is_empty()) {
        names.push(format!(r"shell:AppsFolder\{id}"));
    }
    let mut process = 0;
    // SAFETY: A handle closed before return, and buffers with their lengths.
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut process));
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process) else {
            return names;
        };
        let mut text = [0u16; 1024];
        let mut length = text.len() as u32;
        if GetApplicationUserModelId(handle, &mut length, Some(PWSTR(text.as_mut_ptr())))
            == ERROR_SUCCESS
        {
            names.push(packaged(
                &text[..(length as usize).saturating_sub(1).min(text.len())],
            ));
        }
        let _ = CloseHandle(handle);
    }
    names.extend(executable(process));
    names
}

pub(super) fn executable(process: u32) -> Option<String> {
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    // SAFETY: A handle closed before return, and a buffer of its length.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process).ok()?;
        let found = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(handle);
        found.ok()?;
    }
    Some(String::from_utf16_lossy(&path[..length as usize]))
}

fn icon(item: &IShellItem) -> Option<Vec<u8>> {
    logo(item)
        .or_else(|| picture(item))
        .filter(|png| png.len() <= MAX_ICON)
}

/// Reads a packaged app's unplated logo directly; the shell's image factory
/// returns the plated tile instead.
fn logo(item: &IShellItem) -> Option<Vec<u8>> {
    let item: IShellItem2 = item.cast().ok()?;
    let text = |key: &PROPERTYKEY| {
        // SAFETY: The item fills a string this copies and frees.
        unsafe {
            let text = item.GetString(key).ok()?;
            let value = text.to_string().ok();
            CoTaskMemFree(Some(text.0.cast()));
            value
        }
    };
    let logo = Path::new(&text(&INSTALL_PATH)?).join(text(&SMALL_LOGO)?);
    let stem = logo.file_stem()?.to_str()?.to_lowercase();
    // Each variant is `stem.qualifier_qualifier.png`.
    let rank = |name: &str| -> Option<(bool, u32)> {
        let qualifiers = name
            .to_lowercase()
            .strip_prefix(&stem)?
            .strip_prefix('.')?
            .strip_suffix(".png")?
            .to_owned();
        let (mut unplated, mut size) = (false, None);
        for qualifier in qualifiers.split('_') {
            match qualifier.split_once('-') {
                Some(("altform", "unplated")) => unplated = true,
                Some(("targetsize", value)) => size = value.parse::<u32>().ok(),
                _ => return None,
            }
        }
        let size = size.filter(|_| unplated)?;
        // The smallest that fills an icon, else the largest.
        Some((
            size >= ICON as u32,
            if size >= ICON as u32 {
                u32::MAX - size
            } else {
                size
            },
        ))
    };
    let best = fs::read_dir(logo.parent()?)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            Some((rank(&name)?, entry.path()))
        })
        .max_by_key(|(rank, _)| *rank)?;
    fs::read(best.1).ok()
}

fn picture(item: &IShellItem) -> Option<Vec<u8>> {
    let factory: IShellItemImageFactory = item.cast().ok()?;
    // SAFETY: A bitmap the factory hands over and deleted below, and a buffer
    // of the size the header asks for.
    let pixels = unsafe {
        let bitmap = factory
            .GetImage(SIZE { cx: ICON, cy: ICON }, SIIGBF_ICONONLY)
            .ok()?;
        let dc = CreateCompatibleDC(None);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: ICON,
                biHeight: -ICON,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (ICON * ICON * 4) as usize];
        let rows = GetDIBits(
            dc,
            bitmap,
            0,
            ICON as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteDC(dc);
        let _ = DeleteObject(bitmap.into());
        (rows == ICON).then_some(pixels)?
    };
    // Windows' premultiplied BGRA as PNG's straight RGBA.
    let mut rgba = Vec::with_capacity(pixels.len());
    for pixel in pixels.chunks(4) {
        let alpha = u32::from(pixel[3]);
        let straight = |value: u8| match alpha {
            0 => 0,
            alpha => (u32::from(value) * 255 / alpha).min(255) as u8,
        };
        rgba.extend([
            straight(pixel[2]),
            straight(pixel[1]),
            straight(pixel[0]),
            pixel[3],
        ]);
    }
    crate::convert::png(ICON as u32, ICON as u32, &rgba)
}
