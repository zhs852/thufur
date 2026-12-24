//! The Cocoa window: one `NSWindow` whose layer shows the primary head's
//! IOSurface, reporting keys by Apple key code, the pointer in tablet
//! coordinates, wheel detents and close requests, with the guest's pointer
//! as the Mac's over it. It has no menu, so every key reaches the guest.
use super::{Frames, Input};
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::ProtocolObject,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSCursor, NSEvent,
    NSEventMask, NSEventModifierFlags, NSEventType, NSImage, NSResponder, NSScreen, NSTrackingArea,
    NSTrackingAreaOptions, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_core_foundation::{CFData, CGFloat};
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGDisplayCopyDisplayMode,
    CGDisplayMode, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_foundation::{
    NSNotification, NSNumber, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
    ns_string,
};
use objc2_io_surface::IOSurfaceRef;
use objc2_quartz_core::{CATransaction, kCAGravityResizeAspect};
use std::{
    cell::{Cell, RefCell},
    ptr::{self, NonNull},
    sync::Arc,
};
use thufur_vmm::host::display::{PointerImage, Shown};

/// A trackpad's points for one detent, about what a guest's program scrolls
/// for it.
const POINTS: CGFloat = 80.0;

/// The device-dependent modifier bit of each modifier's Apple key code.
fn modifier(code: u16) -> NSEventModifierFlags {
    NSEventModifierFlags(match code {
        55 => 0x8,    // left command
        54 => 0x10,   // right command
        56 => 0x2,    // left shift
        60 => 0x4,    // right shift
        58 => 0x20,   // left option
        61 => 0x40,   // right option
        59 => 0x1,    // left control
        62 => 0x2000, // right control
        57 => return NSEventModifierFlags::CapsLock,
        _ => 0,
    })
}

struct View {
    input: Arc<Input>,
    buttons: Cell<u8>,
    /// The shown surface's size, which the layer fits into the view.
    picture: Cell<Option<(CGFloat, CGFloat)>>,
    /// The guest's pointer, which the Mac's shows over the view.
    look: RefCell<Look>,
    cursor: RefCell<Option<(Option<CGFloat>, Retained<NSCursor>)>>,
    applied: RefCell<Option<Retained<NSCursor>>>,
}

enum Look {
    /// The Mac's arrow, until the guest defines a pointer.
    Arrow,
    /// Nothing, while the guest hides its pointer.
    Hidden,
    Image(GuestPointer),
}

/// A copy of the guest's pointer image, as [`PointerImage`].
struct GuestPointer {
    pixels: Vec<u32>,
    width: u32,
    height: u32,
    hot: (u32, u32),
}

impl GuestPointer {
    /// The Mac cursor showing the image at `scale` points per pixel.
    fn cursor(&self, scale: CGFloat) -> Option<Retained<NSCursor>> {
        let (width, height) = (self.width as usize, self.height as usize);
        let bytes: Vec<u8> = self
            .pixels
            .iter()
            .flat_map(|pixel| pixel.to_le_bytes())
            .collect();
        let provider = CGDataProvider::with_cf_data(Some(&CFData::from_bytes(&bytes)))?;
        let space = CGColorSpace::new_device_rgb()?;
        // SAFETY: The provider holds width × height premultiplied BGRA
        // pixels in rows of width words; there is no decode array.
        let image = unsafe {
            CGImage::new(
                width,
                height,
                8,
                32,
                width * 4,
                Some(&space),
                CGBitmapInfo(
                    CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::PremultipliedFirst.0,
                ),
                Some(&provider),
                ptr::null(),
                false,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        }?;
        let size = NSSize::new(width as CGFloat * scale, height as CGFloat * scale);
        let image = NSImage::initWithCGImage_size(NSImage::alloc(), &image, size);
        let hot = NSPoint::new(
            CGFloat::from(self.hot.0) * scale,
            CGFloat::from(self.hot.1) * scale,
        );
        Some(NSCursor::initWithImage_hotSpot(
            NSCursor::alloc(),
            &image,
            hot,
        ))
    }
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ThufurWindowView"]
    #[ivars = View]
    struct ThufurView;

    impl ThufurView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(wantsUpdateLayer))]
        fn wants_update_layer(&self) -> bool {
            true
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if !event.isARepeat() {
                self.ivars().input.key(event.keyCode(), true);
            }
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            self.ivars().input.key(event.keyCode(), false);
        }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            let mask = modifier(event.keyCode());
            if !mask.is_empty() {
                let down = event.modifierFlags().intersects(mask);
                self.ivars().input.key(event.keyCode(), down);
            }
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.apply_cursor(false);
            self.pointer(event);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.pointer(event);
        }

        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            self.pointer(event);
        }

        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            self.pointer(event);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.press(event, 1, true);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.press(event, 1, false);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.press(event, 2, true);
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.press(event, 2, false);
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            self.press(event, 4, true);
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            self.press(event, 4, false);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let (right, up) = (-event.scrollingDeltaX(), event.scrollingDeltaY());
            // A swipe is never quite straight, and the guest would drift.
            let vertical = up.abs() >= right.abs();
            let delta = if vertical { up } else { right };
            if delta == 0.0 {
                return;
            }
            let turn = if event.hasPreciseScrollingDeltas() {
                delta / POINTS
            } else {
                // The delta is accelerated, down to a tenth for a slow notch,
                // while the guest expects its own mouse's notches.
                delta.signum()
            };
            let (up, right) = if vertical { (turn, 0.0) } else { (0.0, turn) };
            self.ivars().input.scroll(up, right);
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            for area in self.trackingAreas() {
                self.removeTrackingArea(&area);
            }
            // SAFETY: The view owns the area and is the owner it names.
            let area = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    self.bounds(),
                    NSTrackingAreaOptions::MouseMoved
                        | NSTrackingAreaOptions::ActiveInKeyWindow
                        | NSTrackingAreaOptions::InVisibleRect
                        | NSTrackingAreaOptions::CursorUpdate,
                    Some(self),
                    None,
                )
            };
            self.addTrackingArea(&area);
            // SAFETY: NSView's implementation, which takes no arguments.
            let () = unsafe { msg_send![super(self), updateTrackingAreas] };
        }

        #[unsafe(method(cursorUpdate:))]
        fn cursor_update(&self, _event: &NSEvent) {
            self.apply_cursor(true);
            NSCursor::setHiddenUntilMouseMoves(false);
        }
    }
);

impl ThufurView {
    fn new(frame: NSRect, input: Arc<Input>, main: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(main).set_ivars(View {
            input,
            buttons: Cell::new(0),
            picture: Cell::new(None),
            look: RefCell::new(Look::Arrow),
            cursor: RefCell::new(None),
            applied: RefCell::new(None),
        });
        // SAFETY: NSView's designated initializer.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    /// Sends the pointer's position in 0...32767 on each axis, top-left
    /// first.
    fn pointer(&self, event: &NSEvent) {
        let at = self.convertPoint_fromView(event.locationInWindow(), None);
        let (NSRect { origin, size }, _) = self.fitted();
        if size.width <= 0.0 || size.height <= 0.0 {
            return;
        }
        let x = (at.x - origin.x) / size.width;
        let y = (origin.y + size.height - at.y) / size.height;
        let inside = (0.0..1.0).contains(&x) && (0.0..1.0).contains(&y);
        if event.r#type() == NSEventType::MouseMoved && !inside {
            return;
        }
        let axis = |value: CGFloat| (value.clamp(0.0, 1.0) * 32767.0) as u16;
        let View { input, buttons, .. } = self.ivars();
        input.pointer(axis(x), axis(y), buttons.get());
    }

    /// Where the layer shows the picture, fitted and centered in the view
    /// with any black bars beside it, and its points per guest pixel; the
    /// whole view without a picture.
    fn fitted(&self) -> (NSRect, Option<CGFloat>) {
        let bounds = self.bounds();
        let Some((width, height)) = self.ivars().picture.get() else {
            return (bounds, None);
        };
        let scale = (bounds.size.width / width).min(bounds.size.height / height);
        let size = NSSize::new(width * scale, height * scale);
        let origin = NSPoint::new(
            bounds.origin.x + (bounds.size.width - size.width) / 2.0,
            bounds.origin.y + (bounds.size.height - size.height) / 2.0,
        );
        (NSRect::new(origin, size), Some(scale))
    }

    fn cursor(&self) -> Retained<NSCursor> {
        let scale = self.fitted().1;
        let mut made = self.ivars().cursor.borrow_mut();
        if let Some((at, cursor)) = &*made
            && *at == scale
        {
            return cursor.clone();
        }
        let cursor = match &*self.ivars().look.borrow() {
            Look::Arrow => None,
            Look::Hidden => Some(NSCursor::initWithImage_hotSpot(
                NSCursor::alloc(),
                &NSImage::initWithSize(NSImage::alloc(), NSSize::new(1.0, 1.0)),
                NSPoint::ZERO,
            )),
            Look::Image(image) => scale.and_then(|scale| image.cursor(scale)),
        }
        .unwrap_or_else(NSCursor::arrowCursor);
        *made = Some((scale, cursor.clone()));
        cursor
    }

    fn apply_cursor(&self, again: bool) {
        let cursor = self.cursor();
        let mut applied = self.ivars().applied.borrow_mut();
        if again
            || !applied
                .as_ref()
                .is_some_and(|set| ptr::eq(&**set, &*cursor))
        {
            cursor.set();
            *applied = Some(cursor);
        }
    }

    /// Takes the guest's pointer, and shows it at once while the Mac's is
    /// over the view.
    fn take_pointer(&self, look: Look) {
        *self.ivars().look.borrow_mut() = look;
        self.ivars().cursor.take();
        let Some(window) = self.window() else {
            return;
        };
        let at = self.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
        let NSRect { origin, size } = self.bounds();
        let over = (origin.x..origin.x + size.width).contains(&at.x)
            && (origin.y..origin.y + size.height).contains(&at.y);
        if window.isKeyWindow() && over {
            self.apply_cursor(false);
        }
    }

    fn press(&self, event: &NSEvent, bit: u8, down: bool) {
        let buttons = &self.ivars().buttons;
        buttons.set(if down {
            buttons.get() | bit
        } else {
            buttons.get() & !bit
        });
        self.pointer(event);
    }

    /// Shows `surface`, or black for none.
    fn show(&self, surface: Option<&IOSurfaceRef>) {
        let size =
            |surface: &IOSurfaceRef| (surface.width() as CGFloat, surface.height() as CGFloat);
        self.ivars().picture.set(surface.map(size));
        let Some(layer) = self.layer() else {
            return;
        };
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        // SAFETY: A layer's contents may be an IOSurface.
        unsafe { layer.setContents(surface.map(AsRef::as_ref)) };
        CATransaction::commit();
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ThufurWindowDelegate"]
    #[ivars = Arc<Input>]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl NSWindowDelegate for Delegate {
        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &NSNotification) {
            self.ivars().focus(true);
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            self.ivars().focus(false);
        }

        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _window: &NSWindow) -> bool {
            self.ivars().close();
            false
        }
    }
);

impl Delegate {
    fn new(input: Arc<Input>, main: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(main).set_ivars(input);
        // SAFETY: NSObject's initializer.
        unsafe { msg_send![super(this), init] }
    }
}

thread_local! {
    /// The main thread's window view while the window runs.
    static VIEW: RefCell<Option<Retained<ThufurView>>> = const { RefCell::new(None) };
}

pub fn open() -> Result<MainThreadMarker, String> {
    MainThreadMarker::new().ok_or_else(|| "the window needs the main thread".into())
}

pub fn run(
    main: MainThreadMarker,
    title: &str,
    width: u32,
    height: u32,
    input: Arc<Input>,
) -> Result<(), String> {
    autoreleasepool(|_| {
        let application = NSApplication::sharedApplication(main);
        application.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        let delegate = Delegate::new(Arc::clone(&input), main);
        let scale = NSScreen::mainScreen(main)
            .map(|screen| screen.backingScaleFactor())
            .filter(|&scale| scale > 0.0)
            .unwrap_or(1.0);
        let content = NSRect::new(
            NSPoint::ZERO,
            NSSize::new(f64::from(width) / scale, f64::from(height) / scale),
        );
        // SAFETY: A new window with a content rectangle and supported style.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(main),
                content,
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable
                    | NSWindowStyleMask::Resizable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        window.setTitle(&NSString::from_str(title));
        window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        // SAFETY: The window is owned by `Retained`, not released on close.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setAcceptsMouseMovedEvents(true);
        let view = ThufurView::new(window.contentLayoutRect(), input, main);
        view.setWantsLayer(true);
        if let Some(layer) = view.layer() {
            layer.setBackgroundColor(Some(&NSColor::blackColor().CGColor()));
            // SAFETY: A constant QuartzCore defines.
            layer.setContentsGravity(unsafe { kCAGravityResizeAspect });
        }
        window.setContentView(Some(&view));
        window.makeFirstResponder(Some(&view));
        // AppKit consumes Command-key releases before they reach the view.
        let releases = {
            let (window, view) = (window.clone(), view.clone());
            RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
                // SAFETY: AppKit passes a live event.
                let event_ref = unsafe { event.as_ref() };
                let target: &NSResponder = &view;
                let ours = window
                    .firstResponder()
                    .is_some_and(|responder| ptr::eq(&*responder, target));
                if event_ref
                    .modifierFlags()
                    .contains(NSEventModifierFlags::Command)
                    && window.isKeyWindow()
                    && ours
                {
                    view.ivars().input.key(event_ref.keyCode(), false);
                    return ptr::null_mut();
                }
                event.as_ptr()
            })
        };
        // SAFETY: The handler returns the event it was given or null.
        let monitor = unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyUp, &releases)
        };
        window.center();
        window.makeKeyAndOrderFront(None);
        application.activate();
        VIEW.set(Some(view));
        application.run();
        VIEW.take();
        if let Some(monitor) = monitor {
            // SAFETY: The monitor that addLocalMonitor returned.
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
    });
    Ok(())
}

pub(super) fn redraw(frames: Arc<Frames>) {
    DispatchQueue::main().exec_async(move || {
        let picture = frames.take();
        VIEW.with_borrow(|view| {
            if let Some(view) = view {
                view.show(picture.as_ref().map(Shown::surface));
            }
        });
    });
}

/// Shows the guest's pointer as the Mac's over the picture, or none while
/// the guest hides it, from any thread.
pub fn pointer(image: Option<&PointerImage>) {
    let look = image.map_or(Look::Hidden, |image| {
        Look::Image(GuestPointer {
            pixels: image.pixels.to_vec(),
            width: image.width,
            height: image.height,
            hot: image.hot,
        })
    });
    DispatchQueue::main().exec_async(move || {
        VIEW.with_borrow(|view| {
            if let Some(view) = view {
                view.take_pointer(look);
            }
        });
    });
}

/// The main screen's refresh in millihertz, as the app reports a display's:
/// its mode's nominal rate, or its fastest for a variable one.
pub fn refresh() -> u32 {
    const DEFAULT: u32 = 60_000;
    let Some(main) = MainThreadMarker::new() else {
        return DEFAULT;
    };
    autoreleasepool(|_| {
        let Some(screen) = NSScreen::mainScreen(main) else {
            return DEFAULT;
        };
        let display = screen
            .deviceDescription()
            .objectForKey(ns_string!("NSScreenNumber"))
            .and_then(|number| number.downcast::<NSNumber>().ok())
            .map(|number| number.unsignedIntValue());
        let mode = display.and_then(|display| CGDisplayCopyDisplayMode(display));
        let mut hz = CGDisplayMode::refresh_rate(mode.as_deref());
        if hz <= 0.0 {
            hz = screen.maximumFramesPerSecond() as f64;
        }
        if hz > 0.0 {
            (hz * 1000.0).round() as u32
        } else {
            DEFAULT
        }
    })
}

/// Ends [`run`] from any thread.
pub fn stop() {
    DispatchQueue::main().exec_async(|| {
        let main = MainThreadMarker::new().expect("the main queue runs on the main thread");
        let application = NSApplication::sharedApplication(main);
        application.stop(None);
        // A wake-up event, so the run loop sees the stop.
        let wake = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::ApplicationDefined,
            NSPoint::ZERO,
            NSEventModifierFlags::empty(),
            0.0,
            0,
            None,
            0,
            0,
            0,
        );
        if let Some(wake) = wake {
            application.postEvent_atStart(&wake, true);
        }
    });
}
