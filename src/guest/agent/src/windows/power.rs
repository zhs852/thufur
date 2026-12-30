use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
};
use thufur_guest_protocol::message::Power;
use windows_sys::Win32::{
    Foundation::{ERROR_NOT_ALL_ASSIGNED, GetLastError},
    Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
    },
    System::{
        RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId},
        Shutdown::{
            EWX_POWEROFF, EWX_REBOOT, ExitWindowsEx, InitiateShutdownW, SHTDN_REASON_FLAG_PLANNED,
            SHTDN_REASON_MAJOR_OPERATINGSYSTEM, SHTDN_REASON_MAJOR_OTHER,
            SHTDN_REASON_MINOR_RECONFIG, SHUTDOWN_FORCE_OTHERS, SHUTDOWN_POWEROFF,
            SHUTDOWN_RESTART,
        },
        Threading::{GetCurrentProcess, GetCurrentProcessId, OpenProcessToken},
    },
};

pub(crate) fn power(power: Power) {
    if let Err(error) = request(power) {
        let action = match power {
            Power::Off => "shut down",
            Power::Restart => "restart",
        };
        eprintln!("thufur-agent: cannot {action} the guest ({error})");
    }
}

fn request(power: Power) -> io::Result<()> {
    allow_shutdown()?;
    let flags = match power {
        Power::Off => EWX_POWEROFF,
        Power::Restart => EWX_REBOOT,
    };
    // SAFETY: Takes flags only; Windows ends the session on its own.
    match unsafe { ExitWindowsEx(flags, SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED) } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Callers outside the console session (such as the service) must pass
/// `SHUTDOWN_FORCE_OTHERS` or Windows refuses while a user is signed in.
/// Retries because a service starting at boot may call before Windows accepts
/// shutdown requests.
pub(super) fn shut_down(restart: bool) {
    let _ = allow_shutdown();
    let mut flags = if restart {
        SHUTDOWN_RESTART
    } else {
        SHUTDOWN_POWEROFF
    };
    if !at_console() {
        flags |= SHUTDOWN_FORCE_OTHERS;
    }
    let reason = SHTDN_REASON_MAJOR_OPERATINGSYSTEM
        | SHTDN_REASON_MINOR_RECONFIG
        | SHTDN_REASON_FLAG_PLANNED;
    for _ in 0..30 {
        // SAFETY: No machine name or message, only flags.
        if unsafe { InitiateShutdownW(null(), null(), 0, flags, reason) } == 0 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

fn at_console() -> bool {
    let mut session = 0;
    // SAFETY: This process's id and an out value.
    let read = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } != 0;
    // SAFETY: Reads the console's session, or 0xffffffff for none.
    read && session == unsafe { WTSGetActiveConsoleSessionId() }
}

/// Turns on the shutdown privilege, which a signed-in user holds turned off.
pub(super) fn allow_shutdown() -> io::Result<()> {
    let mut token = null_mut();
    // SAFETY: The current process's pseudo-handle and an out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The call opened the token for this process alone.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: Default::default(),
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: The privilege's terminated name and the LUID it fills.
    if unsafe {
        LookupPrivilegeValueW(null(), SE_SHUTDOWN_NAME, &mut privileges.Privileges[0].Luid)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: One privilege for the open token, without its previous state.
    if unsafe {
        AdjustTokenPrivileges(
            token.as_raw_handle(),
            0,
            &privileges,
            0,
            null_mut(),
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // It succeeds without turning on a privilege the token lacks.
    // SAFETY: Reads the calling thread's last error.
    match unsafe { GetLastError() } {
        ERROR_NOT_ALL_ASSIGNED => Err(io::Error::from_raw_os_error(ERROR_NOT_ALL_ASSIGNED as i32)),
        _ => Ok(()),
    }
}
