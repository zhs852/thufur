use std::sync::{Arc, Mutex};

type UpdateHandler = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub struct Updates(Mutex<Option<UpdateHandler>>);

/// What wakes the frontend: new frames, a session's state, and what seamless
/// mode follows of a guest's desktop, which changes far more often.
#[derive(Clone, Default)]
pub struct Channels {
    pub(crate) notifications: Arc<Mutex<crate::notifications::Pending>>,
    pub frames: Arc<Updates>,
    pub state: Arc<Updates>,
    pub desktop: Arc<Updates>,
}

impl Updates {
    pub fn set(&self, handler: Option<UpdateHandler>) {
        // Unregistering waits for an in-flight callback before its context dies.
        *self.0.lock().unwrap() = handler;
    }

    pub(crate) fn notify(&self) {
        if let Some(handler) = self.0.lock().unwrap().as_ref() {
            handler();
        }
    }
}
