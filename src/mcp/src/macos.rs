//! macOS: the helper finds the app through its App Group and Launch
//! Services.
use block2::RcBlock;
use objc2::AnyThread;
use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_foundation::{NSError, NSString, NSURL, NSUserDefaults, ns_string};
use std::{path::Path, process::ExitCode, sync::mpsc};
use thufur_mcp::{
    access::Access,
    helper::{self, LAUNCH},
};

pub fn main() -> ExitCode {
    helper::main(stored, open_app)
}

/// The access Settings stores in the App Group's defaults.
fn stored() -> Access {
    let defaults = NSUserDefaults::initWithSuiteName(
        NSUserDefaults::alloc(),
        Some(&NSString::from_str(thufur_mcp::socket::GROUP)),
    );
    let value = defaults.and_then(|defaults| defaults.stringForKey(ns_string!("agentAccess")));
    Access::parse(value.map(|value| value.to_string()).as_deref())
}

/// Opens the app this helper is in, in the background and hidden, so an
/// agent's start takes neither focus nor the screen.
fn open_app() -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    // Thufur.app/Contents/Helpers/thufur-mcp
    let app = executable
        .ancestors()
        .nth(3)
        .filter(|app| app.extension().is_some_and(|extension| extension == "app"))
        .and_then(Path::to_str)
        .ok_or("the helper is not inside the app")?;
    let configuration = NSWorkspaceOpenConfiguration::configuration();
    configuration.setActivates(false);
    configuration.setHides(true);
    configuration.setAddsToRecentItems(false);
    let (sender, opened) = mpsc::channel();
    let done = RcBlock::new(move |_: *mut NSRunningApplication, error: *mut NSError| {
        // SAFETY: LaunchServices passes a valid error or none for the call.
        let error = unsafe { error.as_ref() };
        let _ = sender.send(error.map(|error| error.localizedDescription().to_string()));
    });
    NSWorkspace::sharedWorkspace().openApplicationAtURL_configuration_completionHandler(
        &NSURL::fileURLWithPath(&NSString::from_str(app)),
        &configuration,
        Some(&done),
    );
    match opened.recv_timeout(LAUNCH) {
        Ok(None) => Ok(()),
        Ok(Some(error)) => Err(error),
        Err(_) => Err("macOS did not answer".into()),
    }
}
