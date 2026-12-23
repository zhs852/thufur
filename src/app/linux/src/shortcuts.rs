use crate::i18n::gettext;
use gtk::prelude::*;

pub fn window() -> gtk::ShortcutsWindow {
    let shortcut = gtk::ShortcutsShortcut::builder;
    let action = |name: &str, title| shortcut().action_name(name).title(title).build();
    let keys = |accelerator: &str, title| shortcut().accelerator(accelerator).title(title).build();
    let section = gtk::ShortcutsSection::builder().build();
    for (title, shortcuts) in [
        (
            gettext("General"),
            vec![
                action("app.new", gettext("New Virtual Machine")),
                action("app.open", gettext("Open")),
                keys("<Control>f", gettext("Search")),
                keys("<Alt>Up", gettext("Move Up")),
                keys("<Alt>Down", gettext("Move Down")),
                action("app.preferences", gettext("Preferences")),
                action("win.show-help-overlay", gettext("Keyboard Shortcuts")),
                action("app.quit", gettext("Quit")),
            ],
        ),
        (
            gettext("Virtual Machine Window"),
            vec![keys("<Control><Alt>r", gettext("Release Pointer"))],
        ),
        (
            gettext("Logs"),
            vec![
                keys("<Control>f", gettext("Search")),
                keys("<Control>c", gettext("Copy")),
                keys("<Control>w", gettext("Close Window")),
            ],
        ),
    ] {
        let group = gtk::ShortcutsGroup::builder().title(title).build();
        for shortcut in &shortcuts {
            group.add_shortcut(shortcut);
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
