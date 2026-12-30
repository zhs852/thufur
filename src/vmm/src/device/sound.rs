pub mod ac97;
pub mod es1371;
pub mod hda;

use super::{Paced, Wake};
use crate::host::audio::Ring;
use std::sync::Arc;

pub trait SoundCard: Paced {
    fn outputs(&self) -> Vec<Arc<Ring>>;
}

impl SoundCard for hda::Hda {
    fn outputs(&self) -> Vec<Arc<Ring>> {
        vec![self.output()]
    }
}

impl SoundCard for ac97::Ac97 {
    fn outputs(&self) -> Vec<Arc<Ring>> {
        vec![self.output()]
    }
}

impl SoundCard for es1371::Es1371 {
    fn outputs(&self) -> Vec<Arc<Ring>> {
        es1371::Es1371::outputs(self).into()
    }
}

impl Paced for hda::Hda {
    fn advance(&self) -> bool {
        hda::Hda::advance(self)
    }

    fn wake(&self) -> Option<&Wake> {
        Some(hda::Hda::wake(self))
    }
}

impl Paced for ac97::Ac97 {
    fn advance(&self) -> bool {
        ac97::Ac97::advance(self)
    }

    fn wake(&self) -> Option<&Wake> {
        Some(ac97::Ac97::wake(self))
    }
}

/// The ES1371 cannot say whether a DAC runs, so it never lets the thread
/// sleep.
impl Paced for es1371::Es1371 {
    fn advance(&self) -> bool {
        es1371::Es1371::advance(self);
        true
    }
}
