use super::*;

fn add_source(set: &SourceSet<'_>, mode: Mode) -> Result<(), NTSTATUS> {
    for format in [
        _D3DDDIFORMAT_D3DDDIFMT_A8R8G8B8,
        _D3DDDIFORMAT_D3DDDIFMT_X8R8G8B8,
        _D3DDDIFORMAT_D3DDDIFMT_A8B8G8R8,
    ] {
        // SAFETY: The plain WDK mode is initialized before selecting Graphics.
        let mut value: D3DKMDT_VIDPN_SOURCE_MODE = unsafe { zeroed() };
        value.Type = _D3DKMDT_VIDPN_SOURCE_MODE_TYPE_D3DKMDT_RMT_GRAPHICS;
        // SAFETY: The type above selects this union member for the OS.
        let graphics = unsafe { &mut value.Format.Graphics };
        graphics.PrimSurfSize = D3DKMDT_2DREGION {
            cx: mode.width,
            cy: mode.height,
        };
        graphics.VisibleRegionSize = graphics.PrimSurfSize;
        graphics.Stride = (mode.width * 4).div_ceil(256) * 256;
        graphics.PixelFormat = format;
        graphics.ColorBasis = _D3DKMDT_COLOR_BASIS_D3DKMDT_CB_SRGB;
        graphics.PixelValueAccessMode = _D3DKMDT_PIXEL_VALUE_ACCESS_MODE_D3DKMDT_PVAM_DIRECT;
        set.add(value)?;
    }
    Ok(())
}

fn add_target(set: &TargetSet<'_>, mode: Mode, preferred: Mode) -> Result<(), NTSTATUS> {
    // SAFETY: The OS mode contains only plain integer/union storage.
    let mut value: D3DKMDT_VIDPN_TARGET_MODE = unsafe { zeroed() };
    value.VideoSignalInfo = super::super::monitor::signal(mode)?;
    value.Preference = if mode == preferred {
        _D3DKMDT_MODE_PREFERENCE_D3DKMDT_MP_PREFERRED
    } else {
        _D3DKMDT_MODE_PREFERENCE_D3DKMDT_MP_NOTPREFERRED
    };
    set.add(value)
}

pub(in crate::bindings) unsafe extern "C" fn enumerate(
    adapter: HANDLE,
    args: *const DXGKARG_ENUMVIDPNCOFUNCMODALITY,
) -> NTSTATUS {
    // SAFETY: The OS retains the constraining VidPN, all pivot identifiers and
    // its callbacks through this PASSIVE call. Owned sets transfer on success.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = args.as_ref().ok_or(THUFUR_INVALID)?;
            let runtime = runtime(adapter)?;
            let vidpn = VidPn::open(runtime, args.hConstrainingVidPn)?;
            vidpn.paths(
                runtime.display_port().sources(),
                |path, topology, handle| {
                    if !path_supported(path, false) {
                        return Err(THUFUR_TOPOLOGY);
                    }
                    let source = SourceSet::acquire(&vidpn, path.VidPnSourceId)?;
                    let target = TargetSet::acquire(&vidpn, path.VidPnTargetId)?;
                    let source_pin = source.pinned()?.as_ref().map(source_mode).transpose()?;
                    let target_pin = target.pinned()?.as_ref().map(target_mode).transpose()?;
                    if let (Some((width, height, _)), Some(mode)) = (source_pin, target_pin)
                        && (width != mode.width || height != mode.height)
                    {
                        return Err(THUFUR_TOPOLOGY);
                    }
                    let preferred = runtime
                        .display_port()
                        .preferred(path.VidPnTargetId)?
                        .unwrap_or(Mode {
                            width: 800,
                            height: 600,
                            refresh: 60000,
                        });
                    let source_pivot = args.EnumPivotType
                        == _D3DKMDT_ENUMCOFUNCMODALITY_PIVOT_TYPE_D3DKMDT_EPT_VIDPNSOURCE
                        && args.EnumPivot.VidPnSourceId == path.VidPnSourceId;
                    let target_pivot = args.EnumPivotType
                        == _D3DKMDT_ENUMCOFUNCMODALITY_PIVOT_TYPE_D3DKMDT_EPT_VIDPNTARGET
                        && args.EnumPivot.VidPnTargetId == path.VidPnTargetId;
                    let new_source = if source_pin.is_none() && !source_pivot {
                        Some(SourceSet::create(&vidpn, path.VidPnSourceId)?)
                    } else {
                        None
                    };
                    let new_target = if target_pin.is_none() && !target_pivot {
                        Some(TargetSet::create(&vidpn, path.VidPnTargetId)?)
                    } else {
                        None
                    };
                    let add = |mode: Mode| -> Result<(), NTSTATUS> {
                        if let Some(set) = &new_source {
                            add_source(set, mode)?;
                        }
                        if let Some(set) = &new_target {
                            add_target(set, mode, preferred)?;
                        }
                        Ok(())
                    };
                    if let Some(mode) = target_pin {
                        add(mode)?;
                    } else if let Some((width, height, _)) = source_pin {
                        add(Mode {
                            width,
                            height,
                            refresh: preferred.refresh,
                        })?;
                    } else if source_pivot {
                        source.each(|source| {
                            let (width, height, _) = source_mode(source)?;
                            add(Mode {
                                width,
                                height,
                                refresh: preferred.refresh,
                            })
                        })?;
                    } else if target_pivot {
                        target.each(|target| add(target_mode(target)?))?;
                    } else {
                        for mode in super::super::monitor::modes(preferred) {
                            add(mode)?;
                        }
                    }
                    drop(source);
                    drop(target);
                    if let Some(set) = new_source {
                        set.assign(path.VidPnSourceId)?;
                    }
                    if let Some(set) = new_target {
                        set.assign(path.VidPnTargetId)?;
                    }
                    let pivot_path = args.EnumPivot.VidPnSourceId == path.VidPnSourceId
                        && args.EnumPivot.VidPnTargetId == path.VidPnTargetId;
                    let mut support = *path;
                    let mut changed = false;
                    if path.ContentTransformation.Scaling
                        == _D3DKMDT_VIDPN_PRESENT_PATH_SCALING_D3DKMDT_VPPS_UNPINNED
                        && !(pivot_path
                            && args.EnumPivotType
                                == _D3DKMDT_ENUMCOFUNCMODALITY_PIVOT_TYPE_D3DKMDT_EPT_SCALING)
                    {
                        support.ContentTransformation.ScalingSupport = zeroed();
                        support.ContentTransformation.ScalingSupport.set_Identity(1);
                        changed = true;
                    }
                    if path.ContentTransformation.Rotation
                        == _D3DKMDT_VIDPN_PRESENT_PATH_ROTATION_D3DKMDT_VPPR_UNPINNED
                        && !(pivot_path
                            && args.EnumPivotType
                                == _D3DKMDT_ENUMCOFUNCMODALITY_PIVOT_TYPE_D3DKMDT_EPT_ROTATION)
                    {
                        support.ContentTransformation.RotationSupport = zeroed();
                        support
                            .ContentTransformation
                            .RotationSupport
                            .set_Identity(1);
                        support.ContentTransformation.RotationSupport.set_Offset0(1);
                        changed = true;
                    }
                    if changed {
                        checked(topology.pfnUpdatePathSupportInfo.ok_or(THUFUR_INVALID)?(
                            handle, &support,
                        ))?;
                    }
                    Ok(())
                },
            )
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}
