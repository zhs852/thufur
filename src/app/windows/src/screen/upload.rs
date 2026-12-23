//! Pictures this PC's GPU copies from the VM's leases itself, into textures
//! the canvas draws.
use std::{
    collections::HashMap, ffi::c_void, mem::ManuallyDrop, os::windows::io::AsRawHandle, sync::Arc,
};
use thufur_manager::display::{BUFFERS, Frame};
use windows::{
    Win32::{
        Foundation::{GENERIC_ALL, HANDLE},
        Graphics::{
            Direct2D::{Common::*, *},
            Direct3D::D3D_FEATURE_LEVEL_11_0,
            Direct3D11::*,
            Direct3D12::*,
            Dxgi::{Common::*, IDXGIDevice, IDXGISurface},
        },
    },
    core::{Interface, Owned, PCWSTR, Result},
};
use windows_canvas::DrawContext;

/// The canvas's device, and one beside it that takes the leases' memory.
pub struct Uploads {
    canvas: ID3D11Device5,
    immediate: ID3D11DeviceContext4,
    device: ID3D12Device3,
    queue: ID3D12CommandQueue,
    /// What orders the two devices' work, as each names it.
    fence: ID3D12Fence,
    canvas_fence: ID3D11Fence,
    step: u64,
    heads: HashMap<u32, Picture>,
}

/// A head's picture on the GPU.
struct Picture {
    texture: ID3D12Resource,
    bitmap: ID2D1Bitmap1,
    allocator: ID3D12CommandAllocator,
    commands: ID3D12GraphicsCommandList,
    /// The leases' memory, newest first.
    leases: Vec<(u128, ID3D12Resource)>,
    /// The frame copied, and the step that ends its copy.
    frame: Arc<Frame>,
    fence: ID3D12Fence,
    step: u64,
}

impl Picture {
    fn finish(&self) -> Result<()> {
        // SAFETY: Without an event the call waits for the step itself, which
        // a removed device reports as done.
        unsafe {
            self.fence
                .SetEventOnCompletion(self.step, HANDLE::default())
        }
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// `T` as these bindings name an object of the canvas's.
fn borrow<T: Interface>(object: &impl canvas_core::Interface) -> Result<T> {
    let raw = object.as_raw();
    // SAFETY: Both are the same live COM object.
    unsafe { windows::core::IUnknown::from_raw_borrowed(&raw) }
        .expect("a live object")
        .cast()
}

fn description(
    dimension: D3D12_RESOURCE_DIMENSION,
    width: u64,
    height: u32,
) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: dimension,
        Width: width,
        Height: height,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        ..Default::default()
    }
}

impl Uploads {
    pub fn new(context: &DrawContext<'_>) -> Result<Self> {
        let canvas: ID3D11Device5 = borrow(context.device().d3d_device())?;
        // SAFETY: The calls take live objects and fill what they return.
        unsafe {
            let adapter = canvas.cast::<IDXGIDevice>()?.GetAdapter()?;
            let mut device: Option<ID3D12Device3> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)?;
            let device = device.expect("a new device");
            let queue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                ..Default::default()
            })?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_SHARED)?;
            let shared = Owned::new(device.CreateSharedHandle(
                &fence,
                None,
                GENERIC_ALL.0,
                PCWSTR::null(),
            )?);
            let mut canvas_fence = None;
            canvas.OpenSharedFence(*shared, &mut canvas_fence)?;
            Ok(Self {
                immediate: canvas.GetImmediateContext()?.cast()?,
                canvas,
                device,
                queue,
                fence,
                canvas_fence: canvas_fence.expect("an open fence"),
                step: 0,
                heads: HashMap::new(),
            })
        }
    }

    /// Whether the canvas still draws with the device these are for.
    pub fn serve(&self, context: &DrawContext<'_>) -> bool {
        borrow::<ID3D11Device5>(context.device().d3d_device())
            .is_ok_and(|device| device == self.canvas)
    }

    /// Lets go of the heads that are not `shown`.
    pub fn keep(&mut self, shown: impl Fn(u32) -> bool) {
        self.heads.retain(|head, _| shown(*head));
    }

    /// Draws `frame` over `target`.
    pub fn draw(
        &mut self,
        context: &DrawContext<'_>,
        frame: &Arc<Frame>,
        target: &D2D_RECT_F,
    ) -> Result<()> {
        let context = context.to_interface::<canvas_core::IUnknown>();
        let context: ID2D1DeviceContext = borrow(&context.expect("a live object"))?;
        let current = self.heads.get(&frame.head()).filter(|picture| {
            let shown = &picture.frame;
            (shown.width(), shown.height()) == (frame.width(), frame.height())
        });
        if current.is_none() {
            let picture = self.picture(&context, frame)?;
            self.heads.insert(frame.head(), picture);
        }
        let picture = self
            .heads
            .get_mut(&frame.head())
            .expect("the head's picture");
        if picture.step == 0 || !Arc::ptr_eq(&picture.frame, frame) {
            picture.finish()?;
            picture.frame = Arc::clone(frame);
            let lease = picture.lease(&self.device)?;
            picture.record(&lease)?;
            let list = picture.commands.cast()?;
            // SAFETY: The canvas drew the last picture before the copy, and
            // draws the next after it. What the copy uses lives until the
            // picture's step.
            unsafe {
                self.immediate.Signal(&self.canvas_fence, self.step + 1)?;
                self.queue.Wait(&self.fence, self.step + 1)?;
                self.queue.ExecuteCommandLists(&[Some(list)]);
                self.queue.Signal(&self.fence, self.step + 2)?;
                self.step += 2;
                picture.step = self.step;
                self.immediate.Wait(&self.canvas_fence, self.step)?;
            }
        }
        // SAFETY: The canvas is drawing with this context.
        unsafe {
            context.DrawBitmap(
                &picture.bitmap,
                Some(target),
                1.0,
                D2D1_INTERPOLATION_MODE_LINEAR,
                None,
                None,
            );
        }
        Ok(())
    }

    /// An empty picture of `frame`'s size.
    fn picture(&self, context: &ID2D1DeviceContext, frame: &Arc<Frame>) -> Result<Picture> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            // The canvas and the copies order themselves with the fence, not
            // with states.
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
                | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
            ..description(
                D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                frame.width().into(),
                frame.height(),
            )
        };
        let properties = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        // SAFETY: The calls take live objects and fill what they return.
        unsafe {
            let mut texture: Option<ID3D12Resource> = None;
            self.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_SHARED,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut texture,
            )?;
            let texture = texture.expect("a new texture");
            let shared = Owned::new(self.device.CreateSharedHandle(
                &texture,
                None,
                GENERIC_ALL.0,
                PCWSTR::null(),
            )?);
            let surface: IDXGISurface = self.canvas.OpenSharedResource1(*shared)?;
            let kind = D3D12_COMMAND_LIST_TYPE_COPY;
            let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(kind)?;
            let commands: ID3D12GraphicsCommandList =
                self.device.CreateCommandList(0, kind, &allocator, None)?;
            commands.Close()?;
            Ok(Picture {
                bitmap: context.CreateBitmapFromDxgiSurface(&surface, Some(&properties))?,
                texture,
                allocator,
                commands,
                leases: Vec::new(),
                frame: Arc::clone(frame),
                fence: self.fence.clone(),
                step: 0,
            })
        }
    }
}

impl Picture {
    /// The memory of the frame's lease as a buffer.
    fn lease(&mut self, device: &ID3D12Device3) -> Result<ID3D12Resource> {
        let memory = self
            .frame
            .surface()
            .expect("a frame with a picture")
            .memory();
        let lease = match self.leases.iter().position(|(id, _)| *id == memory.id) {
            Some(at) => self.leases.remove(at).1,
            None => {
                let desc = D3D12_RESOURCE_DESC {
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
                    ..description(D3D12_RESOURCE_DIMENSION_BUFFER, memory.bytes as u64, 1)
                };
                let mut buffer = None;
                // SAFETY: The heap keeps the file mapping it opens, and the
                // buffer the heap.
                unsafe {
                    let handle: *mut c_void = memory.as_raw_handle();
                    let heap: ID3D12Heap =
                        device.OpenExistingHeapFromFileMapping(HANDLE(handle))?;
                    device.CreatePlacedResource(
                        &heap,
                        0,
                        &desc,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut buffer,
                    )?;
                }
                buffer.expect("a new buffer")
            }
        };
        self.leases.insert(0, (memory.id, lease.clone()));
        self.leases.truncate(BUFFERS);
        Ok(lease)
    }

    /// Records the copy of `lease`, once the last one ran.
    fn record(&self, lease: &ID3D12Resource) -> Result<()> {
        let mut source = D3D12_TEXTURE_COPY_LOCATION {
            pResource: ManuallyDrop::new(Some(lease.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        Width: self.frame.width(),
                        Height: self.frame.height(),
                        Depth: 1,
                        RowPitch: self.frame.stride(),
                    },
                },
            },
        };
        let mut target = D3D12_TEXTURE_COPY_LOCATION {
            pResource: ManuallyDrop::new(Some(self.texture.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        // SAFETY: The last copy ran, the lease holds the footprint's rows,
        // and the locations drop once.
        unsafe {
            self.allocator.Reset()?;
            self.commands.Reset(&self.allocator, None)?;
            self.commands
                .CopyTextureRegion(&target, 0, 0, 0, &source, None);
            ManuallyDrop::drop(&mut source.pResource);
            ManuallyDrop::drop(&mut target.pResource);
            self.commands.Close()
        }
    }
}
