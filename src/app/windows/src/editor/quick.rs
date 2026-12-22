//! Quick Setup, which installs from an image the user chooses on the
//! preset's hardware.
use super::{Editing, Editor, hardware::emulated, rows};
use crate::{cards, i18n::tr, icons, layout::page, model};
use thufur_manager::{config::Guest, draft::gib};
use windows_reactor::*;

impl Editor {
    pub(super) fn quick_page(&self, editing: &Editing, context: &ViewContext<Self>) -> View {
        let Some(quick) = &editing.quick else {
            return Border::new().into();
        };
        let draft = &editing.draft;
        let (kind, icon) = if quick.disc.is_some() {
            (tr("FactDvdDrive"), icons::DISC)
        } else {
            (tr("FactDisk"), icons::STORAGE)
        };
        let name = quick.file.file_name().unwrap_or_default().to_string_lossy();
        let image = cards::card(self.narrow(), icon, &name, kind, Border::new());
        let architecture = quick.effective_architecture();
        let architectures = quick.architectures();
        let single = architectures.len() < 2;
        let note = if quick.guest == Guest::BlackBerry10 {
            tr("UseCustomSetup")
        } else if single {
            emulated(architecture)
        } else {
            ""
        };
        let mut rows = vec![
            ("image".to_owned(), image),
            self.name(&draft.config.name, context),
            self.guest(quick.guest, note, context),
        ];
        if !single {
            rows.push(self.choice(
                context,
                (tr("Architecture"), emulated(architecture)),
                architectures,
                |architecture| model::architecture(architecture).to_owned(),
                architecture,
                |editor, architecture| {
                    editor.choose(|quick| quick.architecture = architecture);
                },
            ));
        }
        rows.extend(self.processors(editing, context));
        if draft.has_new_disk() {
            let preset = editing.presets.get(quick.guest);
            rows.push(self.number(
                context,
                tr("DiskSizeGigabytes"),
                quick.disk_size.map_or(20, gib),
                gib(preset.disk_min_mib).max(1)..=preset.disk_max_mib / 1024,
                1,
                |editor, size| editor.choose(|quick| quick.disk_size = Some(size << 10)),
            ));
        }
        if quick.guest == Guest::Windows {
            rows.extend(self.account(draft, context));
        }
        page(
            self.narrow(),
            self.header(tr("NewVirtualMachine"), tr("QuickSetup"), context),
            vec![rows::list(rows)],
        )
    }
}
