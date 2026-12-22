//! The network page, with the ports NAT forwards.
use super::{
    Editing, Editor, Message,
    dialogs::Question,
    rows::{Row, hook},
};
use crate::{
    i18n::{tr, tr_f},
    icons, model,
};
use thufur_manager::config::{NetworkMode, PortMapping, Protocol};
use windows_reactor::*;

impl Editor {
    pub(super) fn network(&self, editing: &Editing, context: &ViewContext<Self>) -> Vec<Row> {
        let config = &editing.draft.config;
        let network = &config.network;
        let preset = editing.presets.get(config.guest.kind);
        let mut rows = vec![self.toggle(
            context,
            (tr("FactNetwork"), ""),
            network.enabled,
            true,
            |editor, enabled| {
                editor.configure(|config| {
                    config.network.enabled = enabled;
                    if !enabled {
                        config.network.port_mappings.clear();
                    }
                });
            },
        )];
        if !network.enabled {
            return rows;
        }
        let capabilities = config.capabilities();
        rows.push(self.choice(
            context,
            (tr("NetworkAdapter"), ""),
            capabilities.network_choices(config.hardware.architecture),
            |adapter| adapter.name().to_owned(),
            config.network_adapter(),
            |editor, adapter| editor.configure(|config| config.network.model = Some(adapter)),
        ));
        let bridged = network.mode == NetworkMode::Bridged;
        rows.push(self.choice(
            context,
            (
                tr("NetworkMode"),
                if bridged {
                    tr("NetworkBridgedDescription")
                } else {
                    ""
                },
            ),
            vec![NetworkMode::Nat, NetworkMode::Bridged],
            |mode| model::network(mode).to_owned(),
            network.mode,
            |editor, mode| {
                editor.configure(|config| {
                    config.network.mode = mode;
                    match mode {
                        NetworkMode::Nat => config.network.interface = None,
                        NetworkMode::Bridged => config.network.port_mappings.clear(),
                    }
                });
            },
        ));
        if bridged {
            let mut interfaces: Vec<Option<String>> = vec![None];
            interfaces.extend(preset.bridge_interfaces.iter().cloned().map(Some));
            if !interfaces.contains(&network.interface) {
                interfaces.push(network.interface.clone());
            }
            let chosen = (interfaces.iter())
                .position(|interface| *interface == network.interface)
                .unwrap_or_default();
            let names = interfaces.clone();
            rows.push(self.choice(
                context,
                (tr("NetworkInterface"), ""),
                (0..interfaces.len()).collect(),
                |index| names[index].clone().unwrap_or(tr("Automatic").into()),
                chosen,
                move |editor, index| {
                    let interface = interfaces[index].clone();
                    editor.configure(|config| config.network.interface = interface);
                },
            ));
            return rows;
        }
        let add = Button::new()
            .content(tr("AddPort"))
            .is_enabled(network.port_mappings.len() < preset.port_mapping_max)
            .on_click(context.message(Message::Port(None)));
        rows.push(self.row(tr("Ports"), tr("PortsDescription"), add));
        for (index, mapping) in network.port_mappings.iter().enumerate() {
            let buttons = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(4.0)
                .children((
                    icons::button(icons::EDIT, tr("EditPort"))
                        .on_click(context.message(Message::Port(Some(index))))
                        .tooltip(tr("EditPort")),
                    icons::button(icons::DELETE, tr("Remove"))
                        .on_click(hook(context, move |editor, ()| {
                            editor.configure(|config| {
                                config.network.port_mappings.remove(index);
                            });
                        }))
                        .tooltip(tr("Remove")),
                ));
            let title = tr_f(
                "PortMapping",
                &[
                    ("host", &mapping.host_port.to_string()),
                    ("guest", &mapping.guest_port.to_string()),
                ],
            );
            let (_, row) = self.row(&title, &mapping.protocol.name().to_uppercase(), buttons);
            rows.push((format!("port:{index}"), row));
        }
        rows
    }

    pub(super) fn ask_port(&mut self, index: Option<usize>) {
        let Some(editing) = self.editing() else {
            return;
        };
        let mappings = &editing.draft.config.network.port_mappings;
        // A new mapping takes the first free port from 8080 to the guest's
        // web port.
        let free = (8080..=u16::MAX)
            .find(|port| !mappings.iter().any(|mapping| mapping.host_port == *port))
            .unwrap_or(8080);
        let mapping = index
            .and_then(|index| mappings.get(index).cloned())
            .unwrap_or(PortMapping {
                protocol: Protocol::Tcp,
                host_port: free,
                guest_port: 80,
            });
        self.question = Some(Question::Port { index, mapping });
    }
}
