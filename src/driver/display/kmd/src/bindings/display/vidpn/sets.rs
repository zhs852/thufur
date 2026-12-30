use super::*;

macro_rules! mode_set {
    ($name:ident, $handle:ty, $interface:ty, $mode:ty, $acquire:ident, $release:ident, $create:ident, $assign:ident, [$($field:ident),+]) => {
        pub(super) struct $name<'a> {
            parent: &'a VidPn<'a>,
            handle: $handle,
            interface: &'a $interface,
            transferred: bool,
        }
        impl<'a> $name<'a> {
            pub fn acquire(parent: &'a VidPn<'a>, id: u32) -> Result<Self, NTSTATUS> {
                // SAFETY: The DDI retains the parent and its mode interfaces.
                unsafe {
                    parent.interface.$release.ok_or(THUFUR_INVALID)?;
                    let mut handle = ptr::null_mut();
                    let mut interface = ptr::null();
                    checked(parent.interface.$acquire.ok_or(THUFUR_INVALID)?(
                        parent.handle,
                        id,
                        &mut handle,
                        &mut interface,
                    ))?;
                    Ok(Self {
                        parent,
                        handle,
                        interface: interface.as_ref().ok_or(THUFUR_UNSUCCESSFUL)?,
                        transferred: false,
                    })
                }
            }
            pub fn create(parent: &'a VidPn<'a>, id: u32) -> Result<Self, NTSTATUS> {
                // SAFETY: The new set is returned to its parent on every path.
                unsafe {
                    parent.interface.$release.ok_or(THUFUR_INVALID)?;
                    let mut handle = ptr::null_mut();
                    let mut interface = ptr::null();
                    checked(parent.interface.$create.ok_or(THUFUR_INVALID)?(
                        parent.handle,
                        id,
                        &mut handle,
                        &mut interface,
                    ))?;
                    Ok(Self {
                        parent,
                        handle,
                        interface: interface.as_ref().ok_or(THUFUR_UNSUCCESSFUL)?,
                        transferred: false,
                    })
                }
            }
            pub fn pinned(&self) -> Result<Option<$mode>, NTSTATUS> {
                // SAFETY: Copy the acquired plain mode before releasing it.
                unsafe {
                    let mut mode = ptr::null();
                    let status = self
                        .interface
                        .pfnAcquirePinnedModeInfo
                        .ok_or(THUFUR_INVALID)?(self.handle, &mut mode);
                    if status == THUFUR_MODE_UNPINNED {
                        return Ok(None);
                    }
                    checked(status)?;
                    let Some(mode) = mode.as_ref() else {
                        return Ok(None);
                    };
                    let copied = *mode;
                    checked(self.interface.pfnReleaseModeInfo.ok_or(THUFUR_INVALID)?(
                        self.handle,
                        mode,
                    ))?;
                    Ok(Some(copied))
                }
            }
            pub fn each(
                &self,
                mut visit: impl FnMut(&$mode) -> Result<(), NTSTATUS>,
            ) -> Result<(), NTSTATUS> {
                // SAFETY: The bounded OS set stays borrowed. Next is acquired
                // before releasing its predecessor; callback errors release too.
                unsafe {
                    let mut count = 0;
                    checked(self.interface.pfnGetNumModes.ok_or(THUFUR_INVALID)?(
                        self.handle,
                        &mut count,
                    ))?;
                    if count == 0 {
                        return Ok(());
                    }
                    let mut mode = ptr::null();
                    checked(self
                        .interface
                        .pfnAcquireFirstModeInfo
                        .ok_or(THUFUR_INVALID)?(
                        self.handle, &mut mode
                    ))?;
                    for i in 0..count {
                        let current = mode.as_ref().ok_or(THUFUR_UNSUCCESSFUL)?;
                        let result = visit(current);
                        let mut next = ptr::null();
                        let next_status = if result.is_ok() && i + 1 < count {
                            self.interface
                                .pfnAcquireNextModeInfo
                                .ok_or(THUFUR_INVALID)?(
                                self.handle, current, &mut next
                            )
                        } else {
                            THUFUR_SUCCESS
                        };
                        checked(self.interface.pfnReleaseModeInfo.ok_or(THUFUR_INVALID)?(
                            self.handle,
                            current,
                        ))?;
                        result?;
                        checked(next_status)?;
                        mode = next;
                    }
                    Ok(())
                }
            }
            pub fn add(&self, value: $mode) -> Result<(), NTSTATUS> {
                // SAFETY: Create owns the entry until Add succeeds. Write only
                // known fields: newer Windows uses old target-mode tail padding
                // for MinimumVSyncFreq, which must retain its OS sentinel.
                unsafe {
                    let create = self.interface.pfnCreateNewModeInfo.ok_or(THUFUR_INVALID)?;
                    let add = self.interface.pfnAddMode.ok_or(THUFUR_INVALID)?;
                    let release = self.interface.pfnReleaseModeInfo.ok_or(THUFUR_INVALID)?;
                    let mut mode = ptr::null_mut();
                    checked(create(self.handle, &mut mode))?;
                    let mode = mode.as_mut().ok_or(THUFUR_UNSUCCESSFUL)?;
                    $(mode.$field = value.$field;)+
                    let status = add(self.handle, mode);
                    if status < 0 {
                        checked(release(self.handle, mode))?;
                        if status != THUFUR_MODE_EXISTS {
                            return Err(status);
                        }
                    }
                    Ok(())
                }
            }
            pub fn assign(mut self, id: u32) -> Result<(), NTSTATUS> {
                // SAFETY: On success the parent takes the new set's ownership.
                unsafe {
                    checked(self.parent.interface.$assign.ok_or(THUFUR_INVALID)?(
                        self.parent.handle,
                        id,
                        self.handle,
                    ))?;
                }
                self.transferred = true;
                Ok(())
            }
        }
        impl Drop for $name<'_> {
            fn drop(&mut self) {
                if !self.transferred {
                    // SAFETY: This exact set remains borrowed or locally owned.
                    let status = unsafe {
                        self.parent.interface.$release.unwrap()(self.parent.handle, self.handle)
                    };
                    if status < 0 {
                        super::super::super::record("VidPnReleaseStatus", status as u32);
                    }
                }
            }
        }
    };
}

mode_set!(
    SourceSet,
    D3DKMDT_HVIDPNSOURCEMODESET,
    DXGK_VIDPNSOURCEMODESET_INTERFACE,
    D3DKMDT_VIDPN_SOURCE_MODE,
    pfnAcquireSourceModeSet,
    pfnReleaseSourceModeSet,
    pfnCreateNewSourceModeSet,
    pfnAssignSourceModeSet,
    [Type, Format]
);
mode_set!(
    TargetSet,
    D3DKMDT_HVIDPNTARGETMODESET,
    DXGK_VIDPNTARGETMODESET_INTERFACE,
    D3DKMDT_VIDPN_TARGET_MODE,
    pfnAcquireTargetModeSet,
    pfnReleaseTargetModeSet,
    pfnCreateNewTargetModeSet,
    pfnAssignTargetModeSet,
    [VideoSignalInfo, Preference]
);
