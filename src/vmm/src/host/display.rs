//! The sender of the display's leases. Each display head's picture, with
//! its cursor composed in, fills one of four shared surfaces the head
//! rotates, with the damage since that surface last went out. A window holds
//! the picture it shows and the one before, which the window server may still
//! read, and the manager holds its newest until the window takes it; the
//! fourth lets the next picture start meanwhile, so the device never waits
//! for the window's turn. For the manager a picture travels in the host's
//! [`Transport`] and returns after the manager's last reader; for a window in
//! this process it stays out for at least two pictures and until the
//! window drops its last reference. The guest's pointer also goes on its
//! own, as an image with its hot spot and visibility, for a host that shows
//! it as its own pointer.
//!
//! A host's module gives the lease's memory, a `Surface` the GPU, the CPU
//! and the manager share (`new`, `name`, `locked`, its width and height),
//! and its [`Transport`] to the manager, which `HostTransport` names: on
//! macOS, IOSurfaces over Mach. Other hosts share memory over a local socket.
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::{HostTransport, Surface};
#[cfg(target_os = "macos")]
mod mach;
#[cfg(target_os = "linux")]
mod memfd;

use crate::{
    Result,
    report::{self, Source},
};
#[cfg(target_os = "macos")]
use mach::{Mach as HostTransport, Surface};
#[cfg(target_os = "linux")]
use memfd::{Socket as HostTransport, Surface};
use std::{
    ffi::c_void,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub use thufur_vmm_protocol::display::HEADS;
use thufur_vmm_protocol::display::{BUFFERS, MAX_DIMENSION, MAX_POINTER};

/// A lease as the graphics device names it: its `IOSurfaceRef` on macOS,
/// its BGRA image elsewhere.
type Ref = *const c_void;

#[derive(Clone, Copy)]
enum Lock {
    Read,
    Write,
}

/// One head's picture: rows of x8r8g8b8 pixels, black without any, and its
/// cursor if shown.
pub struct Picture<'a> {
    pub pixels: Option<&'a [u8]>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub x: i32,
    pub y: i32,
    pub primary: bool,
    /// The guest turned the head off, so it shows black as a monitor
    /// without a signal would, not as a black picture.
    pub off: bool,
    pub cursor: Option<Cursor<'a>>,
}

/// A cursor image at its top-left corner: premultiplied ARGB words, or
/// canonical masked pixels for an XOR cursor, whose opaque pixels replace
/// and transparent ones invert.
#[derive(Clone, Copy)]
pub struct Cursor<'a> {
    pub pixels: &'a [u32],
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub xor: bool,
}

impl Cursor<'_> {
    /// Its rectangle, unless it lies wholly outside `width` × `height`.
    fn within(&self, width: u32, height: u32) -> Option<Damage> {
        let (x, y) = (i64::from(self.x), i64::from(self.y));
        let (right, bottom) = (x + i64::from(self.width), y + i64::from(self.height));
        (x < i64::from(width) && y < i64::from(height) && right > 0 && bottom > 0).then_some(
            Damage {
                x1: x,
                y1: y,
                x2: right,
                y2: bottom,
            },
        )
    }
}

/// The guest's pointer of one head, for a host that shows it as its own:
/// its image as for [`Cursor`], its hot spot, whether the guest shows it, and
/// a number that changes with the image.
pub struct Pointer<'a> {
    pub pixels: &'a [u32],
    pub width: u32,
    pub height: u32,
    pub xor: bool,
    pub hot: (u32, u32),
    pub visible: bool,
    pub shape: u64,
}

impl Pointer<'_> {
    /// The image as premultiplied BGRA words. A host pointer cannot invert
    /// what is under it, so an XOR cursor's inverting pixels turn black, with
    /// white where they meet a clear pixel, as the host's own I-beam shows.
    fn image(&self) -> Vec<u32> {
        if !self.xor {
            return self.pixels.to_vec();
        }
        let (width, height) = (self.width as usize, self.height as usize);
        let inverts = |at: usize| self.pixels[at] >> 24 == 0 && self.pixels[at] & 0xff_ffff != 0;
        let mut image: Vec<u32> = (0..self.pixels.len())
            .map(|at| match self.pixels[at] {
                pixel if pixel >> 24 != 0 => 0xff00_0000 | pixel,
                _ if inverts(at) => 0xff00_0000,
                _ => 0,
            })
            .collect();
        for y in 0..height {
            for x in 0..width {
                let at = y * width + x;
                if image[at] != 0 {
                    continue;
                }
                let near = (y.saturating_sub(1)..(y + 2).min(height)).any(|ny| {
                    (x.saturating_sub(1)..(x + 2).min(width)).any(|nx| inverts(ny * width + nx))
                });
                if near {
                    image[at] = 0xffff_ffff;
                }
            }
        }
        image
    }
}

#[derive(Clone, Copy)]
struct Damage {
    x1: i64,
    y1: i64,
    x2: i64,
    y2: i64,
}

impl Default for Damage {
    fn default() -> Self {
        Self::NONE
    }
}

impl Damage {
    const NONE: Self = Self {
        x1: i64::MAX,
        y1: i64::MAX,
        x2: i64::MIN,
        y2: i64::MIN,
    };
    const ALL: Self = Self {
        x1: i64::MIN,
        y1: i64::MIN,
        x2: i64::MAX,
        y2: i64::MAX,
    };

    fn add(&mut self, other: Self) {
        self.x1 = self.x1.min(other.x1);
        self.y1 = self.y1.min(other.y1);
        self.x2 = self.x2.max(other.x2);
        self.y2 = self.y2.max(other.y2);
    }

    fn clip(self, width: u32, height: u32) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
        let clamp = |value: i64, limit: u32| value.clamp(0, i64::from(limit)) as usize;
        let (x1, y1) = (clamp(self.x1, width), clamp(self.y1, height));
        (
            x1..clamp(self.x2, width).max(x1),
            y1..clamp(self.y2, height).max(y1),
        )
    }
}

#[cfg(not(target_os = "macos"))]
impl Surface {
    fn name(&self) -> Ref {
        (&raw const *self.image).cast()
    }

    fn locked<R>(&self, _lock: Lock, access: impl FnOnce(*mut u8, usize) -> R) -> R {
        access(self.image.pixels, self.image.stride as usize)
    }
}

// SAFETY: Local windows share read-only frames. Both CPU writers and new
// GPU leases require exclusive ownership of the slot's surface.
unsafe impl Sync for Surface {}

#[cfg(not(target_os = "macos"))]
impl Shown {
    pub fn row(&self, row: usize) -> &[[u8; 4]] {
        let image = &self.surface.image;
        assert!(row < image.height as usize);
        // SAFETY: Every row holds width BGRA pixels. The lease prevents reuse.
        unsafe {
            std::slice::from_raw_parts(
                image.pixels.add(row * image.stride as usize).cast(),
                image.width as usize,
            )
        }
    }
}

impl Surface {
    fn write<R>(&mut self, access: impl FnOnce(&mut [u8], usize) -> R) -> R {
        self.locked(Lock::Write, |base, stride| {
            // SAFETY: The whole surface is locked for this writer.
            let bytes =
                unsafe { std::slice::from_raw_parts_mut(base, stride * self.height as usize) };
            access(bytes, stride)
        })
    }

    /// The surface's pixels as tight x8r8g8b8 rows.
    fn pixels(&self) -> Vec<u32> {
        let width = self.width as usize;
        self.locked(Lock::Read, |base, stride| {
            // SAFETY: The mapping holds height rows and may have other readers.
            let bytes = unsafe { std::slice::from_raw_parts(base, stride * self.height as usize) };
            let rows = bytes.chunks(stride).map(|row| &row[..width * 4]);
            rows.flat_map(|row| {
                row.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|p| u32::from_le_bytes(*p))
            })
            .collect()
        })
    }

    /// Copies `damage` of `picture` and composes its cursor; returns the
    /// surface's row stride.
    fn fill(&mut self, picture: &Picture, damage: Damage) -> u32 {
        let size = [self.width, self.height];
        let (columns, rows) = damage.clip(self.width, self.height);
        self.write(|output, stride| {
            let bytes = columns.start * 4..columns.end * 4;
            for row in rows {
                let target = &mut output[row * stride..][bytes.clone()];
                match picture.pixels {
                    Some(pixels) => {
                        let source = &pixels[row * picture.stride as usize..][bytes.clone()];
                        target.copy_from_slice(source);
                    }
                    None => target.fill(0),
                }
            }
            if let Some(cursor) = &picture.cursor {
                if cursor.xor {
                    invert(cursor, output, size, stride);
                } else {
                    over(cursor, output, size, stride);
                }
            }
            stride as u32
        })
    }
}

fn pointer_surface(pointer: &Pointer) -> Option<SentPointer> {
    // The manager takes the images guests define, up to 256 pixels a side.
    let sides = 1..=MAX_POINTER;
    if !sides.contains(&pointer.width) || !sides.contains(&pointer.height) {
        return None;
    }
    let mut surface = Surface::new(pointer.width, pointer.height)?;
    let image = pointer.image();
    let stride = surface.write(|output, stride| {
        for (row, words) in image.chunks(pointer.width as usize).enumerate() {
            for (column, word) in words.iter().enumerate() {
                output[row * stride + column * 4..][..4].copy_from_slice(&word.to_le_bytes());
            }
        }
        stride
    });
    Some(SentPointer {
        surface,
        stride: stride as u32,
        hot: (
            pointer.hot.0.min(pointer.width - 1),
            pointer.hot.1.min(pointer.height - 1),
        ),
        shape: pointer.shape,
        visible: None,
    })
}

/// Composes a premultiplied cursor over BGRA pixels.
fn over(cursor: &Cursor, output: &mut [u8], [width, height]: [u32; 2], stride: usize) {
    let Some(within) = cursor.within(width, height) else {
        return;
    };
    let (columns, rows) = within.clip(width, height);
    for row in rows {
        for column in columns.clone() {
            let at = (row as i64 - i64::from(cursor.y)) * i64::from(cursor.width) + column as i64
                - i64::from(cursor.x);
            let pixel = cursor.pixels[at as usize].to_le_bytes();
            let target = &mut output[row * stride + column * 4..][..4];
            let keep = 255 - u32::from(pixel[3]);
            for (target, source) in target.iter_mut().zip(pixel).take(3) {
                // The kept share of the pixel below, divided by 255 rounding.
                let kept = u32::from(*target) * keep + 128;
                let kept = (kept + (kept >> 8)) >> 8;
                *target = (u32::from(source) + kept).min(255) as u8;
            }
        }
    }
}

/// Composes a canonical masked cursor onto BGRA pixels: opaque pixels
/// replace and zero-alpha pixels XOR what is under them.
fn invert(cursor: &Cursor, output: &mut [u8], [width, height]: [u32; 2], stride: usize) {
    let Some(within) = cursor.within(width, height) else {
        return;
    };
    let (columns, rows) = within.clip(width, height);
    for row in rows {
        for column in columns.clone() {
            let at = (row as i64 - i64::from(cursor.y)) * i64::from(cursor.width) + column as i64
                - i64::from(cursor.x);
            let pixel = cursor.pixels[at as usize];
            let target: &mut [u8; 4] = (&mut output[row * stride + column * 4..][..4])
                .try_into()
                .unwrap();
            let below = u32::from_le_bytes(*target);
            let value = if pixel >> 24 == 0 {
                below ^ pixel
            } else {
                pixel
            };
            *target = value.to_le_bytes();
        }
    }
}

#[derive(Default)]
struct Slot {
    surface: Option<Arc<Surface>>,
    /// The sequence it went out with while the manager holds it.
    sequence: u64,
    busy: bool,
    damage: Damage,
}

impl Slot {
    fn free(&self) -> bool {
        !self.busy
            && self
                .surface
                .as_ref()
                .is_none_or(|s| Arc::strong_count(s) == 1)
    }
}

#[derive(Default)]
struct Head {
    slots: [Slot; BUFFERS],
    dirty: bool,
    reported: bool,
    /// The slot the GPU's newest picture went out in, while the head shows
    /// leases rather than the CPU's pixels.
    leased: Option<usize>,
    /// What is composed over the lease shown changed, which only the GPU's
    /// next picture can show.
    stale: bool,
    /// The slots a window in this process shows and showed before, which it
    /// may still be compositing.
    shown: [Option<usize>; 2],
    pointer: Option<SentPointer>,
    /// The shape and visibility a window in this process last took.
    local_pointer: Option<(u64, bool)>,
}

/// A head's pointer image, its shape number, and whether the manager last
/// heard that the guest shows it; nothing when that message did not go or
/// the manager forgot it with the head.
struct SentPointer {
    surface: Surface,
    stride: u32,
    hot: (u32, u32),
    shape: u64,
    visible: Option<bool>,
}

impl Head {
    fn acquire(&mut self, width: u32, height: u32) -> Option<(usize, &mut Surface, Damage)> {
        let sides = 1..=MAX_DIMENSION;
        if !sides.contains(&width) || !sides.contains(&height) {
            return None;
        }
        let at = self.slots.iter().position(Slot::free)?;
        let slot = &mut self.slots[at];
        if slot
            .surface
            .as_ref()
            .is_none_or(|s| (s.width, s.height) != (width, height))
        {
            let Some(surface) = Surface::new(width, height) else {
                report::error(Source::Vmm, "Cannot allocate a display surface");
                return None;
            };
            slot.surface = Some(Arc::new(surface));
            slot.damage = Damage::ALL;
        }
        let surface = Arc::get_mut(slot.surface.as_mut()?)?;
        slot.busy = true;
        Some((at, surface, slot.damage))
    }

    fn slot(&self, lease: Ref) -> Option<usize> {
        let holds = |slot: &Slot| {
            let surface = slot.surface.as_ref();
            surface.is_some_and(|surface| surface.name() == lease)
        };
        self.slots.iter().position(holds)
    }
}

/// A local window holds its lease through delivery and redraw.
pub struct Shown {
    surface: Arc<Surface>,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub primary: bool,
}

/// Shows `head`'s picture in this process, or removes the head.
pub type Show = Arc<dyn Fn(u32, Option<Shown>) + Send + Sync>;

/// The guest's pointer for a window in this process: premultiplied BGRA
/// words, width × height, and its hot spot.
pub struct PointerImage<'a> {
    pub pixels: &'a [u32],
    pub width: u32,
    pub height: u32,
    pub hot: (u32, u32),
}

/// Shows `head`'s pointer as the host's in this process, or none while the
/// guest hides it.
pub type ShowPointer = Arc<dyn Fn(u32, Option<&PointerImage>) + Send + Sync>;

/// What travels with a lease: its head, size, row stride and sequence, and
/// the head's place and state, or a pointer's hot spot in `x` and `y` and
/// whether the guest shows it in `primary`.
#[derive(Default)]
struct Lease {
    head: u32,
    width: u32,
    height: u32,
    stride: u32,
    sequence: u64,
    x: i32,
    y: i32,
    primary: bool,
    off: bool,
}

#[cfg(not(target_os = "macos"))]
use thufur_vmm_protocol::display::shared::Message;
#[cfg(not(target_os = "macos"))]
impl Lease {
    fn message(&self, kind: u32) -> Message {
        Message {
            kind,
            width: self.width,
            height: self.height,
            stride: self.stride,
            sequence: self.sequence,
            head: self.head,
            x: self.x,
            y: self.y,
            primary: self.primary,
            off: self.off,
        }
    }
}

/// How leases reach the manager in another process. A frame stays with the
/// manager until the transport hears it [returned](Shared::returned); a
/// pointer image the manager keeps. Each call says whether the lease went,
/// and a transport whose receiver is gone [loses](Shared::lose) it.
trait Transport: Sized + Send + Sync {
    /// Connects to the manager's receiver registered as `service`,
    /// returning leases to `shared`.
    fn connect(service: &str, shared: Arc<Shared>) -> Result<Self>;
    fn frame(&self, surface: &Surface, lease: &Lease) -> bool;
    fn pointer(&self, surface: &Surface, lease: &Lease) -> bool;
    /// Tells the manager the lease's head is gone.
    fn removed(&self, lease: &Lease) -> bool;
}

enum Destination {
    Remote(HostTransport),
    Local { show: Show, pointer: ShowPointer },
}

struct State {
    heads: Vec<Head>,
    sequence: u64,
}

/// What a returned lease wakes to publish again.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

struct Shared {
    state: Mutex<State>,
    wake: Mutex<Option<Wake>>,
    lost: AtomicBool,
}

impl Shared {
    /// Takes back the frame the manager returned by its sequence.
    fn returned(&self, sequence: u64) {
        let mut state = self.state.lock().unwrap();
        let slots = state.heads.iter_mut().flat_map(|head| &mut head.slots);
        for slot in slots.filter(|slot| slot.busy && slot.sequence == sequence) {
            slot.busy = false;
        }
        drop(state);
        if let Some(wake) = self.wake.lock().unwrap().clone() {
            wake();
        }
    }

    fn lose(&self) {
        self.lost.store(true, Ordering::Release);
    }
}

pub struct Sender {
    destination: Destination,
    shared: Arc<Shared>,
}

fn shared() -> Arc<Shared> {
    Arc::new(Shared {
        state: Mutex::new(State {
            heads: (0..HEADS).map(|_| Head::default()).collect(),
            sequence: 0,
        }),
        wake: Mutex::default(),
        lost: AtomicBool::new(false),
    })
}

impl Sender {
    /// Hands each head's pictures to `show` and its pointer to `pointer` in
    /// this process.
    pub fn local(show: Show, pointer: ShowPointer) -> Self {
        Self {
            destination: Destination::Local { show, pointer },
            shared: shared(),
        }
    }

    pub fn connect(service: &str) -> Result<Self> {
        let shared = shared();
        let transport = HostTransport::connect(service, Arc::clone(&shared))?;
        Ok(Self {
            destination: Destination::Remote(transport),
            shared,
        })
    }

    pub fn set_wake(&self, wake: Option<Wake>) {
        *self.shared.wake.lock().unwrap() = wake;
    }

    /// Marks `width` × `height` at (`x`, `y`) of `head` for its next leases;
    /// a zero size marks all of it.
    pub fn damage(&self, head: u32, x: i64, y: i64, width: u32, height: u32) {
        let mut state = self.shared.state.lock().unwrap();
        let Some(head) = state.heads.get_mut(head as usize) else {
            return;
        };
        let damage = if width == 0 || height == 0 {
            Damage::ALL
        } else {
            Damage {
                x1: x,
                y1: y,
                x2: x + i64::from(width),
                y2: y + i64::from(height),
            }
        };
        for slot in &mut head.slots {
            slot.damage.add(damage);
        }
        head.dirty = true;
    }

    /// Marks what `index` composes over its picture changed, as its cursor
    /// showing, hiding or taking a new image: a lease the GPU filled then
    /// waits for the GPU to show the head again.
    pub fn cover_changed(&self, index: u32) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(head) = state.heads.get_mut(index as usize) {
            head.stale = head.leased.is_some();
        }
    }

    /// Sends `head`'s picture if it changed and a lease is free, or removes
    /// the head without one.
    pub fn publish(&self, index: u32, picture: Option<&Picture>) {
        if self.shared.lost.load(Ordering::Acquire) {
            return;
        }
        let mut state = self.shared.state.lock().unwrap();
        let State { heads, sequence } = &mut *state;
        let Some(head) = heads.get_mut(index as usize) else {
            return;
        };
        for slot in &mut head.slots {
            let stale = slot.surface.as_ref().is_some_and(|surface| {
                picture.is_none_or(|picture| {
                    (surface.width, surface.height) != (picture.width, picture.height)
                })
            });
            if stale && slot.free() {
                slot.surface = None;
            }
        }
        let Some(picture) = picture else {
            if head.reported {
                *sequence += 1;
                if self.removed(index, *sequence) {
                    head.reported = false;
                    if let Some(pointer) = &mut head.pointer {
                        pointer.visible = None;
                    }
                }
            }
            if let Destination::Local { .. } = self.destination {
                // A GPU pass may still be writing a different slot.
                for at in std::mem::take(&mut head.shown).into_iter().flatten() {
                    head.slots[at].busy = false;
                }
            }
            head.dirty = false;
            return;
        };
        if head.leased.is_some() || !head.dirty {
            return;
        }
        let Some((at, surface, mut damage)) = head.acquire(picture.width, picture.height) else {
            return;
        };
        // The cursor's background is restored before it is composed again.
        if let Some(region) = picture
            .cursor
            .and_then(|cursor| cursor.within(picture.width, picture.height))
        {
            damage.add(region);
        }
        let stride = surface.fill(picture, damage);
        self.deliver(index, head, sequence, at, picture, stride);
    }

    /// Tells the manager or a window in this process about `index`'s
    /// pointer when its image or whether the guest shows it changed, or
    /// when the head shows again: the manager keeps a pointer only with its
    /// head.
    pub fn pointer(&self, index: u32, pointer: &Pointer) {
        let transport = match &self.destination {
            Destination::Remote(transport) => transport,
            Destination::Local { pointer: show, .. } => {
                return self.local_pointer(index, pointer, show);
            }
        };
        if self.shared.lost.load(Ordering::Acquire) {
            return;
        }
        // A guest without an image, as after a reset, shows none.
        let defined = !pointer.pixels.is_empty();
        let visible = pointer.visible && defined;
        let mut state = self.shared.state.lock().unwrap();
        let State { heads, sequence } = &mut *state;
        let Some(head) = heads.get_mut(index as usize) else {
            return;
        };
        let sent = head
            .pointer
            .take()
            .filter(|sent| sent.shape == pointer.shape || !defined);
        let Some(mut sent) = sent.or_else(|| defined.then(|| pointer_surface(pointer)).flatten())
        else {
            return;
        };
        if head.reported && sent.visible != Some(visible) {
            *sequence += 1;
            let lease = Lease {
                head: index,
                width: sent.surface.width,
                height: sent.surface.height,
                stride: sent.stride,
                sequence: *sequence,
                x: sent.hot.0 as i32,
                y: sent.hot.1 as i32,
                primary: visible,
                off: false,
            };
            sent.visible = transport.pointer(&sent.surface, &lease).then_some(visible);
        }
        head.pointer = Some(sent);
    }

    /// Hands `index`'s pointer to a window in this process when its shape
    /// or whether the guest shows it changed.
    fn local_pointer(&self, index: u32, pointer: &Pointer, show: &ShowPointer) {
        // A guest without an image, as after a reset, shows none.
        let visible = pointer.visible && !pointer.pixels.is_empty();
        {
            let mut state = self.shared.state.lock().unwrap();
            let Some(head) = state.heads.get_mut(index as usize) else {
                return;
            };
            let taken = Some((pointer.shape, visible));
            if head.local_pointer == taken {
                return;
            }
            head.local_pointer = taken;
        }
        if !visible {
            return show(index, None);
        }
        let image = pointer.image();
        show(
            index,
            Some(&PointerImage {
                pixels: &image,
                width: pointer.width,
                height: pointer.height,
                hot: pointer.hot,
            }),
        );
    }

    /// Lends a free surface of this size for the GPU to fill for `index`; none
    /// while every surface is out. It comes back with [`Sender::lease_publish`]
    /// or [`Sender::lease_return`].
    pub fn lease(&self, index: u32, width: u32, height: u32) -> Option<Ref> {
        let mut state = self.shared.state.lock().unwrap();
        let head = state.heads.get_mut(index as usize)?;
        let (_, surface, _) = head.acquire(width, height)?;
        Some(surface.name())
    }

    /// Takes back a lease with nothing shown.
    pub fn lease_return(&self, index: u32, lease: Ref) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(head) = state.heads.get_mut(index as usize)
            && let Some(at) = head.slot(lease)
        {
            head.slots[at].busy = false;
        }
    }

    /// Sends a lease the GPU filled, with `picture`'s cursor composed in; the
    /// picture has no pixels of its own.
    pub fn lease_publish(&self, index: u32, lease: Ref, picture: &Picture) {
        if self.shared.lost.load(Ordering::Acquire) {
            return;
        }
        let mut state = self.shared.state.lock().unwrap();
        let State { heads, sequence } = &mut *state;
        let Some(head) = heads.get_mut(index as usize) else {
            return;
        };
        let Some(at) = head.slot(lease) else {
            return;
        };
        let Some(surface) = head.slots[at].surface.as_mut().and_then(Arc::get_mut) else {
            return;
        };
        let stride = surface.fill(picture, Damage::NONE);
        for slot in &mut head.slots {
            slot.damage = Damage::ALL;
        }
        head.slots[at].damage = Damage::NONE;
        head.dirty = true;
        head.leased = Some(at);
        head.stale = false;
        self.deliver(index, head, sequence, at, picture, stride);
    }

    pub fn leave_lease(&self, index: u32) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(head) = state.heads.get_mut(index as usize) {
            head.leased = None;
            head.stale = false;
        }
    }

    /// Whether `index` shows a lease that a change composed over it, as its
    /// cursor's, has outdated: the GPU has to show the head again.
    pub fn stale(&self, index: u32) -> bool {
        let state = self.shared.state.lock().unwrap();
        state
            .heads
            .get(index as usize)
            .is_some_and(|head| head.stale)
    }

    /// The pixels of the newest lease `index` showed, while it shows leases.
    pub fn leased_frame(&self, index: u32) -> Option<(u32, u32, Vec<u32>)> {
        let state = self.shared.state.lock().unwrap();
        let head = state.heads.get(index as usize)?;
        let surface = head.slots[head.leased?].surface.as_ref()?;
        Some((surface.width, surface.height, surface.pixels()))
    }

    fn deliver(
        &self,
        index: u32,
        head: &mut Head,
        sequence: &mut u64,
        at: usize,
        picture: &Picture,
        stride: u32,
    ) {
        let slot = &mut head.slots[at];
        let surface = slot.surface.as_ref().expect("a filled surface");
        *sequence += 1;
        let transport = match &self.destination {
            Destination::Remote(transport) => transport,
            Destination::Local { show, .. } => {
                show(
                    index,
                    Some(Shown {
                        surface: Arc::clone(surface),
                        width: surface.width,
                        height: surface.height,
                        x: picture.x,
                        y: picture.y,
                        primary: picture.primary,
                    }),
                );
                slot.damage = Damage::NONE;
                let [current, previous] = head.shown;
                if let Some(old) = previous.filter(|&old| old != at) {
                    head.slots[old].busy = false;
                }
                head.shown = [Some(at), current];
                head.reported = true;
                head.dirty = false;
                return;
            }
        };
        let lease = Lease {
            head: index,
            width: surface.width,
            height: surface.height,
            stride,
            sequence: *sequence,
            x: picture.x,
            y: picture.y,
            primary: picture.primary,
            off: picture.off,
        };
        slot.sequence = *sequence;
        if transport.frame(surface, &lease) {
            head.reported = true;
            slot.damage = Damage::NONE;
            head.dirty = false;
        } else {
            slot.sequence = 0;
            slot.busy = false;
        }
    }

    /// Tells the manager `head` is gone; false when the message did not go.
    fn removed(&self, head: u32, sequence: u64) -> bool {
        match &self.destination {
            Destination::Remote(transport) => transport.removed(&Lease {
                head,
                sequence,
                ..Lease::default()
            }),
            Destination::Local { show, .. } => {
                show(head, None);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An XOR cursor clipped at the left and bottom edges replaces with its
    /// opaque pixels, inverts with the others and leaves row padding alone.
    #[test]
    fn xor_cursors_clip_and_keep_padding() {
        let cursor = [
            0xff00_0000,
            0xffff_ffff,
            0,
            0x00ff_ffff,
            0xffff_ffff,
            0,
            0x00ff_ffff,
            0xff00_0000,
            0xff00_0000,
            0xff00_0000,
        ];
        let mut output = [0xa5; 48];
        for row in output.as_chunks_mut::<16>().0 {
            for pixel in row[..12].as_chunks_mut::<4>().0 {
                pixel.copy_from_slice(&0xff12_3456u32.to_le_bytes());
            }
        }
        let cursor = Cursor {
            pixels: &cursor,
            width: 5,
            height: 2,
            x: -1,
            y: 1,
            xor: true,
        };
        invert(&cursor, &mut output, [3, 3], 16);
        let expected = [
            0xff12_3456u32,
            0xff12_3456,
            0xff12_3456,
            0xa5a5_a5a5,
            0xffff_ffff,
            0xff12_3456,
            0xffed_cba9,
            0xa5a5_a5a5,
            0xffed_cba9,
            0xff00_0000,
            0xff00_0000,
            0xa5a5_a5a5,
        ];
        let expected: Vec<u8> = expected.into_iter().flat_map(u32::to_le_bytes).collect();
        assert_eq!(output.as_slice(), expected);
    }

    /// A lease the GPU filled goes stale when what is composed over it
    /// changes, not with damage alone, until the GPU's next picture or the
    /// CPU's pixels show the head.
    #[test]
    fn leases_go_stale_with_what_covers_them() {
        let sender = Sender::local(Arc::new(|_, _| {}), Arc::new(|_, _| {}));
        let picture = Picture {
            pixels: None,
            width: 4,
            height: 2,
            stride: 16,
            x: 0,
            y: 0,
            primary: true,
            off: false,
            cursor: None,
        };
        let show = |sender: &Sender| {
            let lease = sender.lease(0, 4, 2).expect("a free lease");
            sender.lease_publish(0, lease, &picture);
        };
        sender.cover_changed(0);
        assert!(!sender.stale(0));
        show(&sender);
        sender.damage(0, 1, 0, 2, 1);
        assert!(!sender.stale(0));
        sender.cover_changed(0);
        assert!(sender.stale(0));
        show(&sender);
        assert!(!sender.stale(0));
        sender.cover_changed(0);
        sender.leave_lease(0);
        assert!(!sender.stale(0));
    }
}
