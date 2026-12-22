//! The Windows backend: the carrier through WinUSB, the clipboard through a
//! message-only window, drags through OLE, the shared folder through Cloud
//! Files, the player through SMTC, the windows, taskbars and notification
//! area for seamless mode, the guest's names on its network, the service
//! that starts the agent in the signed-in session, and the installer the
//! image's Setup runs.
//!
//! `thufur-agent` takes `run` (the default) in a user's session, `service`
//! from the service manager, `install` and `uninstall` with an optional
//! `/quiet`, and runs as the image's Setup when its file is `setup.exe`,
//! in any case.
mod applications;
mod capture;
mod carrier;
pub mod clipboard;
mod desktop;
mod drag;
mod heads;
mod hold;
mod install;
mod media;
mod network;
mod ole;
mod pointer;
mod power;
mod resolution;
mod seamless;
mod service;
mod shell;
mod sync;
mod system;
mod test_mode;
mod tray;

pub use ole::dropped;
pub(crate) use system::{ended, languages, terminate};

use crate::Agent;
use std::{process::ExitCode, sync::Arc, thread, time::Duration};
use thufur_guest_protocol::message::{Capability, Feature};
use windows::Win32::UI::{
    HiDpi::{
        DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        DPI_AWARENESS_CONTEXT_SYSTEM_AWARE,
    },
    WindowsAndMessaging::SetProcessDPIAware,
};

/// How often the agent looks for the carrier, or the driver's displays, while
/// absent.
const ABSENT: Duration = Duration::from_millis(500);

pub fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let quiet = arguments
        .iter()
        .any(|argument| argument.eq_ignore_ascii_case("/quiet"));
    let setup = std::env::current_exe().ok().is_some_and(|path| {
        path.file_stem()
            .is_some_and(|stem| stem.eq_ignore_ascii_case("setup"))
    });
    // The agent's pointer positions and windows are in physical pixels. The
    // installer's boxes draw sharp at the system's scale; per monitor, a box
    // with a link would lay out at 96 DPI.
    let agent = !setup && matches!(arguments.first().map(String::as_str), None | Some("run"));
    set_dpi_awareness(match agent {
        true => DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        false => DPI_AWARENESS_CONTEXT_SYSTEM_AWARE,
    });
    let result = match arguments.first().map(String::as_str) {
        // Setup on x86 Windows installs itself, elevated as `install`.
        Some("install") => install::install(quiet),
        _ if setup => install::setup(&arguments, quiet),
        Some("uninstall") => install::uninstall(quiet),
        Some("eject") => arguments.get(1).map_or_else(
            || Err("eject needs a drive".to_string()),
            |drive| install::eject(drive),
        ),
        Some("service") => service::run(),
        None | Some("run") => run(),
        Some(other) => Err(format!("unknown command {other}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("thufur-agent: {error}");
            if !quiet
                && !matches!(
                    arguments.first().map(String::as_str),
                    None | Some("run" | "service")
                )
            {
                system::error(&error);
            }
            ExitCode::FAILURE
        }
    }
}

/// Sets the process's DPI awareness once, before any window exists. Windows
/// before 10 1703 knows only system awareness.
fn set_dpi_awareness(awareness: DPI_AWARENESS_CONTEXT) {
    type SetContext = unsafe extern "system" fn(DPI_AWARENESS_CONTEXT) -> windows::core::BOOL;
    // SAFETY: SetProcessDpiAwarenessContext's type, from Windows 10 1703.
    let set =
        unsafe { system::procedure::<SetContext>("user32.dll", c"SetProcessDpiAwarenessContext") };
    match set {
        // SAFETY: A context constant.
        Some(set) => _ = unsafe { set(awareness) },
        // SAFETY: Takes nothing.
        None => _ = unsafe { SetProcessDPIAware() },
    }
}

pub(crate) type Shared = crate::runtime::Shared<desktop::Guest>;

/// Runs the agent in this session: the clipboard window on its thread, and
/// one epoch for each arrival of the carrier.
fn run() -> Result<(), String> {
    let guest = desktop::Guest::default();
    let mut features = vec![
        Feature::CLIPBOARD,
        Feature::DRAG,
        Feature::WINDOW_LIST,
        Feature::WINDOW_CONTROL,
        Feature::APPLICATIONS,
        Feature::QUERIES,
        Feature::POINTER_HOLD,
        Feature::EXEC,
        Feature::POWER,
        Feature::TRAY,
    ];
    let folders = sync::available();
    if folders {
        features.push(Feature::FOLDERS);
    }
    // Only Thufur's driver can resize heads or dedicate one to a captured window.
    let driver = resolution::supported();
    if driver {
        features.push(Feature::RESOLUTION);
    } else {
        // The displays can come after the agent, as Windows starts or the
        // driver is updated. The service then starts it again to offer them.
        thread::spawn(|| {
            while !resolution::supported() {
                thread::sleep(ABSENT);
            }
            std::process::exit(0);
        });
    }
    let capture = driver && capture::supported();
    if media::start() {
        features.push(Feature::MEDIA);
    }
    if capture {
        features.push(Feature::WINDOW_CAPTURE);
    }
    let capabilities = features
        .into_iter()
        .map(|feature| Capability {
            feature,
            version: 1,
        })
        .collect();
    let agent = Agent::new(
        guest.clone(),
        &system::product(),
        thufur_guest_protocol::AGENT_VERSION,
        capabilities,
    );
    let shared = Shared::new(agent);
    desktop::AGENT
        .set((Arc::clone(&shared), guest.clone()))
        .map_err(|_| "the agent started twice".to_string())?;
    clipboard::start(guest)?;
    drag::start()?;
    if folders {
        sync::start()?;
    }
    if capture {
        capture::start();
    }
    applications::start();
    shell::start()?;
    tray::start()?;
    seamless::start()?;
    hold::start();
    network::start();
    loop {
        match carrier::Carrier::open() {
            Some(carrier) => shared.epoch(Arc::new(carrier)),
            None => thread::sleep(ABSENT),
        }
    }
}
