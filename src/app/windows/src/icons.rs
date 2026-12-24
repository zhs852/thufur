//! Segoe Fluent Icons glyphs, for icons WinUI's symbols lack.
use thufur_manager::config::Guest;
use windows_reactor::{Button, ButtonStyle, FontIcon, Key, MenuItem};

pub const COMPUTER: &str = "\u{E977}";
pub const WARNING: &str = "\u{E7BA}";
pub const KEYBOARD: &str = "\u{E765}";
pub const PLAY: &str = "\u{E768}";
pub const PAUSE: &str = "\u{E769}";
pub const STOP: &str = "\u{E71A}";
pub const POWER: &str = "\u{E7E8}";
pub const SAVE: &str = "\u{E74E}";
pub const RESET: &str = "\u{E72C}";
pub const SESSION: &str = "\u{E770}";
pub const DISPLAY: &str = "\u{E7F4}";
pub const AGENT: &str = "\u{E99A}";
pub const LINK: &str = "\u{E71B}";
pub const INFO: &str = "\u{E946}";
pub const PROCESSOR: &str = "\u{E950}";
pub const STORAGE: &str = "\u{EDA2}";
pub const USB: &str = "\u{E88E}";
pub const NETWORK: &str = "\u{E968}";
pub const PHONE: &str = "\u{E8EA}";
pub const MUSIC: &str = "\u{E8D6}";
pub const PREVIOUS: &str = "\u{E892}";
pub const NEXT: &str = "\u{E893}";
pub const SETTINGS: &str = "\u{E713}";
pub const OPEN: &str = "\u{E8E5}";
pub const DISC: &str = "\u{E958}";
pub const FLOPPY: &str = SAVE;
pub const PERSON: &str = "\u{E77B}";
pub const PRIVACY: &str = "\u{E72E}";
pub const LICENSE: &str = "\u{E8A5}";
pub const LOGS: &str = "\u{E9F9}";
pub const FULL_SCREEN: &str = "\u{E740}";
pub const SEAMLESS: &str = "\u{E8A7}";
pub const EXIT_FULL_SCREEN: &str = "\u{E73F}";
pub const MORE: &str = "\u{E712}";
pub const EDIT: &str = "\u{E70F}";
pub const DELETE: &str = "\u{E74D}";
pub const EXPORT: &str = "\u{EDE1}";
pub const CHEVRON_RIGHT: &str = "\u{E76C}";

pub fn guest(guest: Guest) -> &'static str {
    match guest {
        Guest::BlackBerry10 => PHONE,
        _ => COMPUTER,
    }
}

/// The label also names the button for screen readers; callers add it as
/// the tooltip too.
pub fn button(glyph: &str, label: &str) -> Button {
    Button::new()
        .style(ButtonStyle::Subtle)
        .content(FontIcon::new().glyph(glyph).font_size(16.0))
        .automation_name(label)
}

pub fn menu_item(key: impl Into<Key>, label: &str, enabled: bool) -> MenuItem {
    if enabled {
        MenuItem::item(key, label)
    } else {
        MenuItem::disabled(key, label)
    }
}
