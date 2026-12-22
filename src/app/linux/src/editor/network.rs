//! The network page, with the ports NAT forwards, and the integration
//! page, whose settings Thufur Tools carry out in the guest.
use super::{Editor, INTEGRATION, NETWORK, combo, expander, recommended_first, spin};
use crate::{i18n::gettext, model, sharing};
use adw::prelude::*;
use std::rc::Rc;
use thufur_manager::config::{
    NetworkMode, PortMapping, Protocol, clipboard::Clipboard, sharing::Entry,
};

const MODES: [NetworkMode; 2] = [NetworkMode::Nat, NetworkMode::Bridged];
const PROTOCOLS: [Protocol; 2] = [Protocol::Tcp, Protocol::Udp];
const CLIPBOARD: [Clipboard; 4] = [
    Clipboard::Off,
    Clipboard::Both,
    Clipboard::ToGuest,
    Clipboard::ToHost,
];

impl Editor {
    pub(super) fn network(self: &Rc<Self>) {
        let draft = self.draft.borrow();
        let config = &draft.config;
        let network = &config.network;
        let capabilities = config.capabilities();
        let group = adw::PreferencesGroup::new();
        let row = expander(gettext("Network"), network.enabled);
        self.expansion(&row, |this, enabled| {
            this.configure(|config| {
                config.network.enabled = enabled;
                if !enabled {
                    config.network.port_mappings.clear();
                }
            });
        });
        let architecture = config.hardware.architecture;
        let adapters = recommended_first(
            capabilities.recommended.network_adapters(architecture),
            capabilities.network_adapters,
        );
        let labels: Vec<_> = (adapters.iter())
            .map(|&adapter| model::network_adapter(adapter).to_owned())
            .collect();
        let position = adapters.iter().position(|&a| a == config.network_adapter());
        let adapter = combo(gettext("Network Adapter"), &labels, position.unwrap_or(0));
        self.selected(&adapter, false, move |this, index| {
            this.configure(|config| config.network.model = Some(adapters[index]));
        });
        row.add_row(&adapter);
        let labels: Vec<_> = MODES
            .iter()
            .map(|&mode| model::network(mode).to_owned())
            .collect();
        let position = MODES.iter().position(|&mode| mode == network.mode);
        let mode = combo(gettext("Network Mode"), &labels, position.unwrap_or(0));
        self.selected(&mode, true, |this, index| {
            this.configure(|config| {
                let network = &mut config.network;
                network.mode = MODES[index];
                match network.mode {
                    NetworkMode::Nat => network.interface = None,
                    NetworkMode::Bridged => network.port_mappings.clear(),
                }
            });
        });
        row.add_row(&mode);
        if network.mode == NetworkMode::Bridged {
            let mut interfaces: Vec<Option<String>> = vec![None];
            let available = &self.preset().bridge_interfaces;
            interfaces.extend(available.iter().cloned().map(Some));
            if let Some(chosen) = &network.interface
                && !available.contains(chosen)
            {
                interfaces.push(Some(chosen.clone()));
            }
            let labels: Vec<_> = (interfaces.iter())
                .map(|name| name.clone().unwrap_or(gettext("Automatic").into()))
                .collect();
            let position = interfaces
                .iter()
                .position(|name| *name == network.interface);
            let interface = combo(gettext("Network Interface"), &labels, position.unwrap_or(0));
            self.selected(&interface, false, move |this, index| {
                let chosen = interfaces[index].clone();
                this.configure(|config| config.network.interface = chosen);
            });
            row.add_row(&interface);
            group.set_description(Some(gettext(
                "The virtual machine joins this computer’s network as a separate device.",
            )));
        }
        group.add(&row);
        self.add(NETWORK, &group);

        if network.enabled && network.mode == NetworkMode::Nat {
            let group = adw::PreferencesGroup::builder()
                .title(gettext("Ports"))
                .description(gettext(
                    "Connections to these ports of this computer reach the virtual machine.",
                ))
                .build();
            let add = gtk::Button::builder()
                .icon_name("list-add-symbolic")
                .tooltip_text(gettext("Add Port"))
                .valign(gtk::Align::Center)
                .sensitive(network.port_mappings.len() < self.preset().port_mapping_max)
                .build();
            add.add_css_class("flat");
            let this = Rc::downgrade(self);
            add.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.port(None);
                }
            });
            group.set_header_suffix(Some(&add));
            for (index, mapping) in network.port_mappings.iter().enumerate() {
                group.add(&self.mapping(index, mapping));
            }
            self.add(NETWORK, &group);
        }
    }

    fn mapping(self: &Rc<Self>, index: usize, mapping: &PortMapping) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .title(format!("{} → {}", mapping.host_port, mapping.guest_port))
            .subtitle(mapping.protocol.name().to_uppercase())
            .activatable(true)
            .build();
        let this = Rc::downgrade(self);
        row.connect_activated(move |_| {
            if let Some(this) = this.upgrade() {
                this.port(Some(index));
            }
        });
        let remove = gtk::Button::builder()
            .icon_name("list-remove-symbolic")
            .tooltip_text(gettext("Remove"))
            .valign(gtk::Align::Center)
            .build();
        remove.add_css_class("flat");
        let hook = self.hook(true, move |this, ()| {
            this.configure(|config| {
                config.network.port_mappings.remove(index);
            });
        });
        remove.connect_clicked(move |_| hook(()));
        row.add_suffix(&remove);
        row
    }

    /// Asks the ports of a new mapping, or of mapping `index`.
    fn port(self: &Rc<Self>, index: Option<usize>) {
        let mapping = index.and_then(|index| {
            let draft = self.draft.borrow();
            draft.config.network.port_mappings.get(index).cloned()
        });
        let labels: Vec<_> = PROTOCOLS.iter().map(|p| p.name().to_uppercase()).collect();
        let position = mapping
            .as_ref()
            .and_then(|m| PROTOCOLS.iter().position(|&p| p == m.protocol));
        let protocol = combo(gettext("Protocol"), &labels, position.unwrap_or(0));
        // A new mapping takes the first free port from 8080 to the guest's
        // web port, as on macOS.
        let free = {
            let draft = self.draft.borrow();
            let used: Vec<u16> = (draft.config.network.port_mappings.iter())
                .map(|m| m.host_port)
                .collect();
            (8080..=u16::MAX)
                .find(|port| !used.contains(port))
                .unwrap_or(8080)
        };
        let port = |title, port: u16| spin(title, u32::from(port), 1, 65535, 1);
        let host = port(
            gettext("Port on This Computer"),
            mapping.as_ref().map_or(free, |m| m.host_port),
        );
        let guest = port(
            gettext("Virtual Machine Port"),
            mapping.as_ref().map_or(80, |m| m.guest_port),
        );
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        list.append(&protocol);
        list.append(&host);
        list.append(&guest);
        let (heading, confirm) = match index {
            None => (gettext("Add Port"), gettext("_Add")),
            Some(_) => (gettext("Edit Port"), gettext("_Save")),
        };
        let alert = adw::AlertDialog::new(Some(heading), None);
        alert.set_extra_child(Some(&list));
        alert.add_responses(&[("cancel", gettext("_Cancel")), ("save", confirm)]);
        alert.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        alert.set_default_response(Some("save"));
        let hook = self.hook(true, move |this, ()| {
            let mapping = PortMapping {
                protocol: PROTOCOLS[protocol.selected() as usize],
                host_port: host.value() as u16,
                guest_port: guest.value() as u16,
            };
            this.configure(|config| {
                let mappings = &mut config.network.port_mappings;
                match index {
                    Some(index) => mappings[index] = mapping,
                    None => mappings.push(mapping),
                }
            });
        });
        alert.connect_response(Some("save"), move |_, _| hook(()));
        alert.present(Some(&self.dialog));
    }

    pub(super) fn integration(self: &Rc<Self>) {
        let draft = self.draft.borrow();
        let config = &draft.config;
        let group = adw::PreferencesGroup::builder()
            .title(gettext("Desktop"))
            .build();
        if config.graphics.enabled {
            let row = adw::SwitchRow::builder()
                .title(gettext("Automatically Adjust Resolution"))
                .active(config.graphics.auto_resize)
                .build();
            self.active(&row, false, |this, active| {
                this.configure(|config| config.graphics.auto_resize = active);
            });
            group.add(&row);
        }
        let labels: Vec<_> = CLIPBOARD
            .iter()
            .map(|&c| model::clipboard(c).to_owned())
            .collect();
        let position = CLIPBOARD.iter().position(|&c| c == config.tools.clipboard);
        let row = combo(gettext("Clipboard"), &labels, position.unwrap_or(0));
        row.set_subtitle(gettext(
            "Copied content crosses only while the virtual machine’s window is active.",
        ));
        self.selected(&row, false, |this, index| {
            this.configure(|config| config.tools.clipboard = CLIPBOARD[index]);
        });
        group.add(&row);
        self.add(INTEGRATION, &group);

        // Thufur Tools share the items, so only their machines share.
        if config.supports_guest_tools() {
            let group = adw::PreferencesGroup::new();
            let shared = expander(gettext("File Sharing"), config.sharing.enabled);
            shared.set_subtitle(gettext(
                "The items you choose appear in the Thufur folder in the virtual machine.",
            ));
            self.expansion(&shared, |this, enabled| {
                this.configure(|config| config.sharing.enabled = enabled);
            });
            for (index, entry) in config.sharing.entries.iter().enumerate() {
                shared.add_row(&self.shared(index, entry));
            }
            for kind in sharing::Kind::ALL {
                let this = Rc::downgrade(self);
                shared.add_row(&sharing::add_row(kind, move || {
                    if let Some(this) = this.upgrade() {
                        this.share(kind);
                    }
                }));
            }
            group.add(&shared);
            self.add(INTEGRATION, &group);
        }

        let group = adw::PreferencesGroup::builder()
            .title(gettext("Automation"))
            .build();
        let row = adw::SwitchRow::builder()
            .title(gettext("Allow Commands"))
            .subtitle(gettext(
                "Lets the command line and agents connected to Thufur run programs in the virtual machine as its signed-in user.",
            ))
            .active(config.tools.commands)
            .build();
        self.active(&row, false, |this, active| {
            this.configure(|config| config.tools.commands = active);
        });
        group.add(&row);
        self.add(INTEGRATION, &group);
    }

    fn shared(self: &Rc<Self>, index: usize, entry: &Entry) -> adw::ActionRow {
        let writable = self.hook(false, move |this, writable| {
            this.configure(|config| config.sharing.entries[index].writable = writable);
        });
        let remove = self.hook(true, move |this, ()| {
            this.configure(|config| {
                config.sharing.entries.remove(index);
            });
        });
        sharing::entry_row(entry, writable, move || remove(()))
    }

    /// Adds the items the user chooses, read only, beside those shared.
    fn share(self: &Rc<Self>, kind: sharing::Kind) {
        let window = self.dialog.root().and_downcast::<gtk::Window>();
        let this = Rc::clone(self);
        sharing::choose(kind, window, move |items| {
            this.configure(|config| sharing::add(&mut config.sharing.entries, items));
            this.changed();
        });
    }
}
