use crate::i18n::gettext;
use gtk::prelude::*;

pub fn window() -> gtk::ShortcutsWindow {
    let section = gtk::ShortcutsSection::builder().build();
    for (title, shortcuts) in [
        (
            gettext("General"),
            vec![
                ("<Control>n", gettext("New Virtual Machine")),
                ("<Control>o", gettext("Open")),
                ("<Control>f", gettext("Search")),
                ("<Alt>Up", gettext("Move Up")),
                ("<Alt>Down", gettext("Move Down")),
                ("<Control>comma", gettext("Preferences")),
                ("<Control>question", gettext("Keyboard Shortcuts")),
                ("<Control>q", gettext("Quit")),
            ],
        ),
        (
            gettext("Virtual Machine Window"),
            vec![("<Control><Alt>r", gettext("Release Pointer"))],
        ),
        (
            gettext("Logs"),
            vec![
                ("<Control>f", gettext("Search")),
                ("<Control>c", gettext("Copy")),
                ("<Control>w", gettext("Close Window")),
            ],
        ),
    ] {
        let group = gtk::ShortcutsGroup::builder().title(title).build();
        for (accelerator, title) in shortcuts {
            let shortcut = gtk::ShortcutsShortcut::builder()
                .accelerator(accelerator)
                .title(title)
                .build();
            group.add_shortcut(&shortcut);
        }
        section.add_group(&group);
    }
    let window = gtk::ShortcutsWindow::builder().modal(true).build();
    window.add_section(&section);
    window
}

/// Runs `action` on `trigger` anywhere in `window`.
pub fn add(window: &impl IsA<gtk::Widget>, trigger: &str, action: impl Fn() + 'static) {
    let keys = gtk::ShortcutController::new();
    keys.set_scope(gtk::ShortcutScope::Managed);
    keys.add_shortcut(gtk::Shortcut::new(
        gtk::ShortcutTrigger::parse_string(trigger),
        Some(gtk::CallbackAction::new(move |_, _| {
            action();
            gtk::glib::Propagation::Stop
        })),
    ));
    window.add_controller(keys);
}
