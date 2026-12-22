use super::{Library, Message};
use crate::{
    dialog::{confirmation, paragraph},
    i18n::{tr, tr_f},
};
use windows_reactor::*;

impl Library {
    pub(super) fn dialogs(&self, context: &ViewContext<Self>) -> View {
        let deleting = self.deleting.and_then(|id| self.machine(id));
        let name = deleting.map_or("", |view| view.machine.config.name.as_str());
        let delete = ContentDialog::new()
            .title(tr_f("ConfirmDeleteTitle", &[("name", name)]))
            .content(paragraph(tr("ConfirmDelete")))
            .primary_button_text(tr("CommandDelete"))
            .close_button_text(tr("Cancel"))
            .default_button(ContentDialogButton::Close)
            .is_open(deleting.is_some())
            .on_closed(context.callback(Message::DeleteClosed));
        let exit = ContentDialog::new()
            .title(tr_f("ExitTitle", &[]))
            .content(paragraph(&tr_f("ExitMessage", &[])))
            .primary_button_text(tr("ExitSave"))
            .secondary_button_text(tr("ExitShutDown"))
            .close_button_text(tr("Cancel"))
            .default_button(ContentDialogButton::Primary)
            .is_open(self.asking_exit)
            .on_closed(context.callback(Message::ExitClosed));
        let moved = (self.resolving.as_deref())
            .and_then(|path| path.file_stem())
            .unwrap_or_default()
            .to_string_lossy();
        let resolve = ContentDialog::new()
            .title(tr_f("ConflictTitle", &[("name", &moved)]))
            .content(paragraph(tr("ConflictMessage")))
            .primary_button_text(tr("ButtonReplace"))
            .secondary_button_text(tr("ButtonKeepBoth"))
            .close_button_text(tr("Cancel"))
            .is_open(self.resolving.is_some())
            .on_closed(context.callback(Message::Resolved));
        let alert = ContentDialog::new()
            .title(tr("ErrorTitle"))
            .content(paragraph(self.alert.as_deref().unwrap_or_default()))
            .close_button_text(tr("Ok"))
            .is_open(self.alert.is_some() && !self.asking_exit && deleting.is_none())
            .on_closed(context.callback(|_| Message::AlertClosed));
        let confirm = confirmation(self.confirming.map(|(_, operation)| operation))
            .on_closed(context.callback(Message::Confirmed));
        Grid::new()
            .children((
                Border::new().content_dialog(confirm),
                Border::new().content_dialog(delete),
                Border::new().content_dialog(exit),
                Border::new().content_dialog(resolve),
                Border::new().content_dialog(alert),
            ))
            .into()
    }
}
