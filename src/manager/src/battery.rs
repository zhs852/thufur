//! macOS watches battery changes via notifications; other hosts poll on each check.
pub(crate) use thufur_config::host::battery::{State, read};

pub(crate) struct Connection {
    watch: Watch,
    state: Option<State>,
}

impl Connection {
    pub(crate) fn open() -> Result<Self, String> {
        Ok(Self {
            watch: Watch::open()?,
            state: None,
        })
    }

    pub(crate) fn update(
        &mut self,
        force: bool,
        send: impl FnOnce(State) -> Result<(), String>,
    ) -> Result<(), String> {
        if !force && !self.watch.changed()? && self.state.is_some() {
            return Ok(());
        }
        // A restored VM retains its device topology when the current host has no battery.
        let current = read().inspect_err(|_| self.state = None)?;
        let state = current.unwrap_or_else(State::ac);
        if force || self.state != Some(state) {
            send(state)?;
            self.state = Some(state);
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
use macos::Watch;
#[cfg(not(target_os = "macos"))]
use polled::Watch;

#[cfg(target_os = "macos")]
mod macos {
    pub(super) struct Watch(i32);

    impl Watch {
        pub(super) fn open() -> Result<Self, String> {
            let mut token = 0;
            // SAFETY: The static name and output slot are live for the call.
            let status = unsafe {
                notify_register_check(
                    c"com.apple.system.powersources.timeremaining".as_ptr(),
                    &mut token,
                )
            };
            if status != NOTIFY_STATUS_OK {
                return Err("Unable to monitor the host's internal battery.".into());
            }
            Ok(Self(token))
        }

        pub(super) fn changed(&self) -> Result<bool, String> {
            let mut changed = 0;
            // SAFETY: The output slot is live; an invalid token only reports failure.
            if unsafe { notify_check(self.0, &mut changed) } != NOTIFY_STATUS_OK {
                return Err("Unable to monitor the host's internal battery.".into());
            }
            Ok(changed != 0)
        }
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            notify_cancel(self.0);
        }
    }

    const NOTIFY_STATUS_OK: u32 = 0;

    unsafe extern "C" {
        fn notify_register_check(name: *const std::ffi::c_char, token: *mut i32) -> u32;
        fn notify_check(token: i32, changed: *mut i32) -> u32;
        safe fn notify_cancel(token: i32) -> u32;
    }
}

#[cfg(not(target_os = "macos"))]
mod polled {
    pub(super) struct Watch;

    impl Watch {
        pub(super) fn open() -> Result<Self, String> {
            Ok(Self)
        }

        pub(super) fn changed(&self) -> Result<bool, String> {
            Ok(true)
        }
    }
}
