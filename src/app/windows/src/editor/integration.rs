use super::{
    Editing, Editor, Message,
    rows::{Row, hook, notice},
};
use crate::{
    i18n::{tr, tr_f},
    model, sharing,
};
use thufur_manager::config::clipboard::Clipboard;
use windows_reactor::*;

const CLIPBOARD: [Clipboard; 4] = [
    Clipboard::Off,
    Clipboard::Both,
    Clipboard::ToGuest,
    Clipboard::ToHost,
];

impl Editor {
    pub(super) fn integration(&self, editing: &Editing, context: &ViewContext<Self>) -> Vec<Row> {
        let config = &editing.draft.config;
        let mut rows = vec![notice(
            InfoBarSeverity::Informational,
            tr_f("IntegrationDescription", &[]),
        )];
        if config.graphics.enabled {
            rows.push(self.toggle(
                context,
                (tr("AutoResize"), ""),
                config.graphics.auto_resize,
                true,
                |editor, resize| editor.configure(|config| config.graphics.auto_resize = resize),
            ));
        }
        rows.push(self.choice(
            context,
            (tr("Clipboard"), tr("ClipboardDescription")),
            CLIPBOARD.to_vec(),
            |clipboard| model::clipboard(clipboard).to_owned(),
            config.tools.clipboard,
            |editor, clipboard| editor.configure(|config| config.tools.clipboard = clipboard),
        ));
        if config.supports_notifications() {
            rows.push(self.toggle(
                context,
                (
                    tr("ForwardNotifications"),
                    tr("ForwardNotificationsDescription"),
                ),
                config.tools.notifications,
                true,
                |editor, on| editor.configure(|config| config.tools.notifications = on),
            ));
        }
        // Thufur Tools share the items, so only their machines share.
        if config.supports_guest_tools() {
            rows.push(self.toggle(
                context,
                (tr("FileSharing"), &tr_f("FileSharingDescription", &[])),
                config.sharing.enabled,
                true,
                |editor, enabled| editor.configure(|config| config.sharing.enabled = enabled),
            ));
            if config.sharing.enabled {
                for (index, entry) in config.sharing.entries.iter().enumerate() {
                    let write = hook(context, move |editor, write| {
                        editor.configure(|config| {
                            if let Some(entry) = config.sharing.entries.get_mut(index) {
                                entry.writable = write;
                            }
                        });
                    });
                    let remove = hook(context, move |editor, ()| {
                        editor.configure(|config| {
                            config.sharing.entries.remove(index);
                        });
                    });
                    let card = sharing::card(self.narrow(), entry, write, remove);
                    rows.push((format!("folder:{}", entry.path.display()), card));
                }
                let add = sharing::add(context.callback(Message::Share));
                rows.push(("add-shared".to_owned(), add));
            }
        }
        rows.push(self.section(tr("Automation"), false));
        rows.push(self.toggle(
            context,
            (tr("AllowCommands"), &tr_f("AllowCommandsDescription", &[])),
            config.tools.commands,
            true,
            |editor, commands| editor.configure(|config| config.tools.commands = commands),
        ));
        rows
    }
}
