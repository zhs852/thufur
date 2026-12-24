use super::Action;
use crate::input::Event;
use std::{
    collections::VecDeque,
    sync::{Condvar, Mutex, mpsc::RecvTimeoutError},
    time::Duration,
};

#[derive(Default)]
struct Pending {
    actions: VecDeque<(Action, bool)>,
    buttons: u8,
    closed: bool,
    /// Something besides a command wants the session's loop, as an event of
    /// the VMM's does.
    woken: bool,
}

#[derive(Default)]
pub(super) struct Commands {
    pending: Mutex<Pending>,
    ready: Condvar,
}

impl Commands {
    pub(super) fn send(&self, action: Action) -> Result<(), String> {
        let mut pending = self.pending.lock().unwrap();
        // A closed session waits for its guest to power off, which only a
        // force stop can cut short. Input the window still sends meanwhile,
        // as a machine powers off under the pointer, goes nowhere.
        if pending.closed {
            match action {
                Action::ForceStop => {}
                Action::Input(_)
                | Action::DisplayInfo(_)
                | Action::HostPointer(_)
                | Action::DesktopPaced(_) => return Ok(()),
                _ => return Err("The session has ended.".into()),
            }
        }
        if let Action::DisplayInfo(info) = &action
            && let Some((Action::DisplayInfo(previous), _)) = pending.actions.iter_mut().find(
                |(queued, _)| matches!(queued, Action::DisplayInfo(old) if old.head == info.head),
            )
        {
            *previous = *info;
            return Ok(());
        }
        let motion = match &action {
            Action::Input(Event::Pointer { buttons, .. }) => *buttons == pending.buttons,
            Action::Input(Event::Wheel { .. }) => true,
            _ => false,
        };
        if motion {
            if let Action::Input(Event::Pointer {
                x,
                y,
                dx,
                dy,
                relative,
                ..
            }) = &action
                && let Some((
                    Action::Input(Event::Pointer {
                        x: old_x,
                        y: old_y,
                        dx: old_dx,
                        dy: old_dy,
                        relative: old_relative,
                        ..
                    }),
                    true,
                )) = pending.actions.back_mut()
                && relative == old_relative
                && let Some(sum_x) = old_dx.checked_add(*dx)
                && let Some(sum_y) = old_dy.checked_add(*dy)
                && (-4096..=4096).contains(&sum_x)
                && (-4096..=4096).contains(&sum_y)
            {
                *old_x = *x;
                *old_y = *y;
                *old_dx = sum_x;
                *old_dy = sum_y;
                return Ok(());
            }
            // Reserve room for key/button transitions, releases and VM controls.
            if pending.actions.len() >= 240 {
                return Ok(());
            }
        }
        if pending.actions.len() >= 240
            && matches!(
                &action,
                Action::Input(Event::Key { down: true, .. } | Event::Pointer { .. })
            )
        {
            let index = pending
                .actions
                .iter()
                .position(|(_, motion)| *motion)
                .ok_or("The VM input queue is full.")?;
            pending.actions.remove(index);
        }
        if pending.actions.len() == 256 {
            let index = pending
                .actions
                .iter()
                .position(|(_, motion)| *motion)
                .ok_or("The VM command queue is full.")?;
            pending.actions.remove(index);
        }
        match &action {
            Action::Input(Event::Pointer { buttons, .. }) => pending.buttons = *buttons,
            Action::Input(Event::Release)
            | Action::Pause
            | Action::Resume
            | Action::SaveState
            | Action::Stop
            | Action::ForceStop
            | Action::Restart => pending.buttons = 0,
            _ => {}
        }
        pending.actions.push_back((action, motion));
        self.ready.notify_one();
        Ok(())
    }

    /// The next command, or a timeout once `timeout` passes or [`Self::wake`]
    /// is called.
    pub(super) fn recv_timeout(&self, timeout: Duration) -> Result<Action, RecvTimeoutError> {
        let pending = self.pending.lock().unwrap();
        let (mut pending, _) = self
            .ready
            .wait_timeout_while(pending, timeout, |pending| {
                pending.actions.is_empty() && !pending.closed && !pending.woken
            })
            .unwrap();
        pending.woken = false;
        if pending.closed {
            return Err(RecvTimeoutError::Disconnected);
        }
        pending
            .actions
            .pop_front()
            .map(|(action, _)| action)
            .ok_or(RecvTimeoutError::Timeout)
    }

    /// Ends the loop's wait for a command, so that it looks at the VMM.
    pub(super) fn wake(&self) {
        self.pending.lock().unwrap().woken = true;
        self.ready.notify_one();
    }

    /// A request may stop waiting without ending the session. The stop
    /// must still reach the supervisor, even after the command queue closes.
    pub(super) fn force_stop_pending(&self) -> bool {
        self.pending
            .lock()
            .unwrap()
            .actions
            .iter()
            .any(|(action, _)| matches!(action, Action::ForceStop))
    }

    pub(super) fn close(&self) {
        self.pending.lock().unwrap().closed = true;
        self.ready.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_session_takes_only_a_force_stop() {
        let commands = Commands::default();
        commands.close();
        assert!(commands.send(Action::Stop).is_err());
        commands.send(Action::HostPointer(true)).unwrap();
        assert!(!commands.force_stop_pending());
        commands.send(Action::ForceStop).unwrap();
        assert!(commands.force_stop_pending());
    }
}
