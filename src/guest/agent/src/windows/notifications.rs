use super::{desktop::AGENT, install};
use std::{
    io::{self, PipeWriter, Read},
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
};
use thufur_guest_protocol::{
    AGENT_VERSION, StreamId,
    frame::Decoder,
    message::{Decoded, Message, Notification},
};
use windows::{
    Foundation::Uri,
    Management::Deployment::{AddPackageOptions, PackageManager, RemovalOptions},
    Win32::{
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
        UI::Shell::UrlCreateFromPathW,
    },
    core::{HSTRING, PWSTR, Result, h},
};

const NAME: &HSTRING = h!("Thufur.Tools.Notifications");
const PUBLISHER: &HSTRING = h!("CN=Thufur, O=Thufur");
pub(super) const PACKAGE: &str = "notifications.msix";
const HELPER: &str = "thufur-notifications.exe";
pub(super) const TASK: &str = "thufur_notification_task.dll";
pub(super) const FILES: [&str; 3] = [PACKAGE, HELPER, TASK];

fn uri(path: &Path) -> Result<Uri> {
    let mut url = [0; 2048];
    let mut len = url.len() as u32;
    // SAFETY: A terminated path and a writable buffer of len code units.
    unsafe { UrlCreateFromPathW(&HSTRING::from(path), PWSTR(url.as_mut_ptr()), &mut len, 0)? };
    Uri::CreateUri(&HSTRING::from_wide(&url[..len as usize]))
}

fn packages(action: impl FnOnce(PackageManager) -> Result<()>) -> Result<()> {
    // SAFETY: Package deployment runs before the thread creates any UI.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
    let result = PackageManager::new().and_then(action);
    // SAFETY: Balances CoInitializeEx on this thread.
    unsafe { CoUninitialize() };
    result
}

pub(super) fn available() -> bool {
    let folder = install::target();
    if !FILES.iter().all(|file| folder.join(file).is_file()) {
        return false;
    }
    // The installer may run as a different user.
    packages(|manager| {
        let options = AddPackageOptions::new()?;
        for package in
            manager.FindPackagesByUserSecurityIdNamePublisher(&HSTRING::new(), NAME, PUBLISHER)?
        {
            let v = package.Id()?.Version()?;
            if format!("{}.{}.{}", v.Major, v.Minor, v.Build) == AGENT_VERSION {
                return Ok(());
            }
        }
        options.SetExternalLocationUri(&uri(&folder)?)?;
        manager
            .AddPackageByUriAsync(&uri(&folder.join(PACKAGE))?, &options)?
            .join()?
            .ExtendedErrorCode()?
            .ok()
    })
    .is_ok()
}

pub(super) fn unregister() {
    let _ = packages(|manager| {
        for package in manager.FindPackagesByNamePublisher(NAME, PUBLISHER)? {
            manager
                .RemovePackageWithOptionsAsync(
                    &package.Id()?.FullName()?,
                    RemovalOptions::RemoveForAllUsers,
                )?
                .join()?
                .ExtendedErrorCode()?
                .ok()?;
        }
        Ok(())
    });
}

pub(super) fn set(current: &mut Option<Arc<PipeWriter>>, enabled: bool) {
    if !enabled {
        *current = None;
        return;
    }
    if current.is_some() {
        return;
    }
    let (Some((shared, guest)), Ok((input, stop))) = (AGENT.get(), io::pipe()) else {
        return;
    };
    let active = Arc::downgrade(current.insert(Arc::new(stop)));
    thread::spawn(move || {
        // The previous listener must unregister its task before the next registers.
        static LISTENER: Mutex<()> = Mutex::new(());
        let _guard = LISTENER.lock().unwrap();
        if active.strong_count() == 0 {
            return;
        }
        let mut child = Command::new(install::target().join(HELPER))
            .stdin(input)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(child) = &mut child {
            receive(child.stdout.take().unwrap(), |id, content| {
                shared.with(|agent| {
                    if active.strong_count() != 0 {
                        agent.notification(id, content);
                    }
                });
            });
        }
        {
            let mut state = guest.state();
            if active.strong_count() != 0 {
                state.notifications = None;
            }
        }
        if let Ok(mut child) = child {
            let _ = child.wait();
        }
    });
}

fn receive(mut output: impl Read, mut send: impl FnMut(u32, Option<Notification>)) {
    let mut decoder = Decoder::default();
    let mut bytes = [0; 4096];
    while let Ok(n @ 1..) = output.read(&mut bytes) {
        decoder.push(&bytes[..n]);
        while let Some(frame) = decoder.next_frame().transpose() {
            let Ok(frame) = frame else { return };
            if frame.stream != StreamId::CONTROL {
                return;
            }
            let Ok(Decoded::Message(Message::Notification { id, content })) =
                Message::decode(&frame.payload)
            else {
                return;
            };
            send(id, content);
        }
    }
}
