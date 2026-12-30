use super::system::wide;
use std::{
    ffi::c_void,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::WAIT_OBJECT_0,
    System::{
        Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
        RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken},
        Services::{
            RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN,
            SERVICE_ACCEPT_STOP, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN,
            SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_STATUS, SERVICE_STATUS_HANDLE,
            SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
            SetServiceStatus, StartServiceCtrlDispatcherW,
        },
        Threading::{
            CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
            PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
        },
    },
};

pub const NAME: &str = "ThufurAgent";
const CHECK: Duration = Duration::from_secs(1);

static STOP: AtomicBool = AtomicBool::new(false);
static STATUS: Mutex<usize> = Mutex::new(0);

pub fn run() -> Result<(), String> {
    let mut name = wide(NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: A terminated table whose names outlive the dispatcher.
    match unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } {
        0 => Err(std::io::Error::last_os_error().to_string()),
        _ => Ok(()),
    }
}

fn report(state: u32) {
    let handle = *STATUS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let accepted = match state {
        SERVICE_RUNNING => {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        }
        _ => 0,
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 3000,
    };
    // SAFETY: The handle the control handler's registration returned.
    unsafe { SetServiceStatus(handle as SERVICE_STATUS_HANDLE, &status) };
}

unsafe extern "system" fn control(control: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP.store(true, Ordering::SeqCst);
            report(SERVICE_STOP_PENDING);
        }
        // The loop notices the console's new session on its next check.
        SERVICE_CONTROL_SESSIONCHANGE => {}
        _ => {}
    }
    0
}

unsafe extern "system" fn main(_: u32, _: *mut windows_sys::core::PWSTR) {
    let name = wide(NAME);
    // SAFETY: A static handler and a terminated name.
    let handle = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(control), null()) };
    *STATUS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = handle as usize;
    report(SERVICE_RUNNING);
    // An install that waited for this start goes on beside the agent.
    std::thread::spawn(super::test_mode::resume);
    let mut agent: Option<(u32, OwnedHandle)> = None;
    while !STOP.load(Ordering::SeqCst) {
        // SAFETY: Reads the console's session, or 0xffffffff for none.
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        let running = agent.as_ref().is_some_and(|(owner, process)| {
            // SAFETY: Polling an owned process handle.
            *owner == session
                && unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } != WAIT_OBJECT_0
        });
        if !running {
            if let Some((_, process)) = agent.take() {
                // SAFETY: Ending the agent of a session that lost the console.
                unsafe { TerminateProcess(process.as_raw_handle(), 0) };
            }
            agent = start(session).map(|process| (session, process));
        }
        std::thread::sleep(CHECK);
    }
    if let Some((_, process)) = agent {
        // SAFETY: Ending the service's own agent as it stops.
        unsafe { TerminateProcess(process.as_raw_handle(), 0) };
    }
    report(SERVICE_STOPPED);
}

fn user(session: u32) -> Option<OwnedHandle> {
    if session == u32::MAX {
        return None;
    }
    let mut token = null_mut();
    // SAFETY: The service runs as LocalSystem, which may ask for a session's
    // token.
    if unsafe { WTSQueryUserToken(session, &mut token) } == 0 {
        return None;
    }
    // SAFETY: The call opened the token for this service alone.
    Some(unsafe { OwnedHandle::from_raw_handle(token) })
}

pub fn signed_in(session: u32) -> bool {
    user(session).is_some()
}

fn start(session: u32) -> Option<OwnedHandle> {
    let token = user(session)?;
    let executable = std::env::current_exe().ok()?;
    let mut command = wide(&format!("\"{}\" run", executable.display()));
    let mut desktop = wide(r"winsta0\default");
    let mut environment = null_mut();
    // SAFETY: The user's environment for the token, destroyed below.
    let have_environment =
        unsafe { CreateEnvironmentBlock(&mut environment, token.as_raw_handle(), 0) } != 0;
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: desktop.as_mut_ptr(),
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: Terminated, writable command line and desktop; the
    // environment block, if any, belongs to the token's user.
    let started = unsafe {
        CreateProcessAsUserW(
            token.as_raw_handle(),
            null(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            if have_environment {
                environment
            } else {
                null_mut()
            },
            null(),
            &startup,
            &mut process,
        )
    } != 0;
    if have_environment {
        // SAFETY: The block CreateEnvironmentBlock returned.
        unsafe { DestroyEnvironmentBlock(environment) };
    }
    if !started {
        return None;
    }
    // SAFETY: The new process's handles are this call's to close or keep.
    unsafe {
        drop(OwnedHandle::from_raw_handle(process.hThread));
        Some(OwnedHandle::from_raw_handle(process.hProcess))
    }
}
