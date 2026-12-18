use super::battery::State;
pub use super::vulkan::graphics_memory;
use std::{io, ptr};
use windows_sys::Win32::System::{
    Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS},
    Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueA},
    SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
    SystemServices::{TIME_ZONE_ID_DAYLIGHT, TIME_ZONE_ID_STANDARD},
    Time::{GetTimeZoneInformation, TIME_ZONE_ID_INVALID, TIME_ZONE_INFORMATION},
    WindowsProgramming::{
        AC_LINE_ONLINE, BATTERY_FLAG_CHARGING, BATTERY_FLAG_CRITICAL, BATTERY_FLAG_NO_BATTERY,
        BATTERY_FLAG_UNKNOWN,
    },
};

pub fn memory() -> Result<u64, String> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: The output size matches the structure.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok(status.ullTotalPhys)
}

fn processor(name: &std::ffi::CStr, kind: u32, bytes: &mut [u8]) -> Option<usize> {
    let mut size = bytes.len() as u32;
    // SAFETY: Both names are terminated and the buffer holds size bytes.
    let status = unsafe {
        RegGetValueA(
            HKEY_LOCAL_MACHINE,
            c"HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"
                .as_ptr()
                .cast(),
            name.as_ptr().cast(),
            kind,
            ptr::null_mut(),
            bytes.as_mut_ptr().cast(),
            &mut size,
        )
    };
    (status == 0).then_some(size as usize)
}

/// Windows sets no limit on a process's sockets.
pub fn prepare_file_limits() -> Result<(), String> {
    Ok(())
}

pub fn cpu_mhz() -> u32 {
    let mut bytes = [0; 4];
    match processor(c"~MHz", RRF_RT_REG_DWORD, &mut bytes) {
        Some(4) => u32::from_le_bytes(bytes),
        _ => 0,
    }
}

pub fn brand() -> Option<String> {
    let mut bytes = [0; 256];
    let size = processor(c"ProcessorNameString", RRF_RT_REG_SZ, &mut bytes)?;
    let text = std::ffi::CStr::from_bytes_with_nul(&bytes[..size]).ok()?;
    Some(text.to_str().ok()?.to_owned())
}

pub fn utc_offset() -> i64 {
    let mut zone = TIME_ZONE_INFORMATION::default();
    // SAFETY: The output lives through the call.
    let season = match unsafe { GetTimeZoneInformation(&mut zone) } {
        TIME_ZONE_ID_INVALID => return 0,
        TIME_ZONE_ID_STANDARD => zone.StandardBias,
        TIME_ZONE_ID_DAYLIGHT => zone.DaylightBias,
        _ => 0,
    };
    -60 * (i64::from(zone.Bias) + i64::from(season))
}

pub fn battery() -> Result<Option<State>, String> {
    let mut power = SYSTEM_POWER_STATUS::default();
    // SAFETY: The output lives through the call.
    if unsafe { GetSystemPowerStatus(&mut power) } == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    let flags = u32::from(power.BatteryFlag);
    if flags == BATTERY_FLAG_UNKNOWN
        || flags & BATTERY_FLAG_NO_BATTERY != 0
        || power.BatteryLifePercent > 100
    {
        return Ok(None);
    }
    Ok(Some(State::battery(
        u32::from(power.BatteryLifePercent),
        u32::from(power.ACLineStatus) == AC_LINE_ONLINE,
        flags & BATTERY_FLAG_CHARGING != 0,
        flags & BATTERY_FLAG_CRITICAL != 0,
    )))
}
