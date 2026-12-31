//! Multi-reboot test-signing setup for test-signed driver images (`test.cer`).
//! `bcdedit` requires Secure Boot off before enabling test signing, and
//! BitLocker must be suspended across those restarts because both changes
//! alter TPM measurements. Uninstalling (or installing a signed image without
//! `test.cer`) reverts only what [`RECORD`] recorded, keeping any upgraded
//! display adapter.
mod certificates;
mod host;

use super::{
    install, power,
    system::{self, Value, wide},
};
use crate::{protocol::message::FirmwareSetting, text::Text};
pub(super) use certificates::package_certificate;
use certificates::{distrust, trust};
use host::Host;
use std::{path::Path, process::Command, thread, time::Duration};
use windows_sys::Win32::{
    Devices::DeviceAndDriverInstallation::SetupSetNonInteractiveMode,
    System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTSGetActiveConsoleSessionId, WTSSendMessageW,
    },
    UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST},
};

const RECORD: &str = r"SOFTWARE\Thufur\Guest Tools\Test Mode";
pub(super) const CERTIFICATE: &str = "test.cer";
const DRIVERS: &str = "drivers";

#[derive(Debug, Default, Eq, PartialEq)]
struct Record {
    certificate: String,
    /// Secure Boot was on, and it had the host turn it off.
    secure_boot: bool,
    /// It set test signing.
    signing: bool,
    pending: bool,
}

impl Record {
    fn read() -> Option<Self> {
        let flag = |name| system::number(RECORD, name) == Some(1);
        let certificate = system::get(RECORD, "Certificate")?.pop()?;
        Some(Self {
            certificate,
            secure_boot: flag("SecureBoot"),
            signing: flag("TestSigning"),
            pending: flag("Pending"),
        })
    }

    fn write(&self) -> Result<(), String> {
        system::set(RECORD, "Certificate", Value::Text(&self.certificate))
            .and_then(|()| {
                for (name, on) in [
                    ("SecureBoot", self.secure_boot),
                    ("TestSigning", self.signing),
                    ("Pending", self.pending),
                ] {
                    system::set(RECORD, name, Value::Number(on.into()))?;
                }
                Ok(())
            })
            .map_err(|error| error.to_string())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Next {
    Drivers,
    Host(FirmwareSetting),
    Restart,
}

pub(super) struct Plan {
    pub drivers: bool,
    then: Then,
    host: Option<Host>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Then {
    Nothing,
    Host(FirmwareSetting),
    Restart,
    OffAtRestart,
}

impl Plan {
    const DRIVERS_NOW: Self = Self {
        drivers: true,
        then: Then::Nothing,
        host: None,
    };

    fn then(drivers: bool, then: Then) -> Self {
        Self {
            drivers,
            then,
            host: None,
        }
    }

    /// Connects to the host if needed; the agent service must not hold the carrier.
    pub fn ready(&mut self) {
        if matches!(self.then, Then::Host(_)) {
            self.host = Host::connect();
        }
    }

    pub fn restarts(&self) -> bool {
        match self.then {
            Then::Host(_) => self.host.is_some(),
            Then::Restart => true,
            Then::Nothing | Then::OffAtRestart => false,
        }
    }

    pub fn note(&self) -> Option<&'static str> {
        let text = match (self.then, self.host.is_some()) {
            (Then::Nothing, _) => return None,
            (Then::Host(FirmwareSetting::SecureBoot(false)), true) => Text::ShutDownForSecureBoot,
            (Then::Host(FirmwareSetting::SecureBoot(true)), true) => {
                Text::ShutDownForSecureBootBack
            }
            (Then::Host(FirmwareSetting::SecureBoot(false)), false) => Text::TurnOffSecureBoot,
            (Then::Host(FirmwareSetting::SecureBoot(true)), false) => Text::TurnOnSecureBoot,
            (Then::Host(FirmwareSetting::ThufurDisplay { .. }), true) => Text::ShutDownForDisplay,
            (Then::Host(FirmwareSetting::ThufurDisplay { .. }), false) => Text::ChangeDisplay,
            (Then::Restart, _) => Text::RestartForSigning,
            (Then::OffAtRestart, _) => Text::TestModeOffAtRestart,
        };
        Some(text.get())
    }

    pub fn finish(self) -> bool {
        match (self.then, self.host) {
            (Then::Host(setting), Some(host)) => host.restart(setting),
            (Then::Restart, _) => {
                power::shut_down(true);
                true
            }
            _ => true,
        }
    }
}

pub(super) fn consent(drivers: &Path) -> Option<String> {
    if !drivers.join(CERTIFICATE).exists() || test_signing() {
        return None;
    }
    let secure_boot = secure_boot();
    let mut steps = vec![Text::TestModeSigning, Text::TestModeBitLocker];
    if secure_boot {
        steps.insert(0, Text::TestModeSecureBoot);
    }
    steps.push(match secure_boot {
        true => Text::TestModeRestartTwice,
        false => Text::TestModeRestartOnce,
    });
    let mut text = Text::TestModeIntro.get().to_string();
    for step in steps {
        text.push_str("\n\u{2022} ");
        text.push_str(step.get());
    }
    for paragraph in [
        Text::TestModeGames,
        match secure_boot {
            true => Text::TestModeRevertSecureBoot,
            false => Text::TestModeRevert,
        },
    ] {
        text.push_str("\n\n");
        text.push_str(paragraph.get());
    }
    Some(text)
}

pub(super) fn install(drivers: &Path, target: &Path) -> Result<Plan, String> {
    let certificate = drivers.join(CERTIFICATE);
    if !certificate.exists() {
        return revert();
    }
    let mut record = Record::read().unwrap_or_default();
    let thumbprint =
        trust(&certificate).map_err(|error| Text::TrustCertificateFailed.with(&[&error]))?;
    // Only the image's own certificate stays trusted, so that a replaced
    // signing key loses its trust with the next update.
    let replaced = std::mem::replace(&mut record.certificate, thumbprint);
    if !replaced.is_empty() && replaced != record.certificate {
        distrust(&replaced)?;
    }
    record.pending = !test_signing() || install::replaceable_display();
    record.write()?;
    if !record.pending {
        return Ok(Plan::DRIVERS_NOW);
    }
    // The service installs the drivers from here once the image has gone.
    let copy = target.join(DRIVERS);
    let copied = std::fs::create_dir_all(&copy).and_then(|()| {
        for entry in std::fs::read_dir(drivers)? {
            let from = entry?.path();
            let to = copy.join(from.file_name().unwrap_or_default());
            install::writable(&to);
            std::fs::copy(&from, &to)?;
            install::writable(&to);
        }
        Ok(())
    });
    copied.map_err(|error| Text::CopyDriversFailed.with(&[&error.to_string()]))?;
    let then = match next(&mut record, true)? {
        Next::Drivers => return Ok(Plan::DRIVERS_NOW),
        Next::Host(setting) => Then::Host(setting),
        Next::Restart => Then::Restart,
    };
    Ok(Plan::then(false, then))
}

pub(super) fn revert() -> Result<Plan, String> {
    let Some(record) = Record::read() else {
        return Ok(Plan::DRIVERS_NOW);
    };
    distrust(&record.certificate)?;
    let secure_boot = record.secure_boot && !secure_boot();
    if (record.signing || secure_boot) && bitlocker_on() {
        suspend_bitlocker(1)?;
    }
    if record.signing {
        bcdedit(&["/deletevalue", "testsigning"])?;
    }
    system::delete(RECORD).map_err(|error| error.to_string())?;
    let then = match (secure_boot, record.signing) {
        (true, _) => Then::Host(FirmwareSetting::SecureBoot(true)),
        (false, true) => Then::OffAtRestart,
        (false, false) => Then::Nothing,
    };
    Ok(Plan::then(true, then))
}

pub(super) fn resume() {
    let Some(mut record) = Record::read().filter(|record| record.pending) else {
        return;
    };
    let report = match next(&mut record, false) {
        Ok(Next::Host(_)) => return,
        Ok(Next::Restart) => return power::shut_down(true),
        Ok(Next::Drivers) => {
            // A package Windows cannot verify fails rather than asking, as
            // the service has no desktop.
            // SAFETY: Sets this process's SetupAPI mode.
            unsafe { SetupSetNonInteractiveMode(1) };
            let copy = install::target().join(DRIVERS);
            let installed = install::install_drivers(&copy);
            let _ = std::fs::remove_dir_all(&copy);
            match installed {
                Ok(()) => Text::DriversInstalled.get().to_string(),
                Err(error) => Text::DriversFailed.with(&[&error]),
            }
        }
        Err(error) => error,
    };
    record.pending = false;
    let _ = record.write();
    tell(&report);
}

/// When `!installing` (service resume), failing to observe test signing after
/// it was set aborts the install.
fn next(record: &mut Record, installing: bool) -> Result<Next, String> {
    let display =
        install::replaceable_display().then_some(Next::Host(FirmwareSetting::ThufurDisplay {
            secure_boot: false,
        }));
    if test_signing() {
        return Ok(display.unwrap_or(Next::Drivers));
    }
    if secure_boot() {
        if installing && !record.secure_boot {
            if bitlocker_on() {
                suspend_bitlocker(2)?;
            }
            record.secure_boot = true;
            record.write()?;
        }
        return Ok(display.unwrap_or(Next::Host(FirmwareSetting::SecureBoot(false))));
    }
    if record.signing && !installing {
        return display.ok_or_else(|| Text::TestSigningNotActive.get().to_string());
    }
    // A machine whose Secure Boot was off restarts once, for test signing.
    if installing && !record.secure_boot && bitlocker_on() {
        suspend_bitlocker(1)?;
    }
    bcdedit(&["/set", "testsigning", "on"])
        .map_err(|error| Text::TestSigningFailed.with(&[&error]))?;
    record.signing = true;
    record.write()?;
    Ok(display.unwrap_or(Next::Restart))
}

pub(super) fn test_signing() -> bool {
    system::get(r"SYSTEM\CurrentControlSet\Control", "SystemStartOptions")
        .and_then(|values| values.into_iter().next())
        .is_some_and(|options| options.to_ascii_uppercase().contains("TESTSIGNING"))
}

fn secure_boot() -> bool {
    let key = r"SYSTEM\CurrentControlSet\Control\SecureBoot\State";
    system::number(key, "UEFISecureBootEnabled") == Some(1)
}

fn system_drive() -> String {
    std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into())
}

/// Editions without BitLocker lack `Win32_EncryptableVolume`, so query errors mean off.
fn bitlocker_on() -> bool {
    let query = format!(
        "(Get-CimInstance -Namespace root/cimv2/Security/MicrosoftVolumeEncryption \
         -ClassName Win32_EncryptableVolume -Filter \"DriveLetter='{}'\").ProtectionStatus",
        system_drive()
    );
    Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &query])
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).trim() == "1")
}

fn suspend_bitlocker(restarts: u32) -> Result<(), String> {
    let drive = system_drive();
    let count = restarts.to_string();
    let arguments = ["-protectors", "-disable", &drive, "-RebootCount", &count];
    run("manage-bde", &arguments).map_err(|error| Text::BitLockerFailed.with(&[&error]))
}

fn bcdedit(arguments: &[&str]) -> Result<(), String> {
    run("bcdedit", arguments)
}

fn run(program: &str, arguments: &[&str]) -> Result<(), String> {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .map_err(|error| format!("{program}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let said = [&output.stdout, &output.stderr]
        .map(|bytes| String::from_utf8_lossy(bytes).trim().to_string());
    Err(said
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Displays `text` in the active console session because the service has no desktop.
fn tell(text: &str) {
    let (title, text) = (wide(Text::ProductName.get()), wide(text));
    loop {
        // SAFETY: Reads the console's session, or 0xffffffff for none.
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if super::service::signed_in(session) {
            let mut response = 0;
            // SAFETY: Terminated strings whose lengths in bytes leave out
            // the terminator; the call does not wait for an answer.
            unsafe {
                WTSSendMessageW(
                    WTS_CURRENT_SERVER_HANDLE,
                    session,
                    title.as_ptr(),
                    (title.len() as u32 - 1) * 2,
                    text.as_ptr(),
                    (text.len() as u32 - 1) * 2,
                    MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND | MB_TOPMOST,
                    0,
                    &mut response,
                    0,
                )
            };
            return;
        }
        thread::sleep(Duration::from_secs(2));
    }
}
