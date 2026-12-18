//! Scanout leases as a display receiver would treat them: three surfaces a
//! head, the newest published one kept until a newer one replaces it.
use std::ffi::c_void;

#[cfg(target_os = "macos")]
mod iosurface;
#[cfg(target_os = "linux")]
mod memfd;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "macos")]
use iosurface::Surface;
#[cfg(target_os = "linux")]
use memfd::Surface;
#[cfg(windows)]
use windows::Surface;

type Ref = *const c_void;

const BUFFERS: usize = 3;

struct Lease {
    surface: Surface,
    width: u32,
    height: u32,
    /// Lent, or held as shown.
    out: bool,
}

impl Lease {
    /// A free lease of a new BGRA surface.
    fn new(width: u32, height: u32) -> Option<Self> {
        Some(Self {
            surface: Surface::new(width, height)?,
            width,
            height,
            out: false,
        })
    }

    /// The surface as the device names it.
    fn name(&self) -> Ref {
        self.surface.name()
    }

    /// The pixels as tight x8r8g8b8 rows.
    fn pixels(&self) -> Vec<u32> {
        self.surface.pixels(self.width, self.height)
    }
}

#[derive(Default)]
struct Head {
    leases: Vec<Lease>,
    /// The newest published lease, while the head shows leases.
    newest: Option<Ref>,
}

impl Head {
    fn find(&mut self, surface: Ref) -> Option<&mut Lease> {
        self.leases.iter_mut().find(|lease| lease.name() == surface)
    }
}

#[derive(Default)]
pub struct Leases {
    heads: Vec<Head>,
}

// SAFETY: A lent surface is usable from any thread, and the device only
// fills a lease between its acquire and its publish or release.
unsafe impl Send for Leases {}

impl Leases {
    fn head(&mut self, index: u32) -> &mut Head {
        let index = index as usize;
        if self.heads.len() <= index {
            self.heads.resize_with(index + 1, Head::default);
        }
        &mut self.heads[index]
    }

    pub fn acquire(&mut self, index: u32, width: u32, height: u32) -> Option<Ref> {
        let head = self.head(index);
        head.leases
            .retain(|lease| lease.out || (lease.width, lease.height) == (width, height));
        let at = match head.leases.iter().position(|lease| !lease.out) {
            Some(at) => at,
            None if head.leases.len() < BUFFERS => {
                head.leases.push(Lease::new(width, height)?);
                head.leases.len() - 1
            }
            None => return None,
        };
        head.leases[at].out = true;
        Some(head.leases[at].name())
    }

    pub fn publish(&mut self, index: u32, lease: *const c_void) {
        let head = self.head(index);
        if let Some(previous) = head.newest.replace(lease)
            && previous != lease
            && let Some(old) = head.find(previous)
        {
            old.out = false;
        }
    }

    pub fn release(&mut self, index: u32, lease: *const c_void) {
        if let Some(lease) = self.head(index).find(lease) {
            lease.out = false;
        }
    }

    /// The head goes back to the device's pixels.
    pub fn leave(&mut self, index: u32) {
        let head = self.head(index);
        if let Some(newest) = head.newest.take()
            && let Some(lease) = head.find(newest)
        {
            lease.out = false;
        }
    }

    /// The newest lease's picture as RGB rows, while the head shows leases.
    pub fn frame(&self, index: u32) -> Option<(u32, u32, Vec<u8>)> {
        let head = self.heads.get(index as usize)?;
        let newest = head.newest?;
        let lease = head.leases.iter().find(|lease| lease.name() == newest)?;
        let rgb = lease
            .pixels()
            .iter()
            .flat_map(|pixel| [(pixel >> 16) as u8, (pixel >> 8) as u8, *pixel as u8])
            .collect();
        Some((lease.width, lease.height, rgb))
    }
}
