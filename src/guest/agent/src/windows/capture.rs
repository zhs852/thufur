//! Window capture: a thread copies the frames of each window it is given, for
//! seamless mode or a single look, from Windows.Graphics.Capture into a shared
//! texture on the guest's GPU, and has the display driver show that texture as
//! a window head, so the host shows the window apart from what covers it. No
//! pixels leave the GPU, and it holds no device while it captures nothing. A
//! window this cannot capture stays a crop of its head.
use super::seamless::{Target, visible_frame};
use std::{
    collections::HashMap,
    ffi::c_void,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{Condvar, Mutex, MutexGuard, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Graphics::{
        Capture::{
            Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureDirtyRegionMode,
            GraphicsCaptureItem, GraphicsCaptureSession,
        },
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Wdk::Graphics::Direct3D::{
        D3DDDI_OPENALLOCATIONINFO2, D3DKMT_CLOSEADAPTER, D3DKMT_CREATEDEVICE, D3DKMT_DESTROYDEVICE,
        D3DKMT_ESCAPE, D3DKMT_ESCAPE_DRIVERPRIVATE, D3DKMT_OPENADAPTERFROMLUID,
        D3DKMT_OPENRESOURCEFROMNTHANDLE, D3DKMT_QUERYRESOURCEINFOFROMNTHANDLE, D3DKMTCloseAdapter,
        D3DKMTCreateDevice, D3DKMTDestroyDevice, D3DKMTEscape, D3DKMTOpenAdapterFromLuid,
        D3DKMTOpenResourceFromNtHandle, D3DKMTQueryResourceInfoFromNtHandle,
    },
    Win32::{
        Foundation::{CloseHandle, HANDLE, HMODULE, HWND, LUID, RECT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
                D3D11_CONTEXT_TYPE_ALL, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
                ID3D11DeviceContext3, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIDevice, IDXGIResource1,
            },
        },
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx},
            Threading::{CreateEventW, ResetEvent, WaitForSingleObject},
            WinRT::{
                Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
                Graphics::Capture::IGraphicsCaptureItemInterop,
            },
        },
        UI::WindowsAndMessaging::GetWindowRect,
    },
    core::{Interface, Result, factory},
};

/// The window heads, as the display driver numbers them.
const HEADS: std::ops::Range<u32> = 8..16;
/// What the driver takes to show a device's texture as a head.
const REQUEST: u32 = u32::from_le_bytes(*b"ThWn");
/// How many milliseconds frames' copies may take before their heads show them anyway.
const COPY_WAIT: u32 = 50;

/// How long after a window's capture first fails it is tried again, twice as
/// long each time after, and how often.
const RETRY: Duration = Duration::from_millis(500);
const RETRIES: u32 = 4;

/// What the capture thread published last, which the list reads each time it
/// is made: the window heads' owners, and the windows Windows will not
/// capture while they are wanted.
struct Published {
    shown: Option<HashMap<u64, u32>>,
    refused: Vec<u64>,
}

static PUBLISHED: Mutex<Published> = Mutex::new(Published {
    shown: None,
    refused: Vec::new(),
});
/// Notified as the capture thread publishes.
static PUBLISHING: Condvar = Condvar::new();

fn published() -> MutexGuard<'static, Published> {
    PUBLISHED.lock().unwrap_or_else(|p| p.into_inner())
}

impl Published {
    fn head(&self, id: u64) -> Option<u32> {
        self.shown.as_ref()?.get(&id).copied()
    }
}
static WAKE: OnceLock<Mutex<mpsc::Sender<Wake>>> = OnceLock::new();

enum Wake {
    /// The windows to capture from now on, front-most first.
    Targets(Vec<Target>),
    /// A window has a new frame.
    Frame,
}

pub(crate) fn surface(id: u64) -> Option<u32> {
    published().head(id)
}

pub(crate) fn refused(id: u64) -> bool {
    published().refused.contains(&id)
}

/// Waits up to `limit` for window `id` to show on a head, which it never does
/// once refused.
pub(crate) fn shown(id: u64, limit: Duration) -> Option<u32> {
    let waiting = |p: &mut Published| p.head(id).is_none() && !p.refused.contains(&id);
    let (published, _) = PUBLISHING
        .wait_timeout_while(published(), limit, waiting)
        .unwrap_or_else(|p| p.into_inner());
    published.head(id)
}

/// Waits up to `limit` until no window shows on a head.
pub(crate) fn released(limit: Duration) {
    let showing = |p: &mut Published| p.shown.as_ref().is_some_and(|shown| !shown.is_empty());
    let _ = PUBLISHING.wait_timeout_while(published(), limit, showing);
}

pub(crate) fn supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// Captures these windows from now on, and no others.
pub(crate) fn want(targets: Vec<Target>) {
    if let Some(wake) = WAKE.get() {
        let wake = wake.lock().unwrap_or_else(|p| p.into_inner());
        let _ = wake.send(Wake::Targets(targets));
    }
}

/// Starts the capture thread, if this Windows can capture windows.
pub(crate) fn start() {
    if !supported() {
        return;
    }
    let (sender, wakes) = mpsc::channel();
    let _ = WAKE.set(Mutex::new(sender.clone()));
    let _ = thread::Builder::new()
        .name("capture".into())
        .spawn(move || run(&wakes, &sender));
}

/// A window whose capture failed, and has not shown a frame since.
#[derive(Default)]
struct Refusal {
    failures: u32,
    /// When to try again, unless it failed too often.
    retry: Option<Instant>,
}

impl Refusal {
    fn fail(&mut self) {
        self.retry =
            (self.failures < RETRIES).then(|| Instant::now() + RETRY * 2u32.pow(self.failures));
        self.failures += 1;
    }

    fn due(&self) -> bool {
        self.retry.is_some_and(|retry| retry <= Instant::now())
    }
}

fn run(wakes: &mpsc::Receiver<Wake>, sender: &mpsc::Sender<Wake>) {
    // SAFETY: Joining the multithreaded apartment for WinRT on this thread.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let mut gpu: Option<Gpu> = None;
    let mut captures: HashMap<u64, Capture> = HashMap::new();
    let mut refused: HashMap<u64, Refusal> = HashMap::new();
    let mut chosen: Vec<Target> = Vec::new();
    let mut retry: Option<Instant> = None;
    loop {
        // `sender` keeps the channel open, so only a retry ends the wait empty.
        let wake = match retry {
            Some(retry) => wakes
                .recv_timeout(retry.saturating_duration_since(Instant::now()))
                .ok(),
            None => wakes.recv().ok(),
        };
        let mut changed = wake.is_none();
        for wake in wake.into_iter().chain(wakes.try_iter()) {
            if let Wake::Targets(targets) = wake {
                chosen = targets;
                changed = true;
            }
        }
        // Once the device is lost, every window starts over on a new one.
        if gpu.as_ref().is_some_and(Gpu::lost) {
            captures.clear();
            refused.clear();
            gpu = None;
            changed = true;
        }
        if changed {
            // The first windows take the heads, and those tried again only
            // what is left, so none of them costs another its picture.
            let mut front = chosen.clone();
            front.retain(|target| refused.get(&target.id).is_none_or(Refusal::due));
            front.sort_by_key(|target| refused.contains_key(&target.id));
            front.truncate(HEADS.len());
            captures.retain(|id, capture| {
                front
                    .iter()
                    .any(|target| target.id == *id && target.hosted == capture.hosted)
            });
            refused.retain(|id, _| chosen.iter().any(|target| target.id == *id));
            if front.is_empty() {
                gpu = None;
            }
            if gpu.is_none() && !front.is_empty() {
                gpu = Gpu::new().ok();
            }
            if let Some(gpu) = &gpu {
                for target in front {
                    let id = target.id;
                    if captures.contains_key(&id) {
                        continue;
                    }
                    let free = HEADS
                        .clone()
                        .find(|head| captures.values().all(|capture| capture.head.head != *head));
                    let Some(head) = free else { break };
                    match Capture::new(gpu, target, head, sender) {
                        Ok(capture) => {
                            captures.insert(id, capture);
                        }
                        Err(_) => refused.entry(id).or_default().fail(),
                    }
                }
            }
        }
        if let Some(gpu) = &gpu {
            let mut failed = Vec::new();
            let mut copied = false;
            for (id, capture) in &mut captures {
                match capture.copy(gpu) {
                    Ok(frame) => copied |= frame,
                    Err(_) => failed.push(*id),
                }
            }
            // One wait covers every window's copy, and a head shows its
            // picture only once the copy has run.
            if copied {
                gpu.finish();
            }
            for (id, capture) in &mut captures {
                if capture.show().is_err() {
                    failed.push(*id);
                }
            }
            for id in failed {
                captures.remove(&id);
                refused.entry(id).or_default().fail();
            }
            // A device lost here starts over at once: no frame would wake this.
            if gpu.lost() {
                let _ = sender.send(Wake::Frame);
            }
        }
        let shown: HashMap<u64, u32> = captures
            .iter()
            .filter(|(_, capture)| capture.showing)
            .map(|(id, capture)| (*id, capture.head.head))
            .collect();
        refused.retain(|id, _| !shown.contains_key(id));
        // One due already waits for a head, which only new targets free.
        let now = Instant::now();
        retry = refused
            .values()
            .filter_map(|r| r.retry)
            .filter(|retry| *retry > now)
            .min();
        *published() = Published {
            shown: Some(shown),
            refused: refused.keys().copied().collect(),
        };
        PUBLISHING.notify_all();
    }
}

/// The GPU the windows' frames are copied on.
struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext3,
    winrt: IDirect3DDevice,
    interop: IGraphicsCaptureItemInterop,
    luid: LUID,
    /// Set once the commands [`Gpu::finish`] waits for have run.
    done: OwnedHandle,
}

impl Gpu {
    fn new() -> Result<Self> {
        let (mut device, mut context) = (None, None);
        // SAFETY: Out values for a new device.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device: ID3D11Device = device.ok_or_else(windows::core::Error::empty)?;
        let context = context.ok_or_else(windows::core::Error::empty)?.cast()?;
        let dxgi: IDXGIDevice = device.cast()?;
        // SAFETY: Live objects, whose new references are returned.
        let (luid, winrt, done) = unsafe {
            let luid = dxgi.GetAdapter()?.GetDesc()?.AdapterLuid;
            let winrt = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
            let done = CreateEventW(None, false, false, None)?;
            (luid, winrt, OwnedHandle::from_raw_handle(done.0))
        };
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        Ok(Self {
            device,
            context,
            winrt,
            interop,
            luid,
            done,
        })
    }

    /// Whether Windows took the device away, which it never gives back.
    fn lost(&self) -> bool {
        // SAFETY: A query on a live device.
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }

    /// Waits until the commands so far have run, so a head shows what they
    /// wrote.
    fn finish(&self) {
        let done = HANDLE(self.done.as_raw_handle());
        // SAFETY: An event that outlives the calls, on this thread's context.
        unsafe {
            // A copy that outlasted its wait may have set it since.
            let _ = ResetEvent(done);
            self.context.Flush1(D3D11_CONTEXT_TYPE_ALL, Some(done));
            WaitForSingleObject(done, COPY_WAIT);
        }
    }
}

/// A kernel device with a shared texture opened on it, which the display
/// driver can show as a head; its private requests name no handle.
struct Head {
    adapter: u32,
    device: u32,
    head: u32,
    shown: bool,
}

impl Head {
    fn new(luid: LUID, head: u32) -> Result<Self> {
        let mut open = D3DKMT_OPENADAPTERFROMLUID {
            AdapterLuid: luid,
            ..Default::default()
        };
        // SAFETY: In and out structures of the calls' types.
        unsafe {
            D3DKMTOpenAdapterFromLuid(&mut open).ok()?;
            let mut create = D3DKMT_CREATEDEVICE::default();
            create.Anonymous.hAdapter = open.hAdapter;
            if let Err(error) = D3DKMTCreateDevice(&mut create).ok() {
                let close = D3DKMT_CLOSEADAPTER {
                    hAdapter: open.hAdapter,
                };
                let _ = D3DKMTCloseAdapter(&close);
                return Err(error);
            }
            Ok(Self {
                adapter: open.hAdapter,
                device: create.hDevice,
                head,
                shown: false,
            })
        }
    }

    /// Opens the texture a shared handle names on this head's device.
    fn open(&self, shared: HANDLE) -> Result<()> {
        let mut info = D3DKMT_QUERYRESOURCEINFOFROMNTHANDLE {
            hDevice: self.device,
            hNtHandle: shared,
            ..Default::default()
        };
        // SAFETY: The query and open fill buffers of the sizes the query gave.
        unsafe {
            D3DKMTQueryResourceInfoFromNtHandle(&mut info).ok()?;
            let mut allocations =
                vec![D3DDDI_OPENALLOCATIONINFO2::default(); info.NumAllocations as usize];
            let mut runtime = vec![0u8; info.PrivateRuntimeDataSize as usize];
            let mut resource = vec![0u8; info.ResourcePrivateDriverDataSize as usize];
            let mut driver = vec![0u8; info.TotalPrivateDriverDataSize as usize];
            let mut open = D3DKMT_OPENRESOURCEFROMNTHANDLE {
                hDevice: self.device,
                hNtHandle: shared,
                NumAllocations: info.NumAllocations,
                pOpenAllocationInfo2: allocations.as_mut_ptr(),
                PrivateRuntimeDataSize: info.PrivateRuntimeDataSize,
                pPrivateRuntimeData: runtime.as_mut_ptr().cast::<c_void>(),
                ResourcePrivateDriverDataSize: info.ResourcePrivateDriverDataSize,
                pResourcePrivateDriverData: resource.as_mut_ptr().cast::<c_void>(),
                TotalPrivateDriverDataBufferSize: info.TotalPrivateDriverDataSize,
                pTotalPrivateDriverDataBuffer: driver.as_mut_ptr().cast::<c_void>(),
                ..Default::default()
            };
            D3DKMTOpenResourceFromNtHandle(&mut open).ok()
        }
    }

    fn request(&mut self, show: bool) -> Result<()> {
        let mut data = [0u8; 12];
        data[..4].copy_from_slice(&REQUEST.to_le_bytes());
        data[4..8].copy_from_slice(&self.head.to_le_bytes());
        data[8..].copy_from_slice(&u32::from(show).to_le_bytes());
        let escape = D3DKMT_ESCAPE {
            hAdapter: self.adapter,
            hDevice: self.device,
            Type: D3DKMT_ESCAPE_DRIVERPRIVATE,
            pPrivateDriverData: data.as_mut_ptr().cast(),
            PrivateDriverDataSize: data.len() as u32,
            ..Default::default()
        };
        // SAFETY: A private buffer that outlives the call.
        unsafe { D3DKMTEscape(&escape).ok()? };
        self.shown = show;
        Ok(())
    }
}

impl Drop for Head {
    fn drop(&mut self) {
        if self.shown {
            let _ = self.request(false);
        }
        // SAFETY: This head's own device and adapter, closed once. Destroying
        // the device closes what was opened on it.
        unsafe {
            let destroy = D3DKMT_DESTROYDEVICE {
                hDevice: self.device,
            };
            let _ = D3DKMTDestroyDevice(&destroy);
            let close = D3DKMT_CLOSEADAPTER {
                hAdapter: self.adapter,
            };
            let _ = D3DKMTCloseAdapter(&close);
        }
    }
}

/// Whether a frame may hold a change: one Windows reports no dirty region
/// for holds none, and a build that reports none may hold any.
fn dirty(frame: &Direct3D11CaptureFrame) -> bool {
    frame
        .DirtyRegions()
        .and_then(|regions| regions.Size())
        .ok()
        .is_none_or(|count| count != 0)
}

/// A window's whole rectangle, with the invisible borders a sizable one has,
/// and its visible frame.
fn frames(window: HWND) -> Option<(RECT, RECT)> {
    let mut outer = RECT::default();
    // SAFETY: The window's rectangle into a RECT.
    unsafe { GetWindowRect(window, &mut outer) }.ok()?;
    Some((outer, visible_frame(window)?))
}

/// The invisible borders at a window's left and top.
fn borders(window: HWND) -> Option<(i32, i32)> {
    let (outer, visible) = frames(window)?;
    Some((visible.left - outer.left, visible.top - outer.top))
}

/// The part of a captured frame the window shows. Some builds of Windows
/// frame a window by its whole rectangle, while the host shows its visible
/// frame; a frame of any other size is shown whole.
fn shown_part(window: HWND, content: SizeInt32) -> RECT {
    let whole = RECT {
        right: content.Width,
        bottom: content.Height,
        ..Default::default()
    };
    let (outer, visible) = frames(window)
        .filter(|(outer, _)| {
            outer.right - outer.left == content.Width && outer.bottom - outer.top == content.Height
        })
        .unwrap_or((whole, whole));
    RECT {
        left: (visible.left - outer.left).clamp(0, content.Width),
        top: (visible.top - outer.top).clamp(0, content.Height),
        right: (visible.right - outer.left).clamp(0, content.Width),
        bottom: (visible.bottom - outer.top).clamp(0, content.Height),
    }
}

/// The frames Windows captures of a window.
struct Stream {
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    /// The frames' size, for which the pool was made.
    size: SizeInt32,
    /// The window's borders as this began. Windows places the window in every
    /// frame by them, so it shifts once they change, as maximizing does.
    borders: Option<(i32, i32)>,
}

impl Stream {
    fn new(gpu: &Gpu, window: HWND, wake: &mpsc::Sender<Wake>) -> Result<Self> {
        let borders = borders(window);
        // SAFETY: A window handle, which the call checks.
        let item: GraphicsCaptureItem = unsafe { gpu.interop.CreateForWindow(window)? };
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &gpu.winrt,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;
        let wake = wake.clone();
        pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
            let _ = wake.send(Wake::Frame);
            Ok(())
        }))?;
        let session = pool.CreateCaptureSession(&item)?;
        // The host's pointer shows, and the frame is the window's own.
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetIsBorderRequired(false);
        // Windows 11 24H2 and later say what changed, so a frame that
        // changed nothing is skipped; earlier builds copy every frame.
        let _ = session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportOnly);
        // They also hold frames to 60 a second unless told otherwise: 1 ms, in
        // units of 100 ns, leaves their pace to the display.
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
        let stream = Self {
            _item: item,
            pool,
            session,
            size,
            borders,
        };
        stream.session.StartCapture()?;
        Ok(stream)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.pool.Close();
        // Windows may never return from closing a session whose window is
        // closing, so this leaves it to a thread of its own.
        let session = self.session.clone();
        thread::spawn(move || session.Close());
    }
}

struct Capture {
    /// Whether the window's content had joined it when this began.
    hosted: bool,
    window: HWND,
    wake: mpsc::Sender<Wake>,
    stream: Stream,
    head: Head,
    /// The texture a head shows, the size it was made for.
    texture: Option<ID3D11Texture2D>,
    shown: SizeInt32,
    /// Whether the newest copy filled the texture.
    whole: bool,
    /// A copied frame waits for its copy to run.
    pending: bool,
    showing: bool,
}

impl Capture {
    fn new(gpu: &Gpu, target: Target, head: u32, wake: &mpsc::Sender<Wake>) -> Result<Self> {
        let window = HWND(target.id as usize as *mut c_void);
        Ok(Self {
            hosted: target.hosted,
            window,
            wake: wake.clone(),
            head: Head::new(gpu.luid, head)?,
            stream: Stream::new(gpu, window, wake)?,
            texture: None,
            shown: SizeInt32::default(),
            whole: false,
            pending: false,
            showing: false,
        })
    }

    /// A shared texture of `size` on a new kernel device for this head.
    fn texture(&mut self, gpu: &Gpu, size: SizeInt32) -> Result<()> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.Width as u32,
            Height: size.Height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                as u32,
        };
        let mut texture = None;
        // SAFETY: A description and an out value; the handle is closed once
        // the kernel device holds the texture.
        unsafe {
            gpu.device
                .CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture: ID3D11Texture2D = texture.ok_or_else(windows::core::Error::empty)?;
            let resource: IDXGIResource1 = texture.cast()?;
            let shared = resource.CreateSharedHandle(
                None,
                (DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE).0,
                None,
            )?;
            // A head's device holds one texture, so a new size takes a new
            // device.
            let number = self.head.head;
            self.head = Head::new(gpu.luid, number)?;
            let opened = self.head.open(shared);
            let _ = CloseHandle(shared);
            opened?;
            self.texture = Some(texture);
        }
        self.shown = size;
        Ok(())
    }

    /// Copies the window's newest frame, if it has one, to its texture, and
    /// says whether it did.
    fn copy(&mut self, gpu: &Gpu) -> Result<bool> {
        // Windows sends every window a frame whenever anything on the
        // desktop changes; only one with a change of its own is copied where
        // Windows says which changed, as from 24H2.
        let (mut newest, mut changed) = (None, false);
        while let Ok(frame) = self.stream.pool.TryGetNextFrame() {
            changed |= dirty(&frame);
            newest = Some(frame);
        }
        let Some(frame) = newest else {
            return Ok(false);
        };
        if borders(self.window) != self.stream.borders {
            self.stream = Stream::new(gpu, self.window, &self.wake)?;
            self.whole = false;
            return Ok(false);
        }
        if !changed && self.whole {
            frame.Close()?;
            return Ok(false);
        }
        let size = frame.ContentSize()?;
        if size.Width <= 0 || size.Height <= 0 {
            return Ok(false);
        }
        if size != self.stream.size {
            self.stream.pool.Recreate(
                &gpu.winrt,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )?;
            self.stream.size = size;
        }
        let part = shown_part(self.window, size);
        let shown = SizeInt32 {
            Width: part.right - part.left,
            Height: part.bottom - part.top,
        };
        if shown.Width <= 0 || shown.Height <= 0 {
            frame.Close()?;
            return Ok(false);
        }
        if shown != self.shown || self.texture.is_none() {
            self.texture(gpu, shown)?;
        }
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: The frame's own texture, alive while the frame is.
        let source: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let target = self
            .texture
            .as_ref()
            .ok_or_else(windows::core::Error::empty)?;
        let mut held = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: An output of the description's type.
        unsafe { source.GetDesc(&mut held) };
        // A frame made before the pool's new size holds only the old one, and
        // the next fills the rest whether or not Windows calls it a change.
        self.whole = held.Width >= part.right as u32 && held.Height >= part.bottom as u32;
        let region = D3D11_BOX {
            left: part.left as u32,
            top: part.top as u32,
            front: 0,
            right: held.Width.min(part.right as u32),
            bottom: held.Height.min(part.bottom as u32),
            back: 1,
        };
        if region.left >= region.right || region.top >= region.bottom {
            frame.Close()?;
            return Ok(false);
        }
        // SAFETY: Two live textures of one format, with the region inside both.
        unsafe {
            gpu.context
                .CopySubresourceRegion(target, 0, 0, 0, 0, &source, 0, Some(&region));
        }
        frame.Close()?;
        self.pending = true;
        Ok(true)
    }

    fn show(&mut self) -> Result<()> {
        if std::mem::take(&mut self.pending) {
            self.head.request(true)?;
            self.showing = true;
        }
        Ok(())
    }
}
