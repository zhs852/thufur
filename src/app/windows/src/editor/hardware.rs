//! The hardware page.
use super::{Editing, Editor, rows::Row};
use crate::{i18n::tr, model};
use thufur_manager::config::{Architecture, Config, Firmware, graphics};
use windows_reactor::*;

impl Editor {
    /// The processor count and memory rows, within the preset's limits.
    pub(super) fn processors(&self, editing: &Editing, context: &ViewContext<Self>) -> [Row; 2] {
        let hardware = &editing.draft.config.hardware;
        let preset = editing.presets.get(editing.draft.config.guest.kind);
        let quick = editing.quick.is_some();
        [
            self.number(
                context,
                tr("FactProcessors"),
                hardware.cpus,
                1..=preset.cpu_max,
                1,
                move |editor, cpus| {
                    if quick {
                        editor.choose(|quick| quick.cpus = cpus);
                    } else {
                        editor.configure(|config| config.hardware.cpus = cpus);
                    }
                },
            ),
            self.number(
                context,
                tr("MemoryMegabytes"),
                hardware.memory,
                preset.memory_min..=preset.memory_max,
                256,
                move |editor, memory| {
                    if quick {
                        editor.choose(|quick| quick.memory = memory);
                    } else {
                        editor.configure(|config| config.hardware.memory = memory);
                    }
                },
            ),
        ]
    }

    pub(super) fn hardware(&self, editing: &Editing, context: &ViewContext<Self>) -> Vec<Row> {
        let config = &editing.draft.config;
        let mut rows = Vec::from(self.processors(editing, context));
        let capabilities = config.capabilities();
        let architecture = config.hardware.architecture;
        let board = capabilities.board(architecture);
        if capabilities.architectures.len() > 1 || capabilities.chipsets.len() > 1 {
            rows.push(self.choice(
                context,
                (tr("Architecture"), emulated(architecture)),
                capabilities.architectures.to_vec(),
                |architecture| model::architecture(architecture).to_owned(),
                architecture,
                |editor, architecture| {
                    editor.configure(|config| config.select(architecture, false));
                },
            ));
            rows.push(self.choice(
                context,
                (tr("Chipset"), ""),
                board.chipsets.clone(),
                |chipset| chipset.name().to_owned(),
                config.hardware.chipset,
                |editor, chipset| editor.configure(|config| config.hardware.chipset = chipset),
            ));
        }
        rows.extend(self.security(config, context));
        rows.extend(self.display(editing, context));
        rows.extend(self.audio(config, context));
        rows
    }

    fn security(&self, config: &Config, context: &ViewContext<Self>) -> Vec<Row> {
        let mut rows = vec![self.section(tr("Security"), false)];
        if config.supports_uefi() {
            rows.push(self.toggle(
                context,
                ("UEFI", ""),
                config.boot.uefi(),
                (config.capabilities().board(config.hardware.architecture)).bios,
                |editor, uefi| {
                    editor.configure(|config| {
                        config.boot.firmware = if uefi { Firmware::Uefi } else { Firmware::Bios };
                    });
                },
            ));
            rows.push(self.toggle(
                context,
                (tr("SecureBoot"), ""),
                config.boot.secure_boot,
                config.boot.uefi(),
                |editor, secure| editor.configure(|config| config.boot.secure_boot = secure),
            ));
        }
        rows.push(self.toggle(
            context,
            ("TPM", ""),
            config.hardware.tpm,
            true,
            |editor, tpm| editor.configure(|config| config.hardware.tpm = tpm),
        ));
        rows
    }

    fn display(&self, editing: &Editing, context: &ViewContext<Self>) -> Vec<Row> {
        let config = &editing.draft.config;
        let mut rows = vec![
            self.section(tr("Display"), false),
            self.toggle(
                context,
                (tr("DisplayAdapter"), tr("DisplayAdapterDescription")),
                config.graphics.enabled,
                true,
                |editor, enabled| editor.configure(|config| config.graphics.enabled = enabled),
            ),
        ];
        if config.graphics.enabled {
            let preset = editing.presets.get(config.guest.kind);
            let step = preset.graphics_step.max(graphics::STEP);
            let maximum = preset.graphics_max(config.svga3());
            let mut sizes = vec![None];
            sizes.extend((1..=maximum / step).map(|n| Some(n * step)));
            if !sizes.contains(&config.graphics.memory) {
                sizes.push(config.graphics.memory);
            }
            rows.push(self.choice(
                context,
                (tr("GraphicsMemory"), ""),
                sizes,
                |size| size.map_or(tr("Automatic").to_owned(), model::memory),
                config.graphics.memory,
                |editor, memory| editor.configure(|config| config.graphics.memory = memory),
            ));
            if config.supports_adapter_identity() {
                rows.push(self.choice(
                    context,
                    (tr("AdapterIdentity"), ""),
                    vec![graphics::Identity::Automatic, graphics::Identity::Thufur],
                    |identity| model::identity(identity).to_owned(),
                    config.graphics.identity,
                    |editor, identity| {
                        editor.configure(|config| config.graphics.identity = identity);
                    },
                ));
            }
        }
        rows
    }

    fn audio(&self, config: &Config, context: &ViewContext<Self>) -> Vec<Row> {
        let mut rows = vec![
            self.section(tr("Audio"), false),
            self.toggle(
                context,
                (tr("Audio"), ""),
                config.audio.enabled,
                true,
                |editor, enabled| editor.configure(|config| config.audio.enabled = enabled),
            ),
        ];
        if config.audio.enabled {
            let capabilities = config.capabilities();
            rows.push(self.choice(
                context,
                (tr("SoundCard"), ""),
                capabilities.sound_choices(),
                |card| card.name().to_owned(),
                config.sound_card(),
                |editor, card| editor.configure(|config| config.audio.model = Some(card)),
            ));
            if (capabilities.recording_sound_cards).contains(&config.sound_card()) {
                rows.push(self.toggle(
                    context,
                    (tr("Microphone"), tr("MicrophoneDescription")),
                    config.audio.input,
                    true,
                    |editor, input| editor.configure(|config| config.audio.input = input),
                ));
            }
        }
        rows
    }
}

pub fn emulated(architecture: Architecture) -> &'static str {
    if architecture == Architecture::HOST
        || (architecture == Architecture::X86 && Architecture::HOST == Architecture::X86_64)
    {
        return "";
    }
    tr("EmulatedArchitecture")
}
