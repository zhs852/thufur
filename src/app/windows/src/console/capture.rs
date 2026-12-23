//! The keyboard ahead of Windows and its shell, whose own shortcuts then
//! reach the guest: all but Ctrl+Alt+Del and Win+L, which Windows keeps.
use crate::keys;
use std::{cell::RefCell, collections::HashSet, ptr::null, rc::Rc};
use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
        CallNextHookEx, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_UP,
        SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    },
};

/// Hears a key, whether it went down and whether Ctrl and Alt are held, and
/// says whether it took it.
type Handler = dyn Fn(u8, bool, bool) -> bool;

struct Taken {
    handler: Box<Handler>,
    /// The keys down that Windows did not hear of.
    held: RefCell<HashSet<u8>>,
}

thread_local! {
    static TAKEN: RefCell<Option<Rc<Taken>>> = const { RefCell::new(None) };
}

impl Taken {
    /// Whether the key stays from Windows, which hears of a release only
    /// where it heard of the press.
    fn key(&self, usage: u8, down: bool) -> bool {
        if !down {
            let held = self.held.borrow_mut().remove(&usage);
            return held && {
                (self.handler)(usage, false, false);
                true
            };
        }
        let holds = |keys: [u8; 2]| keys.iter().any(|key| self.held.borrow().contains(key));
        let repeats = holds([usage; 2]);
        let taken = repeats || (self.handler)(usage, true, holds(keys::CTRL) && holds(keys::ALT));
        if taken {
            self.held.borrow_mut().insert(usage);
        }
        taken
    }
}

/// Takes the keyboard for this thread's active window until dropped.
pub struct Capture(HHOOK);

impl Capture {
    pub fn new(handler: impl Fn(u8, bool, bool) -> bool + 'static) -> Option<Self> {
        // SAFETY: The procedure is this module's, and Windows calls it on
        // this thread.
        let hook = unsafe {
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(procedure), GetModuleHandleW(null()), 0)
        };
        (!hook.is_null()).then(|| {
            TAKEN.set(Some(Rc::new(Taken {
                handler: Box::new(handler),
                held: RefCell::default(),
            })));
            Self(hook)
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: The hook is this thread's own.
        unsafe { UnhookWindowsHookEx(self.0) };
        if let Some(taken) = TAKEN.take() {
            for usage in taken.held.take() {
                (taken.handler)(usage, false, false);
            }
        }
    }
}

unsafe extern "system" fn procedure(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: Windows passes a live structure with this code.
        let key = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let extended = key.flags & LLKHF_EXTENDED != 0;
        let usage = keys::usage(key.scanCode & 0xff, extended, key.vkCode);
        let taken = TAKEN.with_borrow(Clone::clone);
        if let (Some(taken), Some(usage)) = (taken, usage)
            && taken.key(usage, key.flags & LLKHF_UP == 0)
        {
            return 1;
        }
    }
    // SAFETY: The arguments are the hook's own.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}
