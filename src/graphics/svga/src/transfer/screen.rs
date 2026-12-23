//! Screen presentation, readback and GMR framebuffer planning.
use super::{BYTE_BUDGET, Layout, Plan, RECTS, Rect};
use std::{ffi::CStr, mem::MaybeUninit};

pub fn readback_rects(w: &[u32], width: u32, height: u32) -> Result<(), &'static CStr> {
    if w.len() > RECTS * 4 || !w.len().is_multiple_of(4) {
        return Err(c"invalid PRESENT_READBACK rectangle list");
    }
    if w.as_chunks::<4>().0.iter().any(|r| {
        u64::from(r[0]) + u64::from(r[2]) > u64::from(width)
            || u64::from(r[1]) + u64::from(r[3]) > u64::from(height)
    }) {
        return Err(c"PRESENT_READBACK rectangle exceeds framebuffer");
    }
    Ok(())
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenPlan {
    pub crop: [u32; 4],
    pub origin: [i64; 2],
    pub width: u32,
    pub height: u32,
    pub count: u32,
    pub transfer: Plan,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GmrFramebuffer {
    pub gmr: u32,
    pub offset: u32,
    pub pitch: u32,
    pub format: u32,
}

impl GmrFramebuffer {
    pub fn unit(&self) -> Result<u32, &'static CStr> {
        let unit = match self.format {
            0x1820 => 4,
            0x1818 => 3,
            0x1010 | 0x0f10 => 2,
            _ => return Err(c"invalid GMR framebuffer format"),
        };
        if (self.gmr >= 64 && self.gmr != 0xffff_fffe) || self.pitch < unit {
            return Err(c"invalid GMR framebuffer region or pitch");
        }
        Ok(unit)
    }
}

#[repr(C)]
pub struct GmrBlit {
    pub guest_offset: u64,
    pub screen_offset: u64,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub guest_row_bytes: u32,
}

pub fn gmrfb_plan(
    w: &[u32; 7],
    fb: &GmrFramebuffer,
    layout: &Layout,
    readback: bool,
    translation: [i64; 2],
) -> Result<GmrBlit, &'static CStr> {
    let unit = fb.unit()?;
    if translation
        .iter()
        .any(|v| !(-4_294_967_295..=4_294_967_295).contains(v))
        || (readback && translation != [0, 0])
    {
        return Err(c"invalid GMR framebuffer coordinate translation");
    }
    if !(1..=crate::screen::DIMENSION).contains(&layout.framebuffer_width)
        || !(1..=crate::screen::DIMENSION).contains(&layout.framebuffer_height)
        || u64::from(layout.framebuffer_stride) < u64::from(layout.framebuffer_width) * 4
    {
        return Err(c"invalid GMR framebuffer screen layout");
    }
    let signed = |v: u32| i64::from(v as i32);
    let (left, top, right, bottom) = (
        signed(w[2]) + translation[0],
        signed(w[3]) + translation[1],
        signed(w[4]) + translation[0],
        signed(w[5]) + translation[1],
    );
    if left > right || top > bottom {
        return Err(c"inverted GMR framebuffer blit rectangle");
    }
    if readback
        && (left < 0
            || top < 0
            || right > i64::from(layout.framebuffer_width)
            || bottom > i64::from(layout.framebuffer_height))
    {
        return Err(c"GMR framebuffer readback rectangle exceeds screen");
    }
    let x = left.clamp(0, i64::from(layout.framebuffer_width));
    let y = top.clamp(0, i64::from(layout.framebuffer_height));
    let width = (right.min(i64::from(layout.framebuffer_width)) - x).max(0);
    let height = (bottom.min(i64::from(layout.framebuffer_height)) - y).max(0);
    let mut plan = GmrBlit {
        guest_offset: 0,
        screen_offset: y as u64 * u64::from(layout.framebuffer_stride) + x as u64 * 4,
        x: x as u32,
        y: y as u32,
        width: width as u32,
        height: height as u32,
        guest_row_bytes: width as u32 * unit,
    };
    if width == 0 || height == 0 {
        return Ok(plan);
    }
    let gx = signed(w[0]) + x - left;
    let gy = signed(w[1]) + y - top;
    if gx < 0 || gy < 0 || (gx + width) * i64::from(unit) > i64::from(fb.pitch) {
        return Err(c"GMR framebuffer blit exceeds origin or pitch");
    }
    plan.guest_offset = (gy as u64)
        .checked_mul(u64::from(fb.pitch))
        .and_then(|offset| offset.checked_add(u64::from(fb.offset)))
        .and_then(|offset| offset.checked_add(gx as u64 * u64::from(unit)))
        .ok_or(c"GMR framebuffer blit offset overflow")?;
    if plan
        .guest_offset
        .checked_add((height as u64 - 1) * u64::from(fb.pitch))
        .and_then(|end| end.checked_add(u64::from(plan.guest_row_bytes)))
        .is_none()
    {
        return Err(c"GMR framebuffer blit offset overflow");
    }
    Ok(plan)
}

fn sized(layout: &Layout) -> bool {
    [
        layout.image_width,
        layout.image_height,
        layout.framebuffer_width,
        layout.framebuffer_height,
    ]
    .iter()
    .all(|v| (1..=crate::screen::DIMENSION).contains(v))
        && u64::from(layout.framebuffer_stride) >= u64::from(layout.framebuffer_width) * 4
}

pub fn screen_plan(
    w: &[u32],
    layout: &Layout,
    translation: [i64; 2],
) -> Result<ScreenPlan, &'static CStr> {
    if !(12..=12 + RECTS * 4).contains(&w.len()) || !(w.len() - 12).is_multiple_of(4) {
        return Err(c"invalid screen blit rectangle list");
    }
    if translation
        .iter()
        .any(|v| !(-4_294_967_295..=4_294_967_295).contains(v))
    {
        return Err(c"invalid screen coordinate translation");
    }
    if !sized(layout) {
        return Err(c"invalid screen blit layout");
    }
    let signed = |v: u32| i64::from(v as i32);
    let (sx, sy, dx, dy) = (
        signed(w[3]),
        signed(w[4]),
        signed(w[8]) + translation[0],
        signed(w[9]) + translation[1],
    );
    let (sw, sh, dw, dh) = (
        signed(w[5]) - sx,
        signed(w[6]) - sy,
        signed(w[10]) - signed(w[8]),
        signed(w[11]) - signed(w[9]),
    );
    if sx < 0
        || sy < 0
        || sw <= 0
        || sh <= 0
        || sx + sw > i64::from(layout.image_width)
        || sy + sh > i64::from(layout.image_height)
        || dw <= 0
        || dh <= 0
    {
        return Err(c"screen blit dimensions exceed image or invert destination");
    }
    let mut result = ScreenPlan {
        crop: [sx as u32, sy as u32, sw as u32, sh as u32],
        origin: [dx, dy],
        width: dw as u32,
        height: dh as u32,
        count: 0,
        transfer: Plan {
            surface_slice: 0,
            peer_slice: 0,
            total: 0,
            surface_stride: 0,
            peer_stride: layout.framebuffer_stride,
            rects: [Rect::default(); RECTS],
        },
    };
    let full = [0, 0, dw, dh];
    let clips = w[12..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|r| [signed(r[0]), signed(r[1]), signed(r[2]), signed(r[3])]);
    for r in (w.len() == 12).then_some(full).into_iter().chain(clips) {
        if r[0] > r[2] || r[1] > r[3] {
            return Err(c"inverted screen blit clip rectangle");
        }
        let left = dx.max(0).max(dx + r[0]);
        let top = dy.max(0).max(dy + r[1]);
        let right = (dx + dw)
            .min(i64::from(layout.framebuffer_width))
            .min(dx + r[2]);
        let bottom = (dy + dh)
            .min(i64::from(layout.framebuffer_height))
            .min(dy + r[3]);
        if left >= right || top >= bottom {
            continue;
        }
        let row_bytes = (right - left) as u32 * 4;
        let rows = (bottom - top) as u32;
        let bytes = u64::from(row_bytes) * u64::from(rows);
        result.transfer.total += bytes;
        result.transfer.rects[result.count as usize] = Rect {
            depth: 1,
            surface_offset: 0,
            peer_offset: top as u64 * u64::from(layout.framebuffer_stride) + left as u64 * 4,
            row_bytes,
            rows,
        };
        result.count += 1;
    }
    Ok(result)
}

pub fn screen_blit(
    source: &[u8],
    output: &mut [MaybeUninit<u8>],
    layout: &Layout,
    plan: &ScreenPlan,
) -> Result<(), &'static CStr> {
    let [sx, sy, sw, sh] = plan.crop.map(u64::from);
    let stride = u64::from(layout.framebuffer_stride);
    if !sized(layout)
        || sw == 0
        || sh == 0
        || sx + sw > u64::from(layout.image_width)
        || sy + sh > u64::from(layout.image_height)
        || (source.len() as u64)
            < u64::from(layout.image_width) * u64::from(layout.image_height) * 4
        || (output.len() as u64) < stride * u64::from(layout.framebuffer_height)
        || plan.width == 0
        || plan.height == 0
        || plan.count as usize > RECTS
        || plan.transfer.surface_stride != 0
        || plan.transfer.peer_stride != layout.framebuffer_stride
        || plan.origin.iter().any(|v| {
            !(i64::from(i32::MIN) - i64::from(u32::MAX)..=i64::from(i32::MAX) + i64::from(u32::MAX))
                .contains(v)
        })
    {
        return Err(c"invalid screen blit sampling layout");
    }
    let rects = &plan.transfer.rects[..plan.count as usize];
    let mut top = u64::from(layout.framebuffer_height);
    let mut bottom = 0;
    let mut total = 0;
    for r in rects {
        let x = r.peer_offset % stride;
        let y = r.peer_offset / stride;
        if r.surface_offset != 0
            || !x.is_multiple_of(4)
            || r.row_bytes == 0
            || !r.row_bytes.is_multiple_of(4)
            || r.rows == 0
            || x + u64::from(r.row_bytes) > u64::from(layout.framebuffer_width) * 4
            || y + u64::from(r.rows) > u64::from(layout.framebuffer_height)
            || ((x / 4) as i64) < plan.origin[0]
            || (y as i64) < plan.origin[1]
            || ((x + u64::from(r.row_bytes)) / 4) as i64 > plan.origin[0] + i64::from(plan.width)
            || (y + u64::from(r.rows)) as i64 > plan.origin[1] + i64::from(plan.height)
        {
            return Err(c"invalid screen blit sampling rectangle");
        }
        total += u64::from(r.row_bytes) * u64::from(r.rows);
        top = top.min(y);
        bottom = bottom.max(y + u64::from(r.rows));
    }
    if total != plan.transfer.total {
        return Err(c"invalid screen blit sampling byte count");
    }
    for y in top..bottom {
        let mut intervals = [(0usize, 0usize); RECTS];
        let mut count = 0;
        for r in rects {
            let start = r.peer_offset / stride;
            if (start..start + u64::from(r.rows)).contains(&y) {
                let left = (r.peer_offset % stride) as usize;
                intervals[count] = (left, left + r.row_bytes as usize);
                count += 1;
            }
        }
        intervals[..count].sort_unstable();
        let mut i = 0;
        while i < count {
            let (left, mut right) = intervals[i];
            i += 1;
            while i < count && intervals[i].0 <= right {
                right = right.max(intervals[i].1);
                i += 1;
            }
            let row = y as usize * stride as usize;
            for (x, pixel) in output[row + left..row + right]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .enumerate()
            {
                pixel.copy_from_slice(
                    &crate::pixels::sample_region(
                        source,
                        layout.image_width as usize,
                        plan.crop.map(|v| v as usize),
                        [
                            (left as i64 / 4 + x as i64 - plan.origin[0]) as u32,
                            (y as i64 - plan.origin[1]) as u32,
                            plan.width,
                            plan.height,
                        ],
                        true,
                        false,
                    )
                    .map(MaybeUninit::new),
                );
            }
        }
    }
    Ok(())
}

pub fn present_plan(
    boxes: &[u32],
    layout: &Layout,
    translation: [i64; 2],
) -> Result<ScreenPlan, &'static CStr> {
    let source_stride = if layout.pitch == 0 {
        layout.image_width.saturating_mul(4)
    } else {
        layout.pitch
    };
    if boxes.is_empty()
        || boxes.len() > RECTS * 6
        || !boxes.len().is_multiple_of(6)
        || !sized(layout)
        || u64::from(source_stride) < u64::from(layout.image_width) * 4
        || translation
            .iter()
            .any(|v| !(-4_294_967_295..=4_294_967_295).contains(v))
    {
        return Err(c"invalid screen PRESENT layout or rectangle list");
    }
    let mut result = ScreenPlan {
        crop: [0; 4],
        origin: [0; 2],
        width: 0,
        height: 0,
        count: 0,
        transfer: Plan {
            surface_slice: 0,
            peer_slice: 0,
            total: 0,
            surface_stride: source_stride,
            peer_stride: layout.framebuffer_stride,
            rects: [Rect::default(); RECTS],
        },
    };
    let mut budget = 0;
    for b in boxes.as_chunks::<6>().0 {
        let (w, h, sx, sy) = (
            u64::from(b[2]),
            u64::from(b[3]),
            u64::from(b[4]),
            u64::from(b[5]),
        );
        if w == 0
            || h == 0
            || sx + w > u64::from(u32::MAX)
            || sy + h > u64::from(u32::MAX)
            || u64::from(b[0]) + w > u64::from(u32::MAX)
            || u64::from(b[1]) + h > u64::from(u32::MAX)
        {
            return Err(c"invalid screen PRESENT rectangle extent");
        }
        let w = w.min(u64::from(layout.image_width).saturating_sub(sx));
        let h = h.min(u64::from(layout.image_height).saturating_sub(sy));
        if w * h * 4 > BYTE_BUDGET - budget {
            return Err(c"screen PRESENT byte budget exceeded");
        }
        budget += w * h * 4;
        let left = i64::from(b[0]) + translation[0];
        let top = i64::from(b[1]) + translation[1];
        let x = left.clamp(0, i64::from(layout.framebuffer_width));
        let y = top.clamp(0, i64::from(layout.framebuffer_height));
        let width = (left + w as i64).min(i64::from(layout.framebuffer_width)) - x;
        let height = (top + h as i64).min(i64::from(layout.framebuffer_height)) - y;
        if width <= 0 || height <= 0 {
            continue;
        }
        result.transfer.rects[result.count as usize] = Rect {
            depth: 1,
            surface_offset: (sy + (y - top) as u64) * u64::from(result.transfer.surface_stride)
                + (sx + (x - left) as u64) * 4,
            peer_offset: y as u64 * u64::from(result.transfer.peer_stride) + x as u64 * 4,
            row_bytes: width as u32 * 4,
            rows: height as u32,
        };
        result.transfer.total += width as u64 * height as u64 * 4;
        result.count += 1;
    }
    Ok(result)
}
