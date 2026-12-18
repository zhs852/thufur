//! Windows can keep its previous mode when a monitor reconnects. The agent
//! follows the viewport unless a full-screen application holds the display.
use super::heads;
use std::{
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::Duration,
};
use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_PATH_INFO,
            DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
            DISPLAYCONFIG_TARGET_PREFERRED_MODE, DisplayConfigGetDeviceInfo,
        },
        Foundation::{LUID, POINTL},
        Graphics::Gdi::{
            CDS_NORESET, CDS_TYPE, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, DEVMODEW,
            DISP_CHANGE_BADMODE, DISP_CHANGE_SUCCESSFUL, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION,
            ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsW,
        },
        UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState},
    },
    core::PCWSTR,
};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL, CM_NOTIFY_EVENT_DATA,
    CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, CM_Register_Notification, CR_SUCCESS,
    HCMNOTIFICATION,
};

/// `GUID_DEVINTERFACE_MONITOR`, which every monitor Windows connects offers.
const MONITOR: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0xe6f07b5f_ee97_4a90_b076_33f57bf4eaa7);
/// A reconnection arrives as one event per monitor; the agent takes those
/// within this time as one.
const SETTLE: Duration = Duration::from_millis(300);
/// Windows may list a reconnected monitor's modes a little after it arrives.
const RETRY: Duration = Duration::from_millis(250);
const TRIES: u32 = 20;
/// Windows refuses a new mode while the sign-in or lock screen holds the
/// display; the agent asks again this often until it is taken.
const REFUSED: Duration = Duration::from_secs(1);
/// How often a full-screen program is asked whether it still holds the display.
const HELD: Duration = Duration::from_secs(2);

static ALLOWED: AtomicBool = AtomicBool::new(false);
static WAKE: OnceLock<Sender<()>> = OnceLock::new();

/// Follows the host's window from now on, at once, or stops following.
pub(crate) fn allow(on: bool) {
    ALLOWED.store(on, Ordering::SeqCst);
    if on {
        wake();
    }
}

fn wake() {
    let wake = WAKE.get_or_init(|| {
        let (wake, wakes) = mpsc::channel();
        thread::spawn(move || follow(&wakes));
        watch();
        wake
    });
    let _ = wake.send(());
}

/// Wakes the follower whenever a monitor connects.
fn watch() {
    unsafe extern "system" fn arrived(
        _: HCMNOTIFICATION,
        _: *const core::ffi::c_void,
        action: CM_NOTIFY_ACTION,
        _: *const CM_NOTIFY_EVENT_DATA,
        _: u32,
    ) -> u32 {
        if action == CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL && ALLOWED.load(Ordering::SeqCst) {
            wake();
        }
        0
    }
    let mut filter = CM_NOTIFY_FILTER {
        cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
        FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
        ..Default::default()
    };
    filter.u.DeviceInterface.ClassGuid = MONITOR;
    let mut handle: HCMNOTIFICATION = core::ptr::null_mut();
    // SAFETY: A sized filter and a callback that lives as long as the
    // process, whose registration is never undone.
    let status =
        unsafe { CM_Register_Notification(&filter, core::ptr::null(), Some(arrived), &mut handle) };
    if status != CR_SUCCESS {
        eprintln!("thufur-agent: cannot watch monitors ({status})");
    }
}

fn follow(wakes: &Receiver<()>) {
    while wakes.recv().is_ok() {
        loop {
            match wakes.recv_timeout(SETTLE) {
                Ok(()) => continue,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        let (mut tries, mut refused) = (0, false);
        while ALLOWED.load(Ordering::SeqCst) {
            let pause = if full_screen() {
                HELD
            } else {
                match apply() {
                    // A reconnected monitor's arrival can come before Windows
                    // reports its new preferred mode, so the old one, which
                    // the head already has, is looked at again a while.
                    Applied::Done if tries < TRIES => {
                        tries += 1;
                        RETRY
                    }
                    Applied::Done => break,
                    Applied::NotListed if tries < TRIES => {
                        tries += 1;
                        RETRY
                    }
                    Applied::NotListed => break,
                    Applied::Refused(error) => {
                        if !refused {
                            eprintln!("thufur-agent: {error}");
                            refused = true;
                        }
                        REFUSED
                    }
                }
            };
            // A newer wake asks for its mode at once, as a timeout asks
            // again later.
            match wakes.recv_timeout(pause) {
                Ok(()) => (tries, refused) = (0, false),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// Whether a program holds the display in exclusive full screen, as a game
/// may.
pub(super) fn full_screen() -> bool {
    // SAFETY: Takes nothing and writes only its result.
    unsafe { SHQueryUserNotificationState() }
        .is_ok_and(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN)
}

enum Applied {
    Done,
    /// Windows does not list a preferred mode yet.
    NotListed,
    /// Windows does not take a mode now, saying why.
    Refused(String),
}

/// A head of Thufur's display driver: its desktop's GDI name, its size and
/// the size its monitor prefers.
struct Target {
    head: u32,
    device: [u16; 32],
    size: (u32, u32),
    preferred: (u32, u32),
}

/// Sets every head of Thufur's display driver to its preferred mode, side by
/// side from head 0 when there are several.
fn apply() -> Applied {
    let Some((paths, modes)) = heads::active() else {
        return Applied::Refused("cannot read the display paths".into());
    };
    let mut targets: Vec<Target> = paths
        .iter()
        .filter(|path| thufur(path))
        .filter_map(|path| {
            let source = heads::source(path, &modes)?;
            let device = device(path)?;
            Some(Target {
                head: path.targetInfo.id,
                device,
                size: (source.width, source.height),
                preferred: preferred(path, &device)?,
            })
        })
        .collect();
    if targets.iter().all(|target| target.size == target.preferred) {
        return Applied::Done;
    }
    targets.sort_by_key(|target| target.head);
    let several = targets.len() > 1;
    let mut left = 0;
    for target in &targets {
        let (width, height) = target.preferred;
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT,
            dmPelsWidth: width,
            dmPelsHeight: height,
            ..Default::default()
        };
        if several {
            mode.dmFields |= DM_POSITION;
            mode.Anonymous1.Anonymous2.dmPosition = POINTL { x: left, y: 0 };
            left = left.saturating_add_unsigned(width);
        }
        // SAFETY: A sized mode and the GDI name Windows gave this head, ended
        // by a zero.
        let result = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(target.device.as_ptr()),
                Some(&mode),
                None,
                CDS_UPDATEREGISTRY | CDS_NORESET,
                None,
            )
        };
        if result == DISP_CHANGE_BADMODE {
            return Applied::NotListed;
        }
        if result != DISP_CHANGE_SUCCESSFUL {
            return Applied::Refused(format!(
                "cannot set head {} to {width}x{height} ({})",
                target.head, result.0
            ));
        }
    }
    // SAFETY: Applies the modes recorded above.
    match unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None) } {
        DISP_CHANGE_SUCCESSFUL => Applied::Done,
        DISP_CHANGE_BADMODE => Applied::NotListed,
        error => Applied::Refused(format!("cannot apply display modes ({})", error.0)),
    }
}

/// Asks Windows about a path's source or target, filling `info`, whose
/// header comes first.
fn ask<T>(kind: DISPLAYCONFIG_DEVICE_INFO_TYPE, adapter: LUID, id: u32, info: &mut T) -> bool {
    let header = info as *mut T as *mut DISPLAYCONFIG_DEVICE_INFO_HEADER;
    // SAFETY: Every device-info structure starts with its header, which is
    // given the whole structure's size.
    unsafe {
        *header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: kind,
            size: size_of::<T>() as u32,
            adapterId: adapter,
            id,
        };
        DisplayConfigGetDeviceInfo(header) == 0
    }
}

pub(super) fn supported() -> bool {
    heads::active().is_some_and(|(paths, _)| paths.iter().any(thufur))
}

/// Whether the path's monitor is one of Thufur's display driver, which
/// Windows lists as `THF0001`.
fn thufur(path: &DISPLAYCONFIG_PATH_INFO) -> bool {
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
    let target = path.targetInfo;
    ask(
        DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        target.adapterId,
        target.id,
        &mut name,
    ) && String::from_utf16_lossy(&name.monitorDevicePath)
        .to_ascii_uppercase()
        .contains("#THF")
}

fn preferred(path: &DISPLAYCONFIG_PATH_INFO, device: &[u16; 32]) -> Option<(u32, u32)> {
    let mut mode = DISPLAYCONFIG_TARGET_PREFERRED_MODE::default();
    let target = path.targetInfo;
    if !ask(
        DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
        target.adapterId,
        target.id,
        &mut mode,
    ) {
        return None;
    }
    let size = (mode.width, mode.height);
    if size != (800, 600) {
        return Some(size);
    }
    // Windows can prefer 800x600 to a wide or tall viewport below 1024x768.
    // For small viewports the driver lists only modes that fit inside them.
    let name = PCWSTR(device.as_ptr());
    let mut largest = size;
    let mut listed = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    for index in 0.. {
        // SAFETY: The source name is terminated and the mode has its size.
        let found =
            unsafe { EnumDisplaySettingsW(name, ENUM_DISPLAY_SETTINGS_MODE(index), &mut listed) };
        if !found.as_bool() {
            break;
        }
        let (width, height) = (listed.dmPelsWidth, listed.dmPelsHeight);
        if width >= 1024 && height >= 768 {
            return Some(size);
        }
        if width >= largest.0 && height >= largest.1 {
            largest = (width, height);
        }
    }
    Some(largest)
}

fn device(path: &DISPLAYCONFIG_PATH_INFO) -> Option<[u16; 32]> {
    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
    let source = path.sourceInfo;
    ask(
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        source.adapterId,
        source.id,
        &mut name,
    )
    .then_some(name.viewGdiDeviceName)
}
