use super::super::raw::*;
use super::device::Device;

const EVENT: u32 = 8;
const END: u32 = 2;

struct Query {
    event: u64,
}

pub(super) unsafe extern "system" fn create(
    _device: HANDLE,
    args: *mut D3DDDIARG_CREATEQUERY,
) -> HRESULT {
    // SAFETY: The runtime owns the argument.
    unsafe {
        let Some(a) = args.as_mut() else {
            return THUFUR_INVALIDARG;
        };
        if a.QueryType as u32 != EVENT {
            return THUFUR_NOTAVAILABLE;
        }
        a.hQuery = Box::into_raw(Box::new(Query { event: 0 })).cast();
    }
    THUFUR_OK
}

pub(super) unsafe extern "system" fn destroy(_device: HANDLE, query: HANDLE) -> HRESULT {
    // SAFETY: The runtime destroys a query once.
    unsafe {
        if query.is_null() {
            return THUFUR_INVALIDARG;
        }
        drop(Box::from_raw(query.cast::<Query>()));
    }
    THUFUR_OK
}

pub(super) unsafe extern "system" fn issue(
    device: HANDLE,
    args: *const D3DDDIARG_ISSUEQUERY,
) -> HRESULT {
    // SAFETY: The runtime retains the device and query.
    unsafe {
        let result = (|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let query = a.hQuery.cast::<Query>().as_mut().ok_or(THUFUR_INVALIDARG)?;
            if a.Flags.__bindgen_anon_1.Value & END != 0 {
                query.event = d.execute(|kernel, execution| execution.event(kernel))?;
            }
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_OK)
    }
}

pub(super) unsafe extern "system" fn data(
    device: HANDLE,
    args: *const D3DDDIARG_GETQUERYDATA,
) -> HRESULT {
    // SAFETY: The runtime retains the device, query and output.
    unsafe {
        let result = (|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let query = a.hQuery.cast::<Query>().as_ref().ok_or(THUFUR_INVALIDARG)?;
            let event = query.event;
            if !d.execute(|kernel, execution| execution.event_ready(kernel, event, true))? {
                return Err(THUFUR_WAS_STILL_DRAWING);
            }
            if let Some(out) = a.pData.cast::<BOOL>().as_mut() {
                *out = 1;
            }
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_OK)
    }
}
