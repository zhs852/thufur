#![cfg(windows)]

use std::ffi::c_void;
use windows::{
    ApplicationModel::Background::{
        IBackgroundTask, IBackgroundTask_Impl, IBackgroundTaskInstance,
    },
    Win32::Foundation::{E_POINTER, S_OK},
    Win32::System::WinRT::{IActivationFactory, IActivationFactory_Impl},
    core::{HRESULT, IInspectable, Interface, Ref, Result, implement},
};

#[implement(IBackgroundTask)]
struct Task;

impl IBackgroundTask_Impl for Task_Impl {
    // Completion alone wakes the signed-in listener.
    fn Run(&self, _: Ref<IBackgroundTaskInstance>) -> Result<()> {
        Ok(())
    }
}

#[implement(IActivationFactory)]
struct Factory;

impl IActivationFactory_Impl for Factory_Impl {
    fn ActivateInstance(&self) -> Result<IInspectable> {
        let task: IBackgroundTask = Task.into();
        task.cast()
    }
}

// SAFETY: This DLL is the sole provider of its WinRT activation entry point.
#[unsafe(no_mangle)]
unsafe extern "system" fn DllGetActivationFactory(
    _: *const c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let factory: IActivationFactory = Factory.into();
    // SAFETY: WinRT provides the out pointer and takes the factory reference.
    unsafe { *out = factory.into_raw() };
    S_OK
}
