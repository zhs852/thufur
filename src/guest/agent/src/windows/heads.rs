//! Maps Windows monitors to host head IDs: display path target IDs match the
//! display driver's head numbers; without display paths, the primary monitor
//! is head 0.
use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
            DISPLAYCONFIG_SOURCE_MODE, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
            QueryDisplayConfig,
        },
        Foundation::{LPARAM, POINT, RECT},
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO},
        UI::WindowsAndMessaging::MONITORINFOF_PRIMARY,
    },
    core::BOOL,
};

/// A head and its rectangle on the guest's desktop, in physical pixels.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Head {
    pub id: u32,
    pub rect: RECT,
}

impl Head {
    pub fn point(&self, x: u32, y: u32) -> POINT {
        POINT {
            x: self
                .rect
                .left
                .saturating_add_unsigned(x)
                .min(self.rect.right - 1),
            y: self
                .rect
                .top
                .saturating_add_unsigned(y)
                .min(self.rect.bottom - 1),
        }
    }
}

pub(crate) fn heads() -> Vec<Head> {
    paths().unwrap_or_else(monitors)
}

pub(crate) fn holding(heads: &[Head], rect: &RECT) -> Option<Head> {
    let overlap = |head: &Head| {
        let width = rect.right.min(head.rect.right) - rect.left.max(head.rect.left);
        let height = rect.bottom.min(head.rect.bottom) - rect.top.max(head.rect.top);
        i64::from(width.max(0)) * i64::from(height.max(0))
    };
    heads
        .iter()
        .copied()
        .filter(|head| overlap(head) > 0)
        .max_by_key(overlap)
}

pub(crate) fn active() -> Option<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    let (mut path_count, mut mode_count) = (0, 0);
    // SAFETY: Two counts Windows fills.
    unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) }
        .ok()
        .ok()?;
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    // SAFETY: Arrays of the counts passed, which Windows fills and shortens.
    unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    }
    .ok()
    .ok()?;
    paths.truncate(path_count as usize);
    modes.truncate(mode_count as usize);
    Some((paths, modes))
}

pub(crate) fn source(
    path: &DISPLAYCONFIG_PATH_INFO,
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> Option<DISPLAYCONFIG_SOURCE_MODE> {
    let source = modes.iter().find(|mode| {
        mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            && mode.id == path.sourceInfo.id
            && mode.adapterId == path.sourceInfo.adapterId
    })?;
    // SAFETY: A source mode, by its type.
    Some(unsafe { source.Anonymous.sourceMode })
}

fn paths() -> Option<Vec<Head>> {
    let (paths, modes) = active()?;
    let heads: Vec<Head> = paths
        .iter()
        .filter_map(|path| {
            let source = source(path, &modes)?;
            let (left, top) = (source.position.x, source.position.y);
            Some(Head {
                id: path.targetInfo.id,
                rect: RECT {
                    left,
                    top,
                    right: left.saturating_add_unsigned(source.width),
                    bottom: top.saturating_add_unsigned(source.height),
                },
            })
        })
        .collect();
    (!heads.is_empty()).then_some(heads)
}

fn monitors() -> Vec<Head> {
    unsafe extern "system" fn each(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        // SAFETY: `data` is the list `monitors` passed.
        let monitors = unsafe { &mut *(data.0 as *mut Vec<(bool, RECT)>) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: A monitor Windows passed and a sized structure.
        if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            let primary = info.dwFlags & MONITORINFOF_PRIMARY != 0;
            monitors.push((primary, info.rcMonitor));
        }
        true.into()
    }
    let mut monitors: Vec<(bool, RECT)> = Vec::new();
    // SAFETY: The callback fills the list, which outlives the call.
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&raw mut monitors as isize));
    }
    monitors.sort_by_key(|(primary, _)| !primary);
    (0..)
        .zip(monitors)
        .map(|(id, (_, rect))| Head { id, rect })
        .collect()
}
