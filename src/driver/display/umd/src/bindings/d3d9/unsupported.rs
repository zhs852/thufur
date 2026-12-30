//! Unsupported D3D9 DDIs must fail rather than be left null. LockAsync,
//! UnlockAsync and Rename stay null so the runtime locks synchronously while
//! Lock renames on discard.
use super::super::raw::*;

extern "system" fn accept0(_: HANDLE) -> HRESULT {
    THUFUR_OK
}

extern "system" fn accept1<A>(_: HANDLE, _: A) -> HRESULT {
    THUFUR_OK
}

extern "system" fn accept2<A, B>(_: HANDLE, _: A, _: B) -> HRESULT {
    THUFUR_OK
}

extern "system" fn fail1<A>(_: HANDLE, _: A) -> HRESULT {
    THUFUR_NOTIMPL
}

extern "system" fn fail2<A, B>(_: HANDLE, _: A, _: B) -> HRESULT {
    THUFUR_NOTIMPL
}

extern "system" fn fail3<A, B, C>(_: HANDLE, _: A, _: B, _: C) -> HRESULT {
    THUFUR_NOTIMPL
}

extern "system" fn fail9<A, B, C, D, E, F, G, H, I>(
    _: HANDLE,
    _: A,
    _: B,
    _: C,
    _: D,
    _: E,
    _: F,
    _: G,
    _: H,
    _: I,
) -> HRESULT {
    THUFUR_NOTIMPL
}

unsafe extern "system" fn counter_info(_: HANDLE, output: *mut D3DDDIARG_COUNTER_INFO) {
    if !output.is_null() {
        // SAFETY: The runtime passes one writable counter-info structure.
        unsafe { output.write_bytes(0, 1) };
    }
}

pub(super) fn fill(f: &mut D3DDDI_DEVICEFUNCS) {
    f.pfnUpdateWInfo.get_or_insert(accept1);
    f.pfnDrawRectPatch.get_or_insert(fail3);
    f.pfnDrawTriPatch.get_or_insert(fail3);
    f.pfnVolBlt.get_or_insert(fail1);
    f.pfnBufBlt.get_or_insert(fail1);
    f.pfnStateSet.get_or_insert(fail1);
    f.pfnSetPriority.get_or_insert(accept1);
    f.pfnUpdatePalette.get_or_insert(fail2);
    f.pfnSetPalette.get_or_insert(fail1);
    f.pfnMultiplyTransform.get_or_insert(fail1);
    f.pfnSetConvolutionKernelMono.get_or_insert(fail1);
    f.pfnComposeRects.get_or_insert(fail1);
    f.pfnCreateDecodeDevice.get_or_insert(fail1);
    f.pfnDestroyDecodeDevice.get_or_insert(fail1);
    f.pfnSetDecodeRenderTarget.get_or_insert(fail1);
    f.pfnDecodeBeginFrame.get_or_insert(fail1);
    f.pfnDecodeEndFrame.get_or_insert(fail1);
    f.pfnDecodeExecute.get_or_insert(fail1);
    f.pfnDecodeExtensionExecute.get_or_insert(fail1);
    f.pfnCreateVideoProcessDevice.get_or_insert(fail1);
    f.pfnDestroyVideoProcessDevice.get_or_insert(fail1);
    f.pfnVideoProcessBeginFrame.get_or_insert(fail1);
    f.pfnVideoProcessEndFrame.get_or_insert(fail1);
    f.pfnSetVideoProcessRenderTarget.get_or_insert(fail1);
    f.pfnVideoProcessBlt.get_or_insert(fail1);
    f.pfnCreateExtensionDevice.get_or_insert(fail1);
    f.pfnDestroyExtensionDevice.get_or_insert(fail1);
    f.pfnExtensionExecute.get_or_insert(fail1);
    f.pfnCreateOverlay.get_or_insert(fail1);
    f.pfnUpdateOverlay.get_or_insert(fail1);
    f.pfnFlipOverlay.get_or_insert(fail1);
    f.pfnGetOverlayColorControls.get_or_insert(fail1);
    f.pfnSetOverlayColorControls.get_or_insert(fail1);
    f.pfnDestroyOverlay.get_or_insert(fail1);
    f.pfnGetCaptureAllocationHandle.get_or_insert(fail1);
    f.pfnCaptureToSysMem.get_or_insert(fail1);
    f.pfnCreateVideoProcessor.get_or_insert(fail1);
    f.pfnSetVideoProcessBltState.get_or_insert(fail1);
    f.pfnGetVideoProcessBltStatePrivate.get_or_insert(fail1);
    f.pfnSetVideoProcessStreamState.get_or_insert(fail1);
    f.pfnGetVideoProcessStreamStatePrivate.get_or_insert(fail1);
    f.pfnVideoProcessBltHD.get_or_insert(fail1);
    f.pfnDestroyVideoProcessor.get_or_insert(fail1);
    f.pfnCreateAuthenticatedChannel.get_or_insert(fail1);
    f.pfnAuthenticatedChannelKeyExchange.get_or_insert(fail1);
    f.pfnQueryAuthenticatedChannel.get_or_insert(fail1);
    f.pfnConfigureAuthenticatedChannel.get_or_insert(fail1);
    f.pfnDestroyAuthenticatedChannel.get_or_insert(fail1);
    f.pfnCreateCryptoSession.get_or_insert(fail1);
    f.pfnCryptoSessionKeyExchange.get_or_insert(fail1);
    f.pfnDestroyCryptoSession.get_or_insert(fail1);
    f.pfnEncryptionBlt.get_or_insert(fail1);
    f.pfnGetPitch.get_or_insert(fail1);
    f.pfnStartSessionKeyRefresh.get_or_insert(fail1);
    f.pfnFinishSessionKeyRefresh.get_or_insert(fail1);
    f.pfnGetEncryptionBltKey.get_or_insert(fail1);
    f.pfnDecryptionBlt.get_or_insert(fail1);
    f.pfnResolveSharedResource.get_or_insert(fail1);
    f.pfnVolBlt1.get_or_insert(fail1);
    f.pfnTexBlt1.get_or_insert(fail1);
    f.pfnDiscard.get_or_insert(fail1);
    f.pfnOfferResources.get_or_insert(fail1);
    f.pfnReclaimResources.get_or_insert(fail1);
    f.pfnCheckDirectFlipSupport.get_or_insert(fail1);
    f.pfnCheckMultiPlaneOverlaySupport.get_or_insert(fail1);
    f.pfnPresentMultiPlaneOverlay.get_or_insert(fail1);
    f.pfnCheckCounterInfo.get_or_insert(counter_info);
    f.pfnCheckCounter.get_or_insert(fail9);
    f.pfnUpdateSubresourceUP.get_or_insert(fail1);
    f.pfnPresent1.get_or_insert(fail1);
    f.pfnCheckPresentDurationSupport.get_or_insert(fail1);
    f.pfnSetMarker.get_or_insert(accept0);
    f.pfnSetMarkerMode.get_or_insert(accept2);
}
