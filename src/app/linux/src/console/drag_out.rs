//! GTK has no file promises, so files are fetched into a cache folder as the
//! drag begins and delivered as paths once they arrive.
use crate::{
    app::{App, ID},
    screen::Screen,
};
use gtk::{gdk, gio, glib, prelude::*, subclass::prelude::*};
use std::{
    cell::{Cell, RefCell},
    fs, io,
    path::PathBuf,
    rc::{Rc, Weak},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use thufur_manager::{Drag, Request, desktop};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    None,
    Queried,
    Dragging,
}

pub struct DragOut {
    app: Weak<App>,
    id: Uuid,
    screen: glib::WeakRef<Screen>,
    phase: Cell<Phase>,
    ended: Box<dyn Fn()>,
    drag: RefCell<Option<gdk::Drag>>,
}

impl DragOut {
    pub fn new(app: &Rc<App>, id: Uuid, screen: &Screen, ended: impl Fn() + 'static) -> Rc<Self> {
        Rc::new(Self {
            app: Rc::downgrade(app),
            id,
            screen: screen.downgrade(),
            phase: Cell::new(Phase::None),
            ended: Box::new(ended),
            drag: RefCell::default(),
        })
    }

    pub fn moved(
        self: &Rc<Self>,
        motion: &gtk::EventControllerMotion,
        (x, y): (f64, f64),
        buttons: u8,
        holding: bool,
    ) -> bool {
        let (Some(app), Some(screen)) = (self.app.upgrade(), self.screen.upgrade()) else {
            return false;
        };
        let phase = self.phase.get();
        if phase == Phase::Dragging {
            return true;
        }
        let view = app.view(self.id);
        let connected = view.as_ref().is_some_and(|view| view.state.tools.is_some());
        if buttons & 1 == 0 || holding || !connected || screen.shows(x, y) {
            self.phase.set(Phase::None);
            return false;
        }
        if phase == Phase::None {
            let Some((head, x, y)) = screen.head_position(x, y) else {
                return false;
            };
            self.phase.set(Phase::Queried);
            let event = Drag::Query { head, x, y };
            let _ = app.manager.request(Request::Drag { id: self.id, event });
        } else if let Some(token) = view.and_then(|view| view.state.guest_drag) {
            self.phase.set(Phase::Dragging);
            if !self.begin(motion, &screen, token) {
                self.end();
            }
        }
        true
    }

    fn begin(
        self: &Rc<Self>,
        motion: &gtk::EventControllerMotion,
        screen: &Screen,
        token: u64,
    ) -> bool {
        let Some(items) = desktop::guest_items(token) else {
            return false;
        };
        let (Some(surface), Some(device)) = (
            screen.native().and_then(|native| native.surface()),
            motion.current_event_device(),
        ) else {
            return false;
        };
        let Some(fetch) = Fetch::start(token, &items) else {
            return false;
        };
        let promise = Promise::new(Arc::clone(&fetch));
        let Some(drag) =
            gdk::Drag::begin(&surface, &device, &promise, gdk::DragAction::COPY, 0.0, 0.0)
        else {
            fetch.cancel();
            return false;
        };
        let folder = items.iter().all(|(_, folder)| *folder);
        let icon = if folder { "folder" } else { "text-x-generic" };
        let icon = gtk::IconTheme::for_display(&screen.display()).lookup_icon(
            icon,
            &[],
            48,
            screen.scale_factor(),
            gtk::TextDirection::None,
            gtk::IconLookupFlags::empty(),
        );
        gtk::DragIcon::set_from_paintable(&drag, &icon, 24, 24);
        let this = Rc::downgrade(self);
        drag.connect_drop_performed(move |_| {
            if let Some(this) = this.upgrade() {
                this.end();
            }
        });
        let this = Rc::downgrade(self);
        drag.connect_cancel(move |_, _| {
            fetch.cancel();
            if let Some(this) = this.upgrade() {
                this.end();
            }
        });
        self.drag.replace(Some(drag));
        true
    }

    fn end(&self) {
        self.phase.set(Phase::None);
        self.drag.replace(None);
        (self.ended)();
    }
}

struct Fetch {
    fetched: Mutex<Option<Option<Vec<PathBuf>>>>,
    arrived: Condvar,
    cancelled: AtomicBool,
}

impl Fetch {
    fn start(token: u64, items: &[(String, bool)]) -> Option<Arc<Self>> {
        // The guest names the items; none may reach outside the folder.
        if (items.iter())
            .any(|(name, _)| matches!(name.as_str(), "" | "." | "..") || name.contains('/'))
        {
            return None;
        }
        let dragged = glib::user_cache_dir().join(ID).join("Dragged");
        let _ = fs::remove_dir_all(&dragged);
        let folder = dragged.join(format!("{token:016x}"));
        fs::create_dir_all(&folder).ok()?;
        let fetch = Arc::new(Self {
            fetched: Mutex::default(),
            arrived: Condvar::new(),
            cancelled: AtomicBool::new(false),
        });
        let names: Vec<String> = items.iter().map(|(name, _)| name.clone()).collect();
        let this = Arc::clone(&fetch);
        thread::spawn(move || {
            let going = |_, _| !this.cancelled.load(Ordering::Relaxed);
            let fetched: io::Result<Vec<PathBuf>> = (names.iter().enumerate())
                .map(|(index, name)| {
                    let path = folder.join(name);
                    desktop::write_guest_item(token, index, &path, &going).map(|()| path)
                })
                .collect();
            if fetched.is_err() {
                let _ = fs::remove_dir_all(&folder);
            }
            *this.fetched.lock().unwrap_or_else(PoisonError::into_inner) = Some(fetched.ok());
            this.arrived.notify_all();
        });
        Some(fetch)
    }

    fn wait(&self) -> Option<Vec<PathBuf>> {
        let fetched = self.fetched.lock().unwrap_or_else(PoisonError::into_inner);
        let fetched = self
            .arrived
            .wait_while(fetched, |fetched| fetched.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        fetched.clone().flatten()
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

glib::wrapper! {
    pub struct Promise(ObjectSubclass<imp::Promise>) @extends gdk::ContentProvider;
}

impl Promise {
    fn new(fetch: Arc<Fetch>) -> Self {
        let promise: Self = glib::Object::new();
        promise.imp().fetch.replace(Some(fetch));
        promise
    }
}

mod imp {
    use super::*;
    use std::{future::Future, pin::Pin};

    const URIS: &str = "text/uri-list";

    #[derive(Default)]
    pub struct Promise {
        pub(super) fetch: RefCell<Option<Arc<Fetch>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Promise {
        const NAME: &'static str = "ThufurDragPromise";
        type Type = super::Promise;
        type ParentType = gdk::ContentProvider;
    }

    impl ObjectImpl for Promise {}

    impl ContentProviderImpl for Promise {
        fn formats(&self) -> gdk::ContentFormats {
            gdk::ContentFormatsBuilder::new()
                .add_mime_type(URIS)
                .build()
        }

        fn write_mime_type_future(
            &self,
            mime_type: &str,
            stream: &gio::OutputStream,
            priority: glib::Priority,
        ) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>> + 'static>> {
            let (fetch, offered) = (self.fetch.borrow().clone(), mime_type == URIS);
            let stream = stream.clone();
            Box::pin(async move {
                let failed = || {
                    glib::Error::new(gio::IOErrorEnum::Failed, "The guest's files didn't arrive.")
                };
                let fetch = fetch.filter(|_| offered).ok_or_else(failed)?;
                let paths = gio::spawn_blocking(move || fetch.wait()).await;
                let paths = paths.ok().flatten().ok_or_else(failed)?;
                let mut list = String::new();
                for path in paths {
                    let uri = glib::filename_to_uri(&path, None)?;
                    list.push_str(&uri);
                    list.push_str("\r\n");
                }
                let (_, _, error) = (stream.write_all_future(list.into_bytes(), priority).await)
                    .map_err(|(_, error)| error)?;
                error.map_or(Ok(()), Err)
            })
        }
    }
}
