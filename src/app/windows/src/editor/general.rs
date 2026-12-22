//! The general page.
use super::{Editing, Editor, rows::Row};
use crate::{i18n::tr, model};
use thufur_manager::{
    config::Guest,
    draft::{Draft, GUESTS},
    storage::setup::{PASSWORD_LIMIT, valid_account},
};
use windows_reactor::*;

impl Editor {
    pub(super) fn general(&self, editing: &Editing, context: &ViewContext<Self>) -> Vec<Row> {
        let config = &editing.draft.config;
        let mut rows = vec![
            self.name(&config.name, context),
            self.guest(config.guest.kind, "", context),
        ];
        let devices = config.capabilities().blackberry_devices;
        if let Some(&first) = devices.first() {
            rows.push(self.choice(
                context,
                (tr("DeviceType"), ""),
                devices.to_vec(),
                model::blackberry_device,
                config.guest.blackberry_device.unwrap_or(first),
                |editor, device| {
                    editor.configure(|config| config.guest.blackberry_device = Some(device));
                },
            ));
        }
        if editing.draft.creating && config.guest.kind == Guest::Windows {
            rows.extend(self.account(&editing.draft, context));
        }
        rows
    }

    pub(super) fn name(&self, name: &str, context: &ViewContext<Self>) -> Row {
        self.text(context, tr("Name"), name, None, |editor, name| {
            editor.draft(|draft| draft.config.name = name);
        })
    }

    pub(super) fn guest(
        &self,
        guest: Guest,
        description: &str,
        context: &ViewContext<Self>,
    ) -> Row {
        self.choice(
            context,
            (tr("FactOperatingSystem"), description),
            GUESTS.to_vec(),
            |guest| model::guest(guest).to_owned(),
            guest,
            |editor, guest| {
                let Some(editing) = editor.editing() else {
                    return;
                };
                if editing.quick.is_some() {
                    return editor.choose(|quick| quick.guest = guest);
                }
                editing.draft.set_guest(&editing.presets, guest);
            },
        )
    }

    /// The account automatic setup creates, which Windows takes only when
    /// it installs on a new disk.
    pub(super) fn account(&self, draft: &Draft, context: &ViewContext<Self>) -> Vec<Row> {
        let new_disk = draft.has_new_disk();
        let account = &draft.account;
        let applies = new_disk && account.enabled;
        let description = if new_disk {
            tr("AutomaticSetupDescription")
        } else {
            tr("AutomaticSetupUnavailable")
        };
        let mut rows = vec![
            self.section("Windows", false),
            self.toggle(
                context,
                (tr("AutomaticSetup"), description),
                applies,
                new_disk,
                |editor, enabled| editor.draft(|draft| draft.account.enabled = enabled),
            ),
        ];
        if applies {
            let invalid = (!valid_account(&account.name)).then(|| tr("AccountNameRule"));
            rows.push(self.text(
                context,
                tr("AccountName"),
                &account.name,
                invalid,
                |editor, name| editor.draft(|draft| draft.account.name = name),
            ));
            rows.push(
                self.password(context, &account.password, |editor, mut password| {
                    if let Some((end, _)) = password.char_indices().nth(PASSWORD_LIMIT) {
                        password.truncate(end);
                    }
                    editor.draft(|draft| draft.account.password = password);
                }),
            );
        }
        rows
    }
}
