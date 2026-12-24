/// The usages a USB keyboard reports, from A to the right GUI key.
pub(crate) const KEYBOARD_USAGES: std::ops::RangeInclusive<u8> = 0x04..=0xe7;

pub enum Event {
    Key {
        usage: u8,
        down: bool,
    },
    Pointer {
        x: u16,
        y: u16,
        dx: i32,
        dy: i32,
        buttons: u8,
        relative: bool,
    },
    Wheel {
        vertical: i16,
        horizontal: i16,
    },
    Release,
}
