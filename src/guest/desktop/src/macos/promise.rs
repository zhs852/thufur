use block2::DynBlock;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, Message, define_class, msg_send, rc::Retained,
    runtime::ProtocolObject,
};
use objc2_app_kit::{
    NSDraggingItem, NSDraggingSource, NSEvent, NSFilePromiseProvider,
    NSFilePromiseProviderDelegate, NSView, NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSCocoaErrorDomain, NSError, NSObject, NSObjectProtocol, NSOperationQueue, NSPoint,
    NSProgress, NSProgressFileOperationKindCopying, NSProgressKindFile, NSRect, NSSize, NSString,
    NSURL,
};
use objc2_uniform_type_identifiers::{UTType, UTTypeData, UTTypeFolder};
use std::{ffi::c_void, path::Path};

/// Cocoa's errors for a cancelled and a failed write.
const CANCELLED: isize = 3072;
const FAILED: isize = 512;

struct Promise {
    token: u64,
    index: usize,
    name: String,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "ThufurFilePromise"]
    #[ivars = Promise]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl NSFilePromiseProviderDelegate for Delegate {
        #[unsafe(method_id(filePromiseProvider:fileNameForType:))]
        fn file_name(
            &self,
            _provider: &NSFilePromiseProvider,
            _kind: &NSString,
        ) -> Retained<NSString> {
            NSString::from_str(&self.ivars().name)
        }

        #[unsafe(method(filePromiseProvider:writePromiseToURL:completionHandler:))]
        fn write(
            &self,
            _provider: &NSFilePromiseProvider,
            url: &NSURL,
            completion: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            // SAFETY: A progress without parent or user info.
            let progress =
                unsafe { NSProgress::initWithParent_userInfo(NSProgress::alloc(), None, None) };
            // SAFETY: The constants are AppKit's own.
            unsafe {
                progress.setKind(Some(NSProgressKindFile));
                progress.setFileOperationKind(Some(NSProgressFileOperationKindCopying));
            }
            progress.setFileURL(Some(url));
            progress.setCancellable(true);
            progress.setTotalUnitCount(-1);
            progress.publish();
            let report = |done: u64, total: u64| {
                progress.setTotalUnitCount(total as i64);
                progress.setCompletedUnitCount(done as i64);
                progress.isCancelled()
            };
            let Promise { token, index, .. } = *self.ivars();
            let kept = url.to_file_path().is_some_and(|path| {
                super::contained(false, || {
                    crate::write_guest_item(token, index, &path, &report).is_ok()
                })
            });
            progress.unpublish();
            let error = (!kept).then(|| {
                let code = if progress.isCancelled() {
                    CANCELLED
                } else {
                    FAILED
                };
                // SAFETY: Foundation's own domain.
                NSError::new(code, unsafe { NSCocoaErrorDomain })
            });
            let error = error.as_ref().map_or(std::ptr::null_mut(), |error| {
                Retained::as_ptr(error).cast_mut()
            });
            completion.call((error,));
        }

        /// Writes run off the main thread, which the destination waits on.
        #[unsafe(method_id(operationQueueForFilePromiseProvider:))]
        fn queue(&self, _provider: &NSFilePromiseProvider) -> Retained<NSOperationQueue> {
            NSOperationQueue::new()
        }
    }
);

impl Delegate {
    fn new(promise: Promise) -> Retained<Self> {
        let this = Self::alloc().set_ivars(promise);
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// Starts dragging the guest drag behind `token` out of `view`, an `NSView`,
/// for `event`, the `NSEvent` of the mouse drag, with `source` as its
/// `NSDraggingSource`. Returns whether a drag began.
///
/// # Safety
/// `view`, `event` and `source` are live objects of those kinds, and the
/// call is on the main thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_desktop_drag_out(
    view: *mut c_void,
    event: *mut c_void,
    source: *mut c_void,
    token: u64,
) -> bool {
    let Some(items) = super::contained(None, || crate::guest_items(token)) else {
        return false;
    };
    // SAFETY: As the caller promises.
    let (view, event, source) = unsafe {
        (
            &*view.cast::<NSView>(),
            &*event.cast::<NSEvent>(),
            &*source.cast::<ProtocolObject<dyn NSDraggingSource>>(),
        )
    };
    // SAFETY: As the caller promises.
    let _main = unsafe { MainThreadMarker::new_unchecked() };
    let at = view.convertPoint_fromView(event.locationInWindow(), None);
    let workspace = NSWorkspace::sharedWorkspace();
    let mut dragged = Vec::new();
    for (index, (name, folder)) in items.into_iter().enumerate() {
        let extension = Path::new(&name).extension().and_then(|e| e.to_str());
        let by_extension = extension.and_then(|extension| {
            UTType::typeWithFilenameExtension(&NSString::from_str(extension))
        });
        // SAFETY: UniformTypeIdentifiers' own constants.
        let (folder_type, data_type) = unsafe { (UTTypeFolder, UTTypeData) };
        let kind: Retained<UTType> = match folder {
            true => folder_type.retain(),
            false => by_extension.unwrap_or_else(|| data_type.retain()),
        };
        let delegate = Delegate::new(Promise { token, index, name });
        let provider = NSFilePromiseProvider::initWithFileType_delegate(
            NSFilePromiseProvider::alloc(),
            &kind.identifier(),
            ProtocolObject::from_ref(&*delegate),
        );
        // SAFETY: The provider holds its delegate weakly, so its user info
        // keeps it.
        unsafe { provider.setUserInfo(Some(&delegate)) };
        let item = NSDraggingItem::initWithPasteboardWriter(
            NSDraggingItem::alloc(),
            ProtocolObject::from_ref(&*provider),
        );
        let offset = 8.0 * index as f64;
        let frame = NSRect::new(
            NSPoint::new(at.x - 24.0 + offset, at.y - 24.0 - offset),
            NSSize::new(48.0, 48.0),
        );
        let icon = workspace.iconForContentType(&kind);
        // SAFETY: An image is a dragging item's contents.
        unsafe { item.setDraggingFrame_contents(frame, Some(&icon)) };
        dragged.push(item);
    }
    if dragged.is_empty() {
        return false;
    }
    let items = NSArray::from_retained_slice(&dragged);
    let session = view.beginDraggingSessionWithItems_event_source(&items, event, source);
    session.setAnimatesToStartingPositionsOnCancelOrFail(true);
    true
}
