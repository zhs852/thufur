//! What the editor asks over its window.
use super::{Editor, rows};
use crate::{
    dialog::paragraph,
    i18n::{tr, tr_f},
    layout::secondary,
    model,
};
use std::{ops::RangeInclusive, path::PathBuf};
use thufur_manager::{
    config::{PortMapping, Protocol},
    storage::images::{MediaSelection, SelectedImage},
};
use windows_reactor::*;

const PROTOCOLS: [Protocol; 2] = [Protocol::Tcp, Protocol::Udp];

#[derive(Clone)]
pub enum Question {
    Alert {
        title: &'static str,
        text: String,
    },
    Size {
        /// The disk to size, or none for a new one.
        index: Option<usize>,
        /// In GiB, as are the range and the size it has now.
        value: u32,
        range: RangeInclusive<u32>,
        current: Option<u32>,
        used: Option<u64>,
    },
    Port {
        index: Option<usize>,
        mapping: PortMapping,
    },
    /// Whether to remove a medium the machine has.
    Remove {
        index: usize,
        name: String,
    },
    /// The first of `unsure` may be a floppy disk or a disk.
    Floppy {
        paths: Vec<PathBuf>,
        selection: MediaSelection,
        unsure: Vec<SelectedImage>,
    },
}

impl Editor {
    pub(super) fn dialog(&self, context: &ViewContext<Self>) -> View {
        let dialog = ContentDialog::new()
            .is_open(self.question.is_some())
            .on_closed(context.callback(super::Message::Answered));
        let dialog = match &self.question {
            None => dialog,
            Some(Question::Alert { title, text }) => dialog
                .title(title)
                .content(paragraph(text))
                .close_button_text(tr("Ok")),
            Some(Question::Size {
                index,
                value,
                range,
                used,
                ..
            }) => {
                let field = rows::number(*value, range.clone(), 1)
                    .header(tr("SizeInGigabytes"))
                    .on_value_changed(rows::hook(context, |editor, size: Option<f64>| {
                        if let (Some(size), Some(Question::Size { value, .. })) =
                            (size, &mut editor.question)
                        {
                            *value = size.round() as u32;
                        }
                    }));
                let mut children = vec![View::from(field)];
                children.extend(used.map(|used| {
                    View::from(secondary(&tr_f(
                        "UsedSpace",
                        &[("size", &model::size(used))],
                    )))
                }));
                dialog
                    .title(if index.is_some() {
                        tr("ChangeSize")
                    } else {
                        tr("NewDisk")
                    })
                    .content(StackPanel::new().spacing(8.0).children(children))
                    .primary_button_text(if index.is_some() {
                        tr("Save")
                    } else {
                        tr("Create")
                    })
                    .close_button_text(tr("Cancel"))
                    .default_button(ContentDialogButton::Primary)
            }
            Some(Question::Port { index, mapping }) => {
                let port = |title: &str, port: u16, change: fn(&mut PortMapping, u16)| {
                    rows::number(u32::from(port), 1..=65535, 1)
                        .header(title)
                        .on_value_changed(rows::hook(context, move |editor, value: Option<f64>| {
                            if let (Some(value), Some(Question::Port { mapping, .. })) =
                                (value, &mut editor.question)
                            {
                                change(mapping, value as u16);
                            }
                        }))
                };
                let protocol = ComboBox::new()
                    .header(tr("Protocol"))
                    .items_source(PROTOCOLS.map(|protocol| protocol.name().to_uppercase()))
                    .selected_index(PROTOCOLS.iter().position(|p| *p == mapping.protocol))
                    .on_selection_changed(rows::hook(context, |editor, index: Option<usize>| {
                        if let (Some(index), Some(Question::Port { mapping, .. })) =
                            (index, &mut editor.question)
                        {
                            mapping.protocol = PROTOCOLS[index];
                        }
                    }));
                let host = port(tr("HostPort"), mapping.host_port, |mapping, port| {
                    mapping.host_port = port;
                });
                let guest = port(tr("GuestPort"), mapping.guest_port, |mapping, port| {
                    mapping.guest_port = port;
                });
                dialog
                    .title(if index.is_some() {
                        tr("EditPort")
                    } else {
                        tr("AddPort")
                    })
                    .content(
                        StackPanel::new()
                            .spacing(12.0)
                            .children((protocol, host, guest)),
                    )
                    .primary_button_text(if index.is_some() {
                        tr("Save")
                    } else {
                        tr("Add")
                    })
                    .close_button_text(tr("Cancel"))
                    .default_button(ContentDialogButton::Primary)
            }
            Some(Question::Remove { name, .. }) => dialog
                .title(tr_f("ConfirmRemoveTitle", &[("name", name)]))
                .content(paragraph(tr("ConfirmRemove")))
                .primary_button_text(tr("Remove"))
                .close_button_text(tr("Cancel"))
                .default_button(ContentDialogButton::Close),
            Some(Question::Floppy { paths, unsure, .. }) => {
                let name = (unsure.first())
                    .and_then(|floppy| paths[floppy.index].file_name())
                    .unwrap_or_default();
                dialog
                    .title(tr_f(
                        "ImportFloppyTitle",
                        &[("name", &name.to_string_lossy())],
                    ))
                    .content(paragraph(tr("ImportFloppy")))
                    .primary_button_text(tr("FloppyDisk"))
                    .secondary_button_text(tr("FactDisk"))
                    .close_button_text(tr("Cancel"))
            }
        };
        Border::new().content_dialog(dialog)
    }

    pub(super) fn answered(&mut self, result: ContentDialogResult) {
        let primary = result == ContentDialogResult::Primary;
        match self.question.take() {
            Some(Question::Size {
                index,
                value,
                current,
                ..
            }) if primary => self.resize(index, value, current),
            Some(Question::Port { index, mapping }) if primary => self.configure(|config| {
                let mappings = &mut config.network.port_mappings;
                match index.and_then(|index| mappings.get_mut(index)) {
                    Some(old) => *old = mapping,
                    None => mappings.push(mapping),
                }
            }),
            Some(Question::Remove { index, .. }) if primary => {
                self.draft(|draft| drop(draft.media.remove(index)));
            }
            Some(Question::Floppy {
                paths,
                mut selection,
                mut unsure,
            }) => {
                let floppy = unsure.remove(0);
                match result {
                    ContentDialogResult::Primary => selection.floppies.push(floppy),
                    ContentDialogResult::Secondary => selection.disks.push(floppy.index),
                    _ => {}
                }
                self.sort(paths, selection, unsure);
            }
            _ => {}
        }
    }
}
