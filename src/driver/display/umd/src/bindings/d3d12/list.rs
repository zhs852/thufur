use super::super::{draw, format, raw::*};
use super::descriptors::{self, TargetView};
use super::device::{Target, UAV, device};
use super::pipeline::{Pipeline, QueryHeap, RootSignature, Signature, Views};
use super::resource::Resource;
use crate::protocol::clear::Rect;
use crate::protocol::dx12::ROOT_WORDS;
use crate::protocol::registers as ext;
use crate::protocol::svga3d::{
    SVGA_3D_CMD_DX_BEGIN_QUERY, SVGA_3D_CMD_DX_CLEAR_DEPTHSTENCIL_VIEW,
    SVGA_3D_CMD_DX_CLEAR_RENDERTARGET_VIEW, SVGA_3D_CMD_DX_CLEAR_UA_VIEW_FLOAT,
    SVGA_3D_CMD_DX_CLEAR_UA_VIEW_UINT, SVGA_3D_CMD_DX_DISPATCH,
    SVGA_3D_CMD_DX_DRAW_INDEXED_INSTANCED, SVGA_3D_CMD_DX_DRAW_INSTANCED, SVGA_3D_CMD_DX_END_QUERY,
    SVGA_3D_CMD_DX_SET_BLEND_STATE, SVGA_3D_CMD_DX_SET_DEPTHSTENCIL_STATE,
    SVGA_3D_CMD_DX_SET_INPUT_LAYOUT, SVGA_3D_CMD_DX_SET_RASTERIZER_STATE,
    SVGA_3D_CMD_DX_SET_RENDERTARGETS, SVGA_3D_CMD_DX_SET_SCISSORRECTS, SVGA_3D_CMD_DX_SET_SHADER,
    SVGA_3D_CMD_DX_SET_STREAMOUTPUT, SVGA_3D_CMD_DX_SET_TOPOLOGY, SVGA_3D_CMD_DX_SET_VIEWPORTS,
};
use core::{
    slice,
    sync::atomic::{AtomicPtr, Ordering},
};

mod copy;
pub(super) use copy::{copy_buffer, copy_resource, copy_texture, copy_tiles, resolve};

pub(super) struct List {
    pub commands: Vec<u32>,
    device: *const super::device::Device,
    heaps: [u64; 2],
    stream_runs: [[u64; 3]; 4],
    /// Where the last barrier ended in `commands`; none at first, since an
    /// earlier list of the same submission may have written what this one's
    /// first barrier guards.
    ordered_at: Option<usize>,
    roots: [*const RootSignature; 2],
    blend: u32,
    sample_mask: u32,
    factor: [f32; 4],
    depth: u32,
    stencil: u32,
    back_stencil: u32,
    back_masks: u32,
    bias: [f32; 3],
    strip_cut: u32,
    views: Views,
    view_mask: u32,
    view_words: Option<[u32; 3]>,
}

pub(super) static TABLE: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(core::ptr::null_mut());

const GRAPHICS: usize = 0;
const COMPUTE: usize = 1;

fn clipped(rects: &[D3D12DDI_RECT], width: u32, height: u32) -> impl Iterator<Item = Rect> {
    rects
        .iter()
        .filter_map(move |r| Rect::clipped([r.left, r.top, r.right, r.bottom], width, height))
}

impl List {
    fn header(&mut self, opcode: u32, words: usize) {
        self.commands.reserve(2 + words);
        self.commands.extend([opcode, words as u32 * 4]);
    }

    pub fn add(&mut self, opcode: u32, words: &[u32]) {
        self.header(opcode, words.len());
        self.commands.extend_from_slice(words);
    }

    fn clear_rects(
        &mut self,
        kind: u32,
        view: TargetView,
        values: [u32; 4],
        rects: &[D3D12DDI_RECT],
    ) {
        let mut rects = clipped(rects, view.width, view.height).peekable();
        // An empty rectangle list would clear the entire view.
        while rects.peek().is_some() {
            let size_at = self.commands.len() + 1;
            self.header(ext::CLEAR_VIEW, ext::CLEAR_HEADER_WORDS);
            self.commands.extend([kind, view.id]);
            self.commands.extend(values);
            let count_at = self.commands.len();
            self.commands.push(0);
            let mut count = 0;
            for rect in rects.by_ref().take(ext::CLEAR_RECTS) {
                self.commands.extend(rect.words());
                count += 1;
            }
            self.commands[size_at] += count * size_of::<[u32; 4]>() as u32;
            self.commands[count_at] = count;
        }
    }

    fn draw_views(&mut self, draw: impl Fn(&mut Self)) {
        let views = self.views;
        if views.count == 0 {
            self.send_view_words([0; 3]);
            draw(self);
            return;
        }
        for (view, [layer, viewport]) in (0..views.count).zip(views.locations) {
            if !views.masked || self.view_mask & 1 << view != 0 {
                self.send_view_words([view, layer, viewport]);
                draw(self);
            }
        }
    }

    fn send_view_words(&mut self, words: [u32; 3]) {
        if self.view_words != Some(words) {
            let [view, layer, viewport] = words;
            self.add(
                ext::D12_ROOT,
                &[GRAPHICS as u32, ROOT_WORDS as u32, view, layer, viewport],
            );
            self.view_words = Some(words);
        }
    }

    fn send_blend(&mut self) {
        let f = self.factor.map(f32::to_bits);
        self.add(
            SVGA_3D_CMD_DX_SET_BLEND_STATE,
            &[self.blend, f[0], f[1], f[2], f[3], self.sample_mask],
        );
    }

    fn send_depth(&mut self) {
        self.add(
            SVGA_3D_CMD_DX_SET_DEPTHSTENCIL_STATE,
            &[self.depth, self.stencil & 255],
        );
    }

    fn send_dynamic(&mut self) {
        // SAFETY: A list lives within its device.
        if !unsafe { (*self.device).vulkan } {
            return;
        }
        let [bias, clamp, slope] = self.bias.map(f32::to_bits);
        self.add(
            ext::D12_DYNAMIC,
            &[
                self.back_stencil & 255 | self.back_masks << 8,
                bias,
                clamp,
                slope,
                self.strip_cut,
            ],
        );
    }

    fn root_words(&mut self, which: usize, parameter: u32, offset: u32, words: &[u32]) {
        // SAFETY: The runtime sets a root signature, retained, before arguments.
        let Some(root) = (unsafe { self.roots[which].as_ref() }) else {
            return;
        };
        let word = root.parameters[parameter as usize].word + offset;
        self.header(ext::D12_ROOT, 2 + words.len());
        self.commands.extend([which as u32, word]);
        self.commands.extend_from_slice(words);
    }

    fn table(&mut self, which: usize, parameter: u32, base: D3D12DDI_GPU_DESCRIPTOR_HANDLE) {
        // SAFETY: The runtime sets a root signature, retained, before arguments.
        let Some(root) = (unsafe { self.roots[which].as_ref() }) else {
            return;
        };
        let p = root.parameters[parameter as usize];
        let heap = self.heaps[usize::from(p.samplers)];
        let index = (base.ptr.wrapping_sub(heap)
            / u64::from(crate::protocol::dx12::DESCRIPTOR_BYTES)) as u32;
        self.commands
            .extend([ext::D12_ROOT, 12, which as u32, p.word, index]);
    }
}

/// # Safety
///
/// `list` is a live list the runtime handed over, and nothing else borrows
/// it while the result lives.
pub(super) unsafe fn list<'a>(list: D3D12DDI_HCOMMANDLIST) -> &'a mut List {
    // SAFETY: As the caller promises.
    unsafe { &mut *list.pDrvPrivate.cast::<List>() }
}

impl List {
    fn order(&mut self) {
        if self.ordered_at != Some(self.commands.len()) {
            self.add(ext::D12_BARRIER, &[]);
            self.ordered_at = Some(self.commands.len());
        }
    }
}

fn split(va: u64) -> [u32; 2] {
    [va as u32, (va >> 32) as u32]
}

pub(super) extern "system" fn calc_size(
    _device: D3D12DDI_HDEVICE,
    _args: *const D3D12DDIARG_CREATE_COMMAND_LIST_0040,
) -> u64 {
    size_of::<List>() as u64
}

fn fresh(device: *const super::device::Device) -> List {
    List {
        commands: Vec::new(),
        device,
        heaps: [0; 2],
        stream_runs: [[0; 3]; 4],
        ordered_at: None,
        roots: [core::ptr::null(); 2],
        blend: u32::MAX,
        sample_mask: u32::MAX,
        factor: [1.0; 4],
        depth: u32::MAX,
        stencil: 0,
        back_stencil: 0,
        back_masks: 0,
        bias: [0.0; 3],
        strip_cut: 0,
        views: Views::default(),
        view_mask: 0,
        view_words: None,
    }
}

pub(super) unsafe extern "system" fn create(
    hdevice: D3D12DDI_HDEVICE,
    _args: *const D3D12DDIARG_CREATE_COMMAND_LIST_0040,
    list: D3D12DDI_HCOMMANDLIST,
    runtime: D3D12DDI_HRTCOMMANDLIST,
) -> HRESULT {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the private storage and its callback table.
    unsafe {
        list.pDrvPrivate.cast::<List>().write(fresh(d));
        if let Some(select) = (*d.core).pfnSetCommandListDDITableCb {
            let handle = TABLE.load(Ordering::Relaxed);
            select(runtime, D3D12DDI_HRTTABLE { handle });
        }
    }
    THUFUR_OK
}

pub(super) unsafe extern "system" fn destroy(
    _device: D3D12DDI_HDEVICE,
    list: D3D12DDI_HCOMMANDLIST,
) {
    // SAFETY: The runtime destroys each list once.
    unsafe { core::ptr::drop_in_place(list.pDrvPrivate.cast::<List>()) };
}

pub(super) extern "system" fn close(_list: D3D12DDI_HCOMMANDLIST) {}

pub(super) unsafe extern "system" fn reset(
    target: D3D12DDI_HCOMMANDLIST,
    _args: *const D3D12DDIARG_RESETCOMMANDLIST_0040,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(target) };
    let mut commands = core::mem::take(&mut l.commands);
    commands.clear();
    *l = fresh(l.device);
    l.commands = commands;
}

/// Command pools and recorders only group what a list keeps itself.
pub(super) extern "system" fn pool_size(
    _device: D3D12DDI_HDEVICE,
    _args: *const D3D12DDIARG_CREATE_COMMAND_POOL_0040,
) -> u64 {
    1
}
pub(super) extern "system" fn pool_create(
    _device: D3D12DDI_HDEVICE,
    _args: *const D3D12DDIARG_CREATE_COMMAND_POOL_0040,
    _pool: D3D12DDI_HCOMMANDPOOL_0040,
) -> HRESULT {
    THUFUR_OK
}
pub(super) extern "system" fn pool_destroy(
    _device: D3D12DDI_HDEVICE,
    _pool: D3D12DDI_HCOMMANDPOOL_0040,
) {
}
pub(super) extern "system" fn pool_reset(
    _device: D3D12DDI_HDEVICE,
    _pool: D3D12DDI_HCOMMANDPOOL_0040,
) {
}
pub(super) extern "system" fn recorder_size(
    _device: D3D12DDI_HDEVICE,
    _args: *const D3D12DDIARG_CREATE_COMMAND_RECORDER_0040,
) -> u64 {
    1
}
pub(super) extern "system" fn recorder_create(
    _device: D3D12DDI_HDEVICE,
    _args: *const D3D12DDIARG_CREATE_COMMAND_RECORDER_0040,
    _recorder: D3D12DDI_HCOMMANDRECORDER_0040,
) -> HRESULT {
    THUFUR_OK
}
pub(super) extern "system" fn recorder_destroy(
    _device: D3D12DDI_HDEVICE,
    _recorder: D3D12DDI_HCOMMANDRECORDER_0040,
) {
}
pub(super) extern "system" fn recorder_target(
    _device: D3D12DDI_HDEVICE,
    _recorder: D3D12DDI_HCOMMANDRECORDER_0040,
    _pool: D3D12DDI_HCOMMANDPOOL_0040,
) {
}

pub(super) unsafe extern "system" fn draw_instanced(
    target: D3D12DDI_HCOMMANDLIST,
    count: u32,
    instances: u32,
    first: u32,
    instance: u32,
) {
    if count != 0 && instances != 0 {
        // SAFETY: The runtime passes a live list, one DDI at a time.
        unsafe { list(target) }.draw_views(|l| {
            l.add(
                SVGA_3D_CMD_DX_DRAW_INSTANCED,
                &[count, instances, first, instance],
            );
        });
    }
}

pub(super) unsafe extern "system" fn draw_indexed(
    target: D3D12DDI_HCOMMANDLIST,
    count: u32,
    instances: u32,
    first: u32,
    base: i32,
    instance: u32,
) {
    if count != 0 && instances != 0 {
        // SAFETY: The runtime passes a live list, one DDI at a time.
        unsafe { list(target) }.draw_views(|l| {
            l.add(
                SVGA_3D_CMD_DX_DRAW_INDEXED_INSTANCED,
                &[count, instances, first, base as u32, instance],
            );
        });
    }
}

pub(super) unsafe extern "system" fn dispatch(
    target: D3D12DDI_HCOMMANDLIST,
    x: u32,
    y: u32,
    z: u32,
) {
    if x != 0 && y != 0 && z != 0 {
        // SAFETY: The runtime passes a live list, one DDI at a time.
        unsafe { list(target) }.add(SVGA_3D_CMD_DX_DISPATCH, &[x, y, z]);
    }
}

unsafe fn rects<'a>(count: u32, rects: *const D3D12DDI_RECT) -> &'a [D3D12DDI_RECT] {
    if count == 0 {
        &[]
    } else {
        // SAFETY: The caller passes the runtime's rectangles.
        unsafe { slice::from_raw_parts(rects, count as usize) }
    }
}

pub(super) unsafe extern "system" fn clear_rtv(
    target: D3D12DDI_HCOMMANDLIST,
    view: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
    color: *const f32,
    count: u32,
    rectangles: *const D3D12DDI_RECT,
) {
    // SAFETY: The runtime lends the list exclusively, a live view, four floats and count rectangles.
    let (l, view, values, rectangles) = unsafe {
        (
            list(target),
            descriptors::target_view(view),
            color.cast::<[f32; 4]>().read().map(f32::to_bits),
            rects(count, rectangles),
        )
    };
    if rectangles.is_empty() {
        let [r, g, b, a] = values;
        l.add(
            SVGA_3D_CMD_DX_CLEAR_RENDERTARGET_VIEW,
            &[view.id, r, g, b, a],
        );
    } else {
        l.clear_rects(1, view, values, rectangles);
    }
}

pub(super) unsafe extern "system" fn clear_dsv(
    target: D3D12DDI_HCOMMANDLIST,
    view: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rectangles: *const D3D12DDI_RECT,
) {
    // SAFETY: The runtime lends the list exclusively, a live view and count rectangles.
    let (l, view, rectangles) = unsafe {
        (
            list(target),
            descriptors::target_view(view),
            rects(count, rectangles),
        )
    };
    let depth = depth.clamp(0.0, 1.0).to_bits();
    let stencil = u32::from(stencil);
    if rectangles.is_empty() {
        l.add(
            SVGA_3D_CMD_DX_CLEAR_DEPTHSTENCIL_VIEW,
            &[flags << 1 | stencil << 16, view.id, depth],
        );
    } else {
        l.clear_rects(5, view, [depth, stencil, flags << 1, 0], rectangles);
    }
}

pub(super) unsafe extern "system" fn set_topology(
    target: D3D12DDI_HCOMMANDLIST,
    topology: D3D12DDI_PRIMITIVE_TOPOLOGY,
) {
    // DDI 0097's triangle fan, which D3D10 and 11 lack, is the device's own.
    let native = match topology as u32 {
        6 => 6,
        topology => draw::native_topology(topology),
    };
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(target) }.add(SVGA_3D_CMD_DX_SET_TOPOLOGY, &[native]);
}

pub(super) unsafe extern "system" fn set_viewports(
    target: D3D12DDI_HCOMMANDLIST,
    count: u32,
    viewports: *const D3D12DDI_VIEWPORT,
) {
    let mut words = vec![0];
    // SAFETY: The runtime passes `count` viewports.
    for v in unsafe { slice::from_raw_parts(viewports, count as usize) } {
        words.extend(
            [
                v.TopLeftX, v.TopLeftY, v.Width, v.Height, v.MinDepth, v.MaxDepth,
            ]
            .map(f32::to_bits),
        );
    }
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(target) }.add(SVGA_3D_CMD_DX_SET_VIEWPORTS, &words);
}

pub(super) unsafe extern "system" fn set_scissors(
    target: D3D12DDI_HCOMMANDLIST,
    count: u32,
    rectangles: *const D3D12DDI_RECT,
) {
    let mut words = vec![0];
    // SAFETY: The runtime passes `count` rectangles.
    for r in unsafe { rects(count, rectangles) } {
        words.extend([r.left as u32, r.top as u32, r.right as u32, r.bottom as u32]);
    }
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(target) }.add(SVGA_3D_CMD_DX_SET_SCISSORRECTS, &words);
}

pub(super) unsafe extern "system" fn set_blend_factor(
    target: D3D12DDI_HCOMMANDLIST,
    factor: *const f32,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(target) };
    // SAFETY: The runtime passes four floats.
    l.factor = unsafe { *factor.cast::<[f32; 4]>() };
    l.send_blend();
}

pub(super) unsafe extern "system" fn set_stencil_ref(target: D3D12DDI_HCOMMANDLIST, value: u32) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { set_stencil_refs(target, value, value) };
}

pub(super) unsafe extern "system" fn set_stencil_refs(
    target: D3D12DDI_HCOMMANDLIST,
    front: u32,
    back: u32,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(target) };
    (l.stencil, l.back_stencil) = (front, back);
    l.send_depth();
    l.send_dynamic();
}

pub(super) unsafe extern "system" fn set_depth_bias(
    target: D3D12DDI_HCOMMANDLIST,
    bias: f32,
    clamp: f32,
    slope: f32,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(target) };
    l.bias = [bias, clamp, slope];
    l.send_dynamic();
}

pub(super) unsafe extern "system" fn set_strip_cut(
    target: D3D12DDI_HCOMMANDLIST,
    value: D3D12DDI_INDEX_BUFFER_STRIP_CUT_VALUE,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(target) };
    l.strip_cut = u32::from(
        value
            != D3D12DDI_INDEX_BUFFER_STRIP_CUT_VALUE_D3D12DDI_INDEX_BUFFER_STRIP_CUT_VALUE_DISABLED,
    );
    l.send_dynamic();
}

pub(super) unsafe extern "system" fn set_pipeline(
    target: D3D12DDI_HCOMMANDLIST,
    pipeline: D3D12DDI_HPIPELINESTATE,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(target) };
    // SAFETY: The runtime retains a pipeline while a list uses it.
    let p: Pipeline = unsafe { pipeline.pDrvPrivate.cast::<Pipeline>().read() };
    if p.compute != u32::MAX {
        l.add(SVGA_3D_CMD_DX_SET_SHADER, &[p.compute, 6]);
        return;
    }
    l.views = p.views;
    for (stage, id) in (1..).zip(p.shaders) {
        l.add(SVGA_3D_CMD_DX_SET_SHADER, &[id, stage]);
    }
    l.blend = p.blend;
    l.sample_mask = p.sample_mask;
    l.send_blend();
    l.depth = p.depth;
    l.send_depth();
    l.add(SVGA_3D_CMD_DX_SET_RASTERIZER_STATE, &[p.raster]);
    (l.back_masks, l.bias, l.strip_cut) = (p.back_masks, p.bias, p.strip_cut);
    l.send_dynamic();
    l.add(SVGA_3D_CMD_DX_SET_INPUT_LAYOUT, &[p.layout]);
    l.add(SVGA_3D_CMD_DX_SET_STREAMOUTPUT, &[p.stream]);
}

pub(super) unsafe extern "system" fn set_view_mask(target: D3D12DDI_HCOMMANDLIST, mask: u32) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(target) }.view_mask = mask;
}

pub(super) unsafe extern "system" fn set_heaps(
    target: D3D12DDI_HCOMMANDLIST,
    count: u32,
    heaps: *mut D3D12DDI_HDESCRIPTORHEAP,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(target) };
    // SAFETY: The runtime passes `count` retained heaps.
    unsafe {
        for heap in slice::from_raw_parts(heaps, count as usize) {
            let (va, samplers) = descriptors::visible_heap_of(*heap);
            l.heaps[usize::from(samplers)] = va;
        }
    }
    let [views, samplers] = l.heaps.map(split);
    l.add(
        ext::D12_HEAPS,
        &[views[0], views[1], samplers[0], samplers[1]],
    );
}

pub(super) unsafe extern "system" fn set_compute_root(
    t: D3D12DDI_HCOMMANDLIST,
    r: D3D12DDI_HROOTSIGNATURE,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.roots[COMPUTE] = r.pDrvPrivate.cast();
}
pub(super) unsafe extern "system" fn set_graphics_root(
    t: D3D12DDI_HCOMMANDLIST,
    r: D3D12DDI_HROOTSIGNATURE,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.roots[GRAPHICS] = r.pDrvPrivate.cast();
}
pub(super) unsafe extern "system" fn compute_table(
    t: D3D12DDI_HCOMMANDLIST,
    p: u32,
    b: D3D12DDI_GPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.table(COMPUTE, p, b);
}
pub(super) unsafe extern "system" fn graphics_table(
    t: D3D12DDI_HCOMMANDLIST,
    p: u32,
    b: D3D12DDI_GPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.table(GRAPHICS, p, b);
}
pub(super) unsafe extern "system" fn compute_constant(
    t: D3D12DDI_HCOMMANDLIST,
    p: u32,
    v: u32,
    o: u32,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.root_words(COMPUTE, p, o, &[v]);
}
pub(super) unsafe extern "system" fn graphics_constant(
    t: D3D12DDI_HCOMMANDLIST,
    p: u32,
    v: u32,
    o: u32,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.root_words(GRAPHICS, p, o, &[v]);
}
pub(super) unsafe extern "system" fn compute_constants(
    t: D3D12DDI_HCOMMANDLIST,
    p: u32,
    n: u32,
    v: *const core::ffi::c_void,
    o: u32,
) {
    // SAFETY: The runtime passes `n` words.
    unsafe { list(t) }.root_words(COMPUTE, p, o, unsafe {
        slice::from_raw_parts(v.cast(), n as usize)
    });
}
pub(super) unsafe extern "system" fn graphics_constants(
    t: D3D12DDI_HCOMMANDLIST,
    p: u32,
    n: u32,
    v: *const core::ffi::c_void,
    o: u32,
) {
    // SAFETY: The runtime passes `n` words.
    unsafe { list(t) }.root_words(GRAPHICS, p, o, unsafe {
        slice::from_raw_parts(v.cast(), n as usize)
    });
}
pub(super) unsafe extern "system" fn compute_descriptor(t: D3D12DDI_HCOMMANDLIST, p: u32, va: u64) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.root_words(COMPUTE, p, 0, &split(va));
}
pub(super) unsafe extern "system" fn graphics_descriptor(
    t: D3D12DDI_HCOMMANDLIST,
    p: u32,
    va: u64,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.root_words(GRAPHICS, p, 0, &split(va));
}

pub(super) unsafe extern "system" fn set_index_buffer(
    t: D3D12DDI_HCOMMANDLIST,
    view: *const D3D12DDI_INDEX_BUFFER_VIEW,
) {
    // SAFETY: The runtime owns the view, or passes none.
    let (va, f) = unsafe {
        view.as_ref().map_or((0, 0), |v| {
            (v.BufferLocation, format::native(v.Format).unwrap_or(0))
        })
    };
    let [low, high] = split(va);
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.add(ext::D12_INDEX_BUFFER, &[low, high, f]);
}

pub(super) unsafe extern "system" fn set_vertex_buffers(
    t: D3D12DDI_HCOMMANDLIST,
    first: u32,
    count: u32,
    views: *const D3D12DDI_VERTEX_BUFFER_VIEW,
) {
    let mut words = vec![first];
    if views.is_null() {
        for _ in 0..count {
            words.extend([0, 0, 0]);
        }
    } else {
        // SAFETY: The runtime passes `count` views.
        for v in unsafe { slice::from_raw_parts(views, count as usize) } {
            let [low, high] = split(v.BufferLocation);
            words.extend([low, high, v.StrideInBytes]);
        }
    }
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.add(ext::D12_VERTEX_BUFFERS, &words);
}

pub(super) unsafe extern "system" fn set_targets(
    t: D3D12DDI_HCOMMANDLIST,
    count: u32,
    targets: *const D3D12DDI_CPU_DESCRIPTOR_HANDLE,
    single_range: i32,
    depth: *const D3D12DDI_CPU_DESCRIPTOR_HANDLE,
) {
    let mut words = [u32::MAX; 9];
    // SAFETY: The runtime passes live descriptors.
    unsafe {
        if let Some(depth) = depth.as_ref() {
            words[0] = descriptors::target_view(*depth).id;
        }
        for i in 0..count as usize {
            let handle = if single_range != 0 {
                D3D12DDI_CPU_DESCRIPTOR_HANDLE {
                    ptr: (*targets).ptr
                        + i as u64 * u64::from(crate::protocol::dx12::DESCRIPTOR_BYTES),
                }
            } else {
                *targets.add(i)
            };
            words[i + 1] = descriptors::target_view(handle).id;
        }
    }
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.add(SVGA_3D_CMD_DX_SET_RENDERTARGETS, &words);
}

pub(super) unsafe extern "system" fn barrier(
    target: D3D12DDI_HCOMMANDLIST,
    count: u32,
    barriers: *const D3D12DDIARG_RESOURCE_BARRIER_0022,
) {
    // SAFETY: The runtime passes `count` barriers.
    let ordered = unsafe { slice::from_raw_parts(barriers, count as usize) }
        .iter()
        .any(|b| unsafe { orders(b) });
    if ordered {
        // SAFETY: The runtime passes a live list, one DDI at a time.
        unsafe { list(target) }.order();
    }
}

/// Whether the device has to order work around a barrier. Shaders reach
/// memory through window addresses, which the host cannot track, so work on
/// either side of a write must not overlap: a write must finish before what
/// reads it, and reads must finish before what overwrites them. Only a
/// transition between read states lets work overlap; the common state may
/// stand for any access.
unsafe fn orders(barrier: &D3D12DDIARG_RESOURCE_BARRIER_0022) -> bool {
    const WRITES: u32 = D3D12DDI_RESOURCE_STATES_D3D12DDI_RESOURCE_STATE_RENDER_TARGET as u32
        | D3D12DDI_RESOURCE_STATES_D3D12DDI_RESOURCE_STATE_UNORDERED_ACCESS as u32
        | D3D12DDI_RESOURCE_STATES_D3D12DDI_RESOURCE_STATE_DEPTH_WRITE as u32
        | D3D12DDI_RESOURCE_STATES_D3D12DDI_RESOURCE_STATE_STREAM_OUT as u32
        | D3D12DDI_RESOURCE_STATES_D3D12DDI_RESOURCE_STATE_COPY_DEST as u32
        | D3D12DDI_RESOURCE_STATES_D3D12DDI_RESOURCE_STATE_RESOLVE_DEST as u32;
    match barrier.Type {
        D3D12DDI_RESOURCE_BARRIER_TYPE_D3D12DDI_RESOURCE_BARRIER_TYPE_TRANSITION => {
            // SAFETY: The union member follows the type.
            let t = unsafe { &barrier.__bindgen_anon_1.Transition };
            let writes =
                |state: D3D12DDI_RESOURCE_STATES| state as u32 == 0 || state as u32 & WRITES != 0;
            writes(t.StateBefore) || writes(t.StateAfter)
        }
        _ => true,
    }
}

enum Barrier<'a> {
    Global(&'a D3D12DDI_GLOBAL_BARRIER_0088),
    Texture(&'a D3D12DDI_TEXTURE_BARRIER_0088),
    Buffer(&'a D3D12DDI_BUFFER_BARRIER_0088),
    /// A ranged barrier, which the runtime keeps for its own use.
    Ranged,
}

/// The member a barrier's type names; DDI 0094 changed only the ranged one.
macro_rules! barrier {
    ($b:expr) => {{
        let u = &$b.__bindgen_anon_1;
        match $b.Type {
            D3D12DDI_BARRIER_TYPE_D3D12DDI_BARRIER_TYPE_GLOBAL => Barrier::Global(&u.GlobalBarrier),
            D3D12DDI_BARRIER_TYPE_D3D12DDI_BARRIER_TYPE_TEXTURE => {
                Barrier::Texture(&u.TextureBarrier)
            }
            D3D12DDI_BARRIER_TYPE_D3D12DDI_BARRIER_TYPE_BUFFER => Barrier::Buffer(&u.BufferBarrier),
            _ => Barrier::Ranged,
        }
    }};
}

pub(super) unsafe extern "system" fn enhanced_barrier(
    target: D3D12DDI_HCOMMANDLIST,
    count: u32,
    barriers: *const D3D12DDIARG_BARRIER_0088,
) {
    // SAFETY: The runtime passes `count` barriers, each of the member its
    // type names, and a live list, one DDI at a time.
    unsafe {
        let barriers = slice::from_raw_parts(barriers, count as usize);
        enhanced(target, barriers.iter().map(|b| barrier!(b)));
    }
}

pub(super) unsafe extern "system" fn enhanced_barrier_0094(
    target: D3D12DDI_HCOMMANDLIST,
    count: u32,
    barriers: *const D3D12DDIARG_BARRIER_0094,
) {
    // SAFETY: The runtime lends the list exclusively and supplies count barriers with matching tags.
    unsafe {
        let barriers = slice::from_raw_parts(barriers, count as usize);
        enhanced(target, barriers.iter().map(|b| barrier!(b)));
    }
}

/// The same rule for an enhanced barrier: common access can be anything its
/// sync scope ran, and a barrier with no work before it orders nothing.
///
/// # Safety
/// `target` is a live list the caller alone uses.
unsafe fn enhanced<'a>(
    target: D3D12DDI_HCOMMANDLIST,
    mut barriers: impl Iterator<Item = Barrier<'a>>,
) {
    const WRITES: u32 = D3D12DDI_BARRIER_ACCESS_D3D12DDI_BARRIER_ACCESS_RENDER_TARGET as u32
        | D3D12DDI_BARRIER_ACCESS_D3D12DDI_BARRIER_ACCESS_UNORDERED_ACCESS as u32
        | D3D12DDI_BARRIER_ACCESS_D3D12DDI_BARRIER_ACCESS_DEPTH_STENCIL_WRITE as u32
        | D3D12DDI_BARRIER_ACCESS_D3D12DDI_BARRIER_ACCESS_STREAM_OUTPUT as u32
        | D3D12DDI_BARRIER_ACCESS_D3D12DDI_BARRIER_ACCESS_COPY_DEST as u32
        | D3D12DDI_BARRIER_ACCESS_D3D12DDI_BARRIER_ACCESS_RESOLVE_DEST as u32;
    let writes = |access: D3D12DDI_BARRIER_ACCESS| {
        access as u32 == D3D12DDI_BARRIER_ACCESS_D3D12DDI_BARRIER_ACCESS_COMMON as u32
            || access as u32 & WRITES != 0
    };
    let orders = |sync: D3D12DDI_BARRIER_SYNC,
                  before: D3D12DDI_BARRIER_ACCESS,
                  after: D3D12DDI_BARRIER_ACCESS| {
        sync as u32 != D3D12DDI_BARRIER_SYNC_D3D12DDI_BARRIER_SYNC_NONE as u32
            && (writes(before) || writes(after))
    };
    let ordered = barriers.any(|b| match b {
        Barrier::Global(g) => orders(g.SyncBefore, g.AccessBefore, g.AccessAfter),
        Barrier::Texture(t) => orders(t.SyncBefore, t.AccessBefore, t.AccessAfter),
        Barrier::Buffer(b) => orders(b.SyncBefore, b.AccessBefore, b.AccessAfter),
        Barrier::Ranged => true,
    });
    if ordered {
        // SAFETY: The caller's list.
        unsafe { list(target) }.order();
    }
}

fn resource_of(placement: &D3D12DDIARG_BUFFER_PLACEMENT) -> (&Resource, u64) {
    // SAFETY: The runtime retains what a copy names.
    unsafe {
        let p = &placement.BaseAddress.UMD;
        (&*p.hResource.pDrvPrivate.cast::<Resource>(), p.Offset)
    }
}

pub(super) unsafe extern "system" fn execute_bundle(
    t: D3D12DDI_HCOMMANDLIST,
    bundle: D3D12DDI_HCOMMANDLIST,
) {
    // SAFETY: The runtime passes live lists and calls their DDIs one at a
    // time; each borrow ends before the next begins.
    unsafe {
        let commands = core::mem::take(&mut list(bundle).commands);
        list(t).commands.extend_from_slice(&commands);
        list(bundle).commands = commands;
    }
}

pub(super) unsafe extern "system" fn execute_indirect(
    t: D3D12DDI_HCOMMANDLIST,
    signature: D3D12DDI_HCOMMANDSIGNATURE,
    max: u32,
    arguments: D3D12DDIARG_BUFFER_PLACEMENT,
    count: D3D12DDIARG_BUFFER_PLACEMENT,
) {
    // SAFETY: The runtime passes a live list and retains the signature and
    // the buffers it names.
    unsafe {
        let s = &*signature.pDrvPrivate.cast::<Signature>();
        let (buffer, offset) = resource_of(&arguments);
        let at = split(buffer.va + offset);
        let count = count
            .BaseAddress
            .UMD
            .hResource
            .pDrvPrivate
            .cast::<Resource>()
            .as_ref()
            .map_or(0, |r| r.va + count.BaseAddress.UMD.Offset);
        let count = split(count);
        let mut words = vec![s.stride, max, at[0], at[1], count[0], count[1]];
        words.extend(s.arguments.iter().flatten());
        let l = list(t);
        if s.draws {
            l.draw_views(|l| l.add(ext::D12_INDIRECT, &words));
        } else {
            l.add(ext::D12_INDIRECT, &words);
        }
    }
}

pub(super) unsafe extern "system" fn write_immediate(
    t: D3D12DDI_HCOMMANDLIST,
    count: u32,
    parameters: *const D3D12DDI_WRITEBUFFERIMMEDIATE_PARAMETER_0032,
    _modes: *const D3D12DDI_WRITEBUFFERIMMEDIATE_MODE_0032,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(t) };
    // SAFETY: The runtime passes `count` parameters.
    for p in unsafe { slice::from_raw_parts(parameters, count as usize) } {
        let [low, high] = split(p.Dst);
        l.add(ext::D12_FILL, &[low, high, 4, 0, 4, p.Value]);
    }
}

/// A view clear reads what it clears from the CPU descriptor it is given.
unsafe fn clear_unordered(
    t: D3D12DDI_HCOMMANDLIST,
    view: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
    resource: D3D12DDI_HRESOURCE,
    values: [u32; 4],
    floating: bool,
    rectangles: &[D3D12DDI_RECT],
) {
    use crate::protocol::dx12::{Descriptor, descriptor};
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(t) };
    // SAFETY: The runtime passes a live descriptor and the resource it views.
    unsafe {
        let record = (view.ptr as *const Descriptor).read_unaligned();
        let r = &*resource.pDrvPrivate.cast::<Resource>();
        if record.kind & 255 == descriptor::UAV_IMAGE {
            let d = &*l.device;
            let Ok(mut definitions) = d.definitions.lock() else {
                return;
            };
            let Some(image) = definitions.image_views.get(&record.view).copied() else {
                return;
            };
            let [format, _, mip, _, first, layers, _, window, _] = image.words;
            let dimension = if r.kind == 4 { 4 } else { 3 };
            let count = if r.kind == 4 { window.max(1) } else { layers };
            let id = definitions.target(
                Target {
                    surface: r.surface,
                    words: [format, dimension, mip, first, count],
                    kind: UAV as u32,
                },
                &[r.surface, format, dimension, mip, first, count, 0, 0],
            );
            drop(definitions);
            if rectangles.is_empty() {
                let [a, b, c, e] = values;
                l.add(
                    if floating {
                        SVGA_3D_CMD_DX_CLEAR_UA_VIEW_FLOAT
                    } else {
                        SVGA_3D_CMD_DX_CLEAR_UA_VIEW_UINT
                    },
                    &[id, a, b, c, e],
                );
            } else {
                l.clear_rects(
                    if floating { 7 } else { 6 },
                    TargetView::new(id, r, mip),
                    values,
                    rectangles,
                );
            }
        } else {
            let (unit, [a, b, c, d]) = if record.kind & 255 == descriptor::UAV_TYPED {
                (
                    record.stride,
                    descriptors::typed_texel(record.view, values, floating),
                )
            } else {
                (4, [values[0], 0, 0, 0])
            };
            let width = record.bytes / unit;
            let mut fill = |left: u32, right: u32| {
                let [low, high] = split(record.va + u64::from(unit) * u64::from(left));
                let bytes = unit * (right - left);
                l.add(ext::D12_FILL, &[low, high, bytes, 0, unit, a, b, c, d]);
            };
            if rectangles.is_empty() {
                if width != 0 {
                    fill(0, width);
                }
            } else {
                for r in clipped(rectangles, width, 1) {
                    fill(r.left, r.right);
                }
            }
        }
    }
}

pub(super) unsafe extern "system" fn clear_unordered_uint(
    t: D3D12DDI_HCOMMANDLIST,
    _gpu: D3D12DDI_GPU_DESCRIPTOR_HANDLE,
    view: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
    resource: D3D12DDI_HRESOURCE,
    values: *const u32,
    count: u32,
    rectangles: *const D3D12DDI_RECT,
) {
    // SAFETY: The runtime passes four values, what they clear and the rectangles.
    unsafe {
        let values = *values.cast::<[u32; 4]>();
        clear_unordered(t, view, resource, values, false, rects(count, rectangles));
    };
}

pub(super) unsafe extern "system" fn clear_unordered_float(
    t: D3D12DDI_HCOMMANDLIST,
    _gpu: D3D12DDI_GPU_DESCRIPTOR_HANDLE,
    view: D3D12DDI_CPU_DESCRIPTOR_HANDLE,
    resource: D3D12DDI_HRESOURCE,
    values: *const f32,
    count: u32,
    rectangles: *const D3D12DDI_RECT,
) {
    // SAFETY: The runtime passes four values, what they clear and the rectangles.
    unsafe {
        let values = (*values.cast::<[f32; 4]>()).map(f32::to_bits);
        clear_unordered(t, view, resource, values, true, rects(count, rectangles));
    }
}

/// Discarding leaves contents undefined, which keeping them satisfies.
pub(super) extern "system" fn discard(
    _t: D3D12DDI_HCOMMANDLIST,
    _resource: D3D12DDI_HRESOURCE,
    _region: *const D3D12DDIARG_DISCARD_RESOURCE_0003,
) {
}

fn stream_of(kind: D3D12DDI_QUERY_TYPE) -> u32 {
    (kind as u32)
        .saturating_sub(D3D12DDI_QUERY_TYPE_D3D12DDI_QUERY_TYPE_SO_STATISTICS_STREAM0 as u32)
        * u32::from(
            (D3D12DDI_QUERY_TYPE_D3D12DDI_QUERY_TYPE_SO_STATISTICS_STREAM0
                ..=D3D12DDI_QUERY_TYPE_D3D12DDI_QUERY_TYPE_SO_STATISTICS_STREAM3)
                .contains(&kind),
        )
}

pub(super) unsafe extern "system" fn begin_query(
    t: D3D12DDI_HCOMMANDLIST,
    heap: D3D12DDI_HQUERYHEAP,
    kind: D3D12DDI_QUERY_TYPE,
    element: u32,
) {
    // SAFETY: The runtime retains the heap through the list.
    let heap = unsafe { &*heap.pDrvPrivate.cast::<QueryHeap>() };
    if let Some(id) = heap.id(element, stream_of(kind)) {
        // SAFETY: The runtime passes a live list, one DDI at a time.
        unsafe { list(t) }.add(SVGA_3D_CMD_DX_BEGIN_QUERY, &[id]);
    }
}

pub(super) unsafe extern "system" fn end_query(
    t: D3D12DDI_HCOMMANDLIST,
    heap: D3D12DDI_HQUERYHEAP,
    kind: D3D12DDI_QUERY_TYPE,
    element: u32,
) {
    // SAFETY: The runtime retains the heap through the list.
    let heap = unsafe { &*heap.pDrvPrivate.cast::<QueryHeap>() };
    if let Some(id) = heap.id(element, stream_of(kind)) {
        // SAFETY: The runtime passes a live list, one DDI at a time.
        let l = unsafe { list(t) };
        // A timestamp has only an end, which the wire brackets.
        if kind == D3D12DDI_QUERY_TYPE_D3D12DDI_QUERY_TYPE_TIMESTAMP {
            l.add(SVGA_3D_CMD_DX_BEGIN_QUERY, &[id]);
        }
        l.add(SVGA_3D_CMD_DX_END_QUERY, &[id]);
    }
}

pub(super) unsafe extern "system" fn resolve_query(
    t: D3D12DDI_HCOMMANDLIST,
    heap: D3D12DDI_HQUERYHEAP,
    kind: D3D12DDI_QUERY_TYPE,
    first: u32,
    count: u32,
    buffer: D3D12DDI_HRESOURCE,
    offset: u64,
) {
    // SAFETY: The runtime retains the heap and the buffer through the list.
    let (heap, buffer) = unsafe {
        (
            &*heap.pDrvPrivate.cast::<QueryHeap>(),
            &*buffer.pDrvPrivate.cast::<Resource>(),
        )
    };
    let shape = match kind {
        D3D12DDI_QUERY_TYPE_D3D12DDI_QUERY_TYPE_BINARY_OCCLUSION => 1,
        D3D12DDI_QUERY_TYPE_D3D12DDI_QUERY_TYPE_PIPELINE_STATISTICS => 3,
        D3D12DDI_QUERY_TYPE_D3D12DDI_QUERY_TYPE_SO_STATISTICS_STREAM0
        | D3D12DDI_QUERY_TYPE_D3D12DDI_QUERY_TYPE_SO_STATISTICS_STREAM1
        | D3D12DDI_QUERY_TYPE_D3D12DDI_QUERY_TYPE_SO_STATISTICS_STREAM2
        | D3D12DDI_QUERY_TYPE_D3D12DDI_QUERY_TYPE_SO_STATISTICS_STREAM3 => 4,
        _ => 0,
    };
    let stride: u64 = match shape {
        3 => 88,
        4 => 16,
        _ => 8,
    };
    // A packet holds at most a batch page, so a large heap resolves in parts.
    const IDS: u32 = (ext::PAGE_BYTES / 4) as u32 - 8;
    let mut done = 0;
    while done < count {
        let n = (count - done).min(IDS);
        let [low, high] = split(buffer.va + offset + u64::from(done) * stride);
        let mut words = vec![shape, low, high];
        words.extend(heap.ids(first + done, n));
        // SAFETY: The runtime passes a live list, one DDI at a time.
        unsafe { list(t) }.add(ext::D12_RESOLVE, &words);
        done += n;
    }
}

pub(super) unsafe extern "system" fn set_predication(
    t: D3D12DDI_HCOMMANDLIST,
    buffer: D3D12DDI_HRESOURCE,
    offset: u64,
    op: D3D12DDI_PREDICATION_OP,
) {
    // SAFETY: The runtime retains the buffer, or passes none.
    let va = unsafe {
        buffer
            .pDrvPrivate
            .cast::<Resource>()
            .as_ref()
            .map_or(0, |r| r.va + offset)
    };
    let [low, high] = split(va);
    let skip_if_zero = op == D3D12DDI_PREDICATION_OP_D3D12DDI_PREDICATION_OP_EQUAL_ZERO;
    // SAFETY: The runtime passes a live list, one DDI at a time.
    unsafe { list(t) }.add(ext::D12_PREDICATE, &[low, high, u32::from(skip_if_zero)]);
}

pub(super) unsafe extern "system" fn set_stream_targets(
    t: D3D12DDI_HCOMMANDLIST,
    first: u32,
    count: u32,
    views: *const D3D12DDI_STREAM_OUTPUT_BUFFER_VIEW,
) {
    // SAFETY: The runtime passes a live list, one DDI at a time.
    let l = unsafe { list(t) };
    // SAFETY: The runtime passes `count` views, or none to unbind.
    unsafe {
        for at in 0..count {
            l.stream_runs[(first + at) as usize] = if views.is_null() {
                [0; 3]
            } else {
                let view = &*views.add(at as usize);
                [
                    view.BufferLocation,
                    view.SizeInBytes,
                    view.BufferFilledSizeLocation,
                ]
            };
        }
    }
    let mut words = [0; 24];
    for (out, value) in words
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(l.stream_runs.iter().flatten())
    {
        *out = split(*value);
    }
    l.add(ext::D12_STREAM, &words);
}
pub(super) extern "system" fn clear_root_arguments(_t: D3D12DDI_HCOMMANDLIST) {}
pub(super) extern "system" fn set_marker(_t: D3D12DDI_HCOMMANDLIST, _value: u64) {}

/// DXGI flips a chain's buffers itself; the list only names them, and the
/// queue's context carries the present in order after its work.
pub(super) unsafe extern "system" fn present(
    _t: D3D12DDI_HCOMMANDLIST,
    queue: D3D12DDI_HCOMMANDQUEUE,
    args: *const D3D12DDIARG_PRESENT_0001,
    out: *mut D3D12DDI_PRESENT_0051,
    contexts: *mut D3D12DDI_PRESENT_CONTEXTS_0051,
    _hardware: *mut D3D12DDI_PRESENT_HWQUEUES_0051,
) {
    // SAFETY: The runtime owns these records and retains what they name.
    unsafe {
        let args = &*args;
        let out = &mut *out;
        let surface = &*args.phSurfacesToPresent;
        let source = &*surface.hSurface.pDrvPrivate.cast::<Resource>();
        out.BroadcastSrcAllocation[0] = source.allocation;
        out.BroadcastDstAllocation[0] = args
            .hDstResource
            .pDrvPrivate
            .cast::<Resource>()
            .as_ref()
            .map_or(0, |r| r.allocation);
        out.AddedGpuWork = 0;
        out.BackBufferMultiplicity = 1;
        out.SyncIntervalOverrideValid = 0;
        let context = super::queue::context_of(queue);
        (*contexts).hContext = context;
        (*contexts).BroadcastContextCount = 0;
    }
}
