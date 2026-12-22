use super::{Library, Message};
use crate::app::shared;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::Metadata,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use thufur_manager::{Request, UnavailableMachine};
use windows_reactor::{ComponentContext, ComponentTimer};

const INTERVAL: Duration = Duration::from_secs(2);

type Contents = Vec<(OsString, u64, Option<SystemTime>)>;

/// The packages the library could not read, checked so that one the user
/// fixes, moves or deletes outside the app loads again.
#[derive(Default)]
pub struct Packages {
    seen: BTreeMap<PathBuf, Contents>,
    timer: Option<ComponentTimer>,
}

impl Packages {
    pub fn follow(
        &mut self,
        unavailable: &[UnavailableMachine],
        context: &ComponentContext<Library>,
    ) {
        (self.seen).retain(|path, _| unavailable.iter().any(|package| package.path == *path));
        for package in unavailable {
            (self.seen.entry(package.path.clone())).or_insert_with_key(|path| contents(path));
        }
        if self.seen.is_empty() {
            self.timer = None;
        } else if self.timer.is_none() {
            self.timer = Some(context.set_timeout(INTERVAL, Message::CheckPackages));
        }
    }

    pub fn check(&mut self) {
        self.timer = None;
        for (path, seen) in &mut self.seen {
            let now = contents(path);
            if *seen != now {
                *seen = now;
                let path = path.clone();
                std::thread::spawn(move || {
                    let _ = shared().manager.request(Request::Reload { path });
                    shared().notify(false);
                });
            }
        }
    }
}

fn contents(package: &Path) -> Contents {
    let mut contents: Contents = (std::fs::read_dir(package).into_iter().flatten().flatten())
        .map(|entry| {
            let metadata = entry.metadata().ok();
            (
                entry.file_name(),
                metadata.as_ref().map_or(0, Metadata::len),
                metadata.and_then(|metadata| metadata.modified().ok()),
            )
        })
        .collect();
    contents.sort();
    contents
}
