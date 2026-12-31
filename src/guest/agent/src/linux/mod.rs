mod carrier;
mod clipboard;
mod desktop;
mod folder;
mod install;
mod media;
mod notifications;
mod power;
mod system;

use std::{process::ExitCode, sync::Arc, thread, time::Duration};
use thufur_guest_protocol::message::{Capability, Feature};
use zbus::blocking::{Connection, fdo::DBusProxy};

pub(crate) type Shared = crate::runtime::Shared<desktop::Guest>;

const LOGIND: &str = "org.freedesktop.login1";
const ABSENT: Duration = Duration::from_millis(500);

pub fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let result = match arguments.first().map(String::as_str) {
        None | Some("run") => run(),
        Some("install") => install::install(),
        Some("uninstall") => install::uninstall(),
        Some(other) => Err(format!("unknown command {other}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("thufur-agent: {error}");
            ExitCode::FAILURE
        }
    }
}

fn has_logind() -> bool {
    Connection::system()
        .and_then(|bus| {
            DBusProxy::new(&bus)?
                .name_has_owner(LOGIND.try_into()?)
                .map_err(Into::into)
        })
        .unwrap_or(false)
}

fn run() -> Result<(), String> {
    let guest = desktop::Guest::default();
    let mut features = vec![Feature::EXEC];
    if folder::start() {
        features.push(Feature::FOLDERS);
    }
    if clipboard::start() {
        features.push(Feature::CLIPBOARD);
    }
    if media::start() {
        features.push(Feature::MEDIA);
    }
    if has_logind() {
        features.push(Feature::POWER);
        if notifications::available() {
            features.push(Feature::NOTIFICATIONS);
        }
    }
    let capabilities = features
        .into_iter()
        .map(|feature| Capability {
            feature,
            version: 1,
        })
        .collect();
    let agent = crate::Agent::new(
        guest.clone(),
        &system::product(),
        thufur_guest_protocol::AGENT_VERSION,
        capabilities,
    );
    let shared = Shared::new(agent);
    desktop::AGENT
        .set((Arc::clone(&shared), guest))
        .map_err(|_| "the agent started twice".to_string())?;
    system::start();
    loop {
        match carrier::Carrier::open() {
            Some(carrier) => shared.epoch(Arc::new(carrier)),
            None => thread::sleep(ABSENT),
        }
    }
}
