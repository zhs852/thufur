//! Reading `changeCount` and item types avoids macOS's paste alert. `NSPasteboard` is not
//! thread-safe, so one lock serializes all sessions' accesses.
use objc2::{
    AnyThread, DefinedClass, define_class, msg_send, rc::Retained, rc::autoreleasepool,
    runtime::ProtocolObject,
};
use objc2_app_kit::{
    NSPasteboard, NSPasteboardItem, NSPasteboardItemDataProvider, NSPasteboardType,
};
use objc2_foundation::{NSArray, NSData, NSObject, NSObjectProtocol, NSString};
use std::{
    cell::Cell,
    sync::{Mutex, PoisonError},
};

pub(crate) const TYPES: [(&str, &str); 4] = [
    ("text/plain;charset=utf-8", "public.utf8-plain-text"),
    ("text/html", "public.html"),
    ("text/rtf", "public.rtf"),
    ("image/png", "public.png"),
];

fn general<R>(f: impl FnOnce(&NSPasteboard) -> R) -> R {
    static LOCK: Mutex<()> = Mutex::new(());
    let _held = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    struct Holding;
    impl Drop for Holding {
        fn drop(&mut self) {
            HOLDING.set(false);
        }
    }
    HOLDING.set(true);
    let _holding = Holding;
    autoreleasepool(|_| f(&NSPasteboard::generalPasteboard()))
}

thread_local! {
    /// Whether this thread is inside [`general`], where a read of a guest's
    /// offer calls its provider.
    static HOLDING: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn change_count() -> i64 {
    general(|pasteboard| pasteboard.changeCount() as i64)
}

pub(crate) fn types() -> Vec<String> {
    general(|pasteboard| {
        let items = pasteboard.pasteboardItems();
        let Some(item) = items.and_then(|items| items.firstObject()) else {
            return Vec::new();
        };
        item.types().iter().map(|kind| kind.to_string()).collect()
    })
}

pub(crate) fn read(kind: &str) -> Option<Vec<u8>> {
    general(|pasteboard| {
        let data = pasteboard.dataForType(&NSString::from_str(kind))?;
        Some(data.to_vec())
    })
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "ThufurPasteboardProvider"]
    #[ivars = u64]
    struct Provider;

    unsafe impl NSObjectProtocol for Provider {}

    unsafe impl NSPasteboardItemDataProvider for Provider {
        #[unsafe(method(pasteboard:item:provideDataForType:))]
        fn provide(
            &self,
            _pasteboard: Option<&NSPasteboard>,
            item: &NSPasteboardItem,
            kind: &NSPasteboardType,
        ) {
            // A read here of a guest's offer goes to its session instead; one
            // that raced a new offer gets nothing rather than wait on the
            // guest holding every session's pasteboard.
            if HOLDING.get() {
                return;
            }
            let token = *self.ivars();
            if let Some(bytes) = super::contained(None, || crate::provide(token, &kind.to_string()))
            {
                item.setData_forType(&NSData::with_bytes(&bytes), kind);
            }
        }
    }
);

impl Provider {
    fn new(token: u64) -> Retained<Self> {
        let this = Self::alloc().set_ivars(token);
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

pub(crate) fn offer(token: u64, kinds: &[&str]) -> i64 {
    general(|pasteboard| {
        let provider = Provider::new(token);
        let names: Vec<Retained<NSString>> =
            kinds.iter().map(|kind| NSString::from_str(kind)).collect();
        let item = NSPasteboardItem::new();
        // The item keeps its provider.
        item.setDataProvider_forTypes(
            ProtocolObject::from_ref(&*provider),
            &NSArray::from_retained_slice(&names),
        );
        pasteboard.clearContents();
        let items = [ProtocolObject::from_retained(item)];
        pasteboard.writeObjects(&NSArray::from_retained_slice(&items));
        pasteboard.changeCount() as i64
    })
}
