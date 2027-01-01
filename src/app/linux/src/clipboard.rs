//! Bridges GDK's main-thread clipboard to sessions; guest representations are
//! fetched lazily on host paste.
use crate::i18n::gettext;
use gtk::{gdk, gio, glib, prelude::*, subclass::prelude::*};
use std::{
    cell::{Cell, RefCell},
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicI64, Ordering},
        mpsc,
    },
    time::Duration,
};
use thufur_manager::desktop::{self, HostClipboard};

/// How long a session waits for the main thread, which a paste on the host
/// may be holding on the guest.
const WAIT: Duration = Duration::from_secs(12);

pub fn supply() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let shared = Arc::new(Shared::default());
    let clipboard = display.clipboard();
    shared.follow(&clipboard);
    clipboard.connect_changed({
        let shared = Arc::clone(&shared);
        move |clipboard| {
            // The app's own offers count themselves when they are made.
            if !clipboard.is_local() {
                shared.follow(clipboard);
            }
        }
    });
    desktop::supply_clipboard(Box::new(Host(shared)));
}

#[derive(Default)]
struct Shared {
    count: AtomicI64,
    types: Mutex<Vec<String>>,
}

impl Shared {
    fn follow(&self, clipboard: &gdk::Clipboard) {
        let types = clipboard.formats().mime_types();
        self.changed(types.iter().map(ToString::to_string).collect());
    }

    fn changed(&self, types: Vec<String>) -> i64 {
        *self.types.lock().unwrap_or_else(PoisonError::into_inner) = types;
        self.count.fetch_add(1, Ordering::SeqCst) + 1
    }
}

struct Host(Arc<Shared>);

impl HostClipboard for Host {
    fn change_count(&self) -> i64 {
        self.0.count.load(Ordering::SeqCst)
    }

    fn types(&self) -> Vec<String> {
        self.0
            .types
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn read(&self, kind: &str, limit: usize) -> Option<Vec<u8>> {
        let kind = kind.to_owned();
        on_main(move |sent| {
            glib::spawn_future_local(async move { sent(read(&kind, limit).await) });
        })
        .flatten()
    }

    fn offer(&self, token: u64, kinds: &[&str]) -> i64 {
        let kinds: Vec<String> = kinds.iter().map(|&kind| kind.to_owned()).collect();
        let shared = Arc::clone(&self.0);
        on_main(move |sent| {
            let Some(display) = gdk::Display::default() else {
                return sent(shared.count.load(Ordering::SeqCst));
            };
            let offer = Offer::new(token, &kinds);
            let _ = display.clipboard().set_content(Some(&offer));
            sent(shared.changed(kinds));
        })
        .unwrap_or_else(|| self.change_count())
    }
}

fn on_main<R: Send + 'static>(work: impl FnOnce(Box<dyn FnOnce(R)>) + Send + 'static) -> Option<R> {
    let (sender, receiver) = mpsc::sync_channel(1);
    glib::MainContext::default().invoke(move || {
        work(Box::new(move |result| {
            let _ = sender.send(result);
        }));
    });
    receiver.recv_timeout(WAIT).ok()
}

async fn read(kind: &str, limit: usize) -> Option<Vec<u8>> {
    let clipboard = gdk::Display::default()?.clipboard();
    let (stream, _) = clipboard
        .read_future(&[kind], glib::Priority::DEFAULT)
        .await
        .ok()?;
    let mut bytes = Vec::new();
    loop {
        let chunk = stream
            .read_bytes_future(1 << 16, glib::Priority::DEFAULT)
            .await
            .ok()?;
        if chunk.is_empty() {
            return Some(bytes);
        }
        if bytes.len() + chunk.len() > limit {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
}

glib::wrapper! {
    pub struct Offer(ObjectSubclass<imp::Offer>) @extends gdk::ContentProvider;
}

impl Offer {
    fn new(token: u64, kinds: &[String]) -> Self {
        let offer: Self = glib::Object::new();
        offer.imp().token.set(token);
        offer.imp().kinds.replace(kinds.to_vec());
        offer
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Offer {
        pub(super) token: Cell<u64>,
        pub(super) kinds: RefCell<Vec<String>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Offer {
        const NAME: &'static str = "ThufurClipboardOffer";
        type Type = super::Offer;
        type ParentType = gdk::ContentProvider;
    }

    impl ObjectImpl for Offer {}

    impl ContentProviderImpl for Offer {
        fn formats(&self) -> gdk::ContentFormats {
            let builder = gdk::ContentFormatsBuilder::new();
            (self.kinds.borrow().iter())
                .fold(builder, |builder, kind| builder.add_mime_type(kind))
                .build()
        }

        fn write_mime_type_future(
            &self,
            mime_type: &str,
            stream: &gio::OutputStream,
            priority: glib::Priority,
        ) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>> + 'static>> {
            let (token, kind, stream) = (self.token.get(), mime_type.to_owned(), stream.clone());
            Box::pin(async move {
                let fetched = gio::spawn_blocking(move || desktop::provide(token, &kind)).await;
                let bytes = fetched.ok().flatten().ok_or_else(|| {
                    glib::Error::new(
                        gio::IOErrorEnum::NotFound,
                        gettext("The virtual machine no longer offers this clipboard content."),
                    )
                })?;
                let (_, _, error) =
                    (stream.write_all_future(bytes, priority).await).map_err(|(_, error)| error)?;
                error.map_or(Ok(()), Err)
            })
        }
    }
}
