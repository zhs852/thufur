//! Parts of the Windows App SDK that windows-reactor 0.101 leaves out,
//! called through their interfaces' tables.
use std::{ffi::c_void, ptr::null_mut};
use windows::{
    Win32::{
        Foundation::{E_POINTER, S_OK},
        System::WinRT::RoGetActivationFactory,
    },
    core::{
        GUID, HRESULT, HSTRING, IInspectable, IUnknown, IUnknown_Vtbl, Interface, Result,
        implement, interface,
    },
};
use windows_sys::Win32::UI::WindowsAndMessaging::HCURSOR;

/// Where an interface's own methods start, after IInspectable's.
const OWN: usize = 6;

unsafe fn query(object: &IInspectable, id: u128) -> Result<IInspectable> {
    let mut found = null_mut();
    // SAFETY: Every interface here derives from IInspectable.
    unsafe {
        object.query(&GUID::from_u128(id), &mut found).ok()?;
        Ok(IInspectable::from_raw(found))
    }
}

unsafe fn statics(class: &str, id: u128) -> Result<IInspectable> {
    // SAFETY: As the caller names it.
    unsafe { query(&RoGetActivationFactory(&HSTRING::from(class))?, id) }
}

/// The method at `place` among the object's interface's own, which has the
/// function type `F`.
unsafe fn method<F: Copy>(object: &IInspectable, place: usize) -> F {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    // SAFETY: As the caller names it.
    unsafe { *(*object.as_raw().cast::<*const F>()).add(OWN + place) }
}

/// The object that the property getter at `place` answers.
unsafe fn get(object: &IInspectable, place: usize) -> Result<IInspectable> {
    type Get = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
    let mut found = null_mut();
    // SAFETY: As the caller names it; the object is this call's.
    unsafe {
        method::<Get>(object, place)(object.as_raw(), &mut found).ok()?;
        if found.is_null() {
            return Err(E_POINTER.into());
        }
        Ok(IInspectable::from_raw(found))
    }
}

/// Fills the display with `window`, or ends that.
pub fn full_screen(window: usize, on: bool) -> Result<()> {
    type GetFromWindowId = unsafe extern "system" fn(*mut c_void, u64, *mut *mut c_void) -> HRESULT;
    type SetPresenterByKind = unsafe extern "system" fn(*mut c_void, i32) -> HRESULT;
    const FULL_SCREEN: i32 = 2;
    const OVERLAPPED: i32 = 3;
    // SAFETY: IAppWindowStatics and IAppWindow, whose methods have these
    // types at these places.
    unsafe {
        let statics = statics(
            "Microsoft.UI.Windowing.AppWindow",
            0x3c315c24_d540_5d72_b518_b226b83627cb,
        )?;
        let mut found = null_mut();
        let get = method::<GetFromWindowId>(&statics, 3);
        get(statics.as_raw(), window as u64, &mut found).ok()?;
        let window = query(
            &IInspectable::from_raw(found),
            0xcfa788b3_643b_5c5e_ad4e_321d48a82acd,
        )?;
        let set = method::<SetPresenterByKind>(&window, 20);
        set(window.as_raw(), if on { FULL_SCREEN } else { OVERLAPPED }).ok()
    }
}

/// A pointer's shape as WinUI takes it.
pub struct Shape(IInspectable);

impl Shape {
    pub fn new(cursor: HCURSOR) -> Result<Self> {
        type CreateFromHCursor =
            unsafe extern "system" fn(*mut c_void, HCURSOR, *mut *mut c_void) -> HRESULT;
        // SAFETY: IInputCursorStaticsInterop, whose one method has this type.
        unsafe {
            let statics = statics(
                "Microsoft.UI.Input.InputCursor",
                0xac6f5065_90c4_46ce_beb7_05e138e54117,
            )?;
            let mut shape = null_mut();
            let create = method::<CreateFromHCursor>(&statics, 0);
            create(statics.as_raw(), cursor, &mut shape).ok()?;
            Ok(Self(IInspectable::from_raw(shape)))
        }
    }
}

/// An element of WinUI's content.
pub struct Element(IInspectable);

impl Element {
    /// Whether this is a Border in `window`.
    pub fn is_border_of(&self, window: usize) -> bool {
        type GetId = unsafe extern "system" fn(*mut c_void, *mut u64) -> HRESULT;
        // SAFETY: IUIElement's XamlRoot, IXamlRoot2's
        // ContentIslandEnvironment and IContentIslandEnvironment's
        // AppWindowId.
        let id = || unsafe {
            let element = query(&self.0, 0xc3c01020_320c_5cf6_9d24_d396bbfa4d8b)?;
            let root = get(&element, 103)?;
            let environment = get(&query(&root, 0xbdee0f42_71cb_50c5_829b_4614d98c5794)?, 0)?;
            let mut id = 0;
            let read = method::<GetId>(&environment, 0)(environment.as_raw(), &mut id);
            read.map(|| id)
        };
        let class = self.0.GetRuntimeClassName();
        class.is_ok_and(|name| name == "Microsoft.UI.Xaml.Controls.Border")
            && id().is_ok_and(|id| id == window as u64)
    }

    /// Gives the pointer `shape` as the mouse moves over the element, or
    /// the usual one.
    pub fn set_cursor(&self, shape: Option<&Shape>) {
        type Put = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
        let shape = shape.map_or(null_mut(), |shape| shape.0.as_raw());
        // SAFETY: IUIElementProtected, whose second method has this type.
        unsafe {
            if let Ok(element) = query(&self.0, 0x8f69b9e9_1f00_5834_9bf1_a9257bed39f0) {
                let _ = method::<Put>(&element, 1)(element.as_raw(), shape);
            }
        }
    }
}

/// EventHandler<FocusManagerGotFocusEventArgs>.
#[interface("a1d02c1d-f665-502c-8d06-8f91021ccf98")]
unsafe trait GotFocus: IUnknown {
    fn invoke(&self, sender: *mut c_void, arguments: *mut c_void) -> HRESULT;
}

#[implement(GotFocus)]
struct Handler(Box<dyn Fn(Element)>);

impl GotFocus_Impl for Handler_Impl {
    unsafe fn invoke(&self, _: *mut c_void, arguments: *mut c_void) -> HRESULT {
        // SAFETY: IFocusManagerGotFocusEventArgs, whose first method gets
        // the element.
        let element = unsafe {
            IInspectable::from_raw_borrowed(&arguments).map(|arguments| get(arguments, 0))
        };
        if let Some(Ok(element)) = element {
            self.0(Element(element));
        }
        S_OK
    }
}

/// Hears of each element of this thread's windows that gets the focus.
pub struct FocusWatch {
    manager: IInspectable,
    token: i64,
}

impl FocusWatch {
    pub fn new(focused: impl Fn(Element) + 'static) -> Result<Self> {
        type Add = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut i64) -> HRESULT;
        let handler: GotFocus = Handler(Box::new(focused)).into();
        let mut token = 0;
        // SAFETY: IFocusManagerStatics, whose first method has this type.
        unsafe {
            let manager = statics(
                "Microsoft.UI.Xaml.Input.FocusManager",
                0xe73dce04_e23a_5fb3_96ab_7df04c51dff2,
            )?;
            let add = method::<Add>(&manager, 0);
            add(manager.as_raw(), handler.as_raw(), &mut token).ok()?;
            Ok(Self { manager, token })
        }
    }
}

impl Drop for FocusWatch {
    fn drop(&mut self) {
        type Remove = unsafe extern "system" fn(*mut c_void, i64) -> HRESULT;
        // SAFETY: IFocusManagerStatics, whose second method has this type.
        let _ = unsafe { method::<Remove>(&self.manager, 1)(self.manager.as_raw(), self.token) };
    }
}
