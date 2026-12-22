//! The folders a running machine shares, changed over its console.
use super::{Console, Message};
use crate::{
    i18n::{tr, tr_f},
    sharing,
};
use thufur_manager::{MachineView, config::sharing::Config};
use windows_reactor::*;

/// An edit of the dialog's list; `None` as the access removes the folder.
#[derive(Clone)]
pub enum Edit {
    Enable(bool),
    Folder(usize, Option<bool>),
}

pub fn edit(config: &mut Config, edit: Edit) {
    match edit {
        Edit::Enable(on) => config.enabled = on,
        Edit::Folder(index, None) if index < config.entries.len() => {
            config.entries.remove(index);
        }
        Edit::Folder(index, Some(writable)) => {
            if let Some(entry) = config.entries.get_mut(index) {
                entry.writable = writable;
            }
        }
        Edit::Folder(..) => {}
    }
}

/// Whether the sharing can change now. Sharing that a guest cannot use can
/// still be turned off.
pub fn changeable(view: &MachineView) -> bool {
    let unsupported = (view.state.tools.as_ref()).is_some_and(|tools| !tools.folders);
    super::devices::changeable(view) && (!unsupported || view.machine.config.sharing.enabled)
}

pub fn dialog(
    dialog: ContentDialog,
    config: &Config,
    context: &ViewContext<Console>,
) -> ContentDialog {
    let mut rows = vec![keyed(
        "enabled",
        ToggleSwitch::new()
            .header(tr_f("FileSharingDescription", &[]))
            .is_on(config.enabled)
            .on_toggled(context.callback(|on| Message::Folders(Edit::Enable(on)))),
    )];
    if config.enabled {
        rows.extend(config.entries.iter().enumerate().map(|(index, entry)| {
            let write =
                context.callback(move |write| Message::Folders(Edit::Folder(index, Some(write))));
            let remove = context.message(Message::Folders(Edit::Folder(index, None)));
            // The dialog is narrow, so that the controls go below the path.
            let card = sharing::card(true, entry, write, remove);
            keyed(format!("folder:{}", entry.path.display()), card)
        }));
        let add = sharing::add(context.callback(Message::Share));
        rows.push(keyed("add", add));
    }
    dialog
        .title(tr("FileSharing"))
        .content(ScrollViewer::new().content(StackPanel::new().spacing(8.0).keyed_children(rows)))
        .primary_button_text(tr("Save"))
        .close_button_text(tr("Cancel"))
        .default_button(ContentDialogButton::Primary)
}
