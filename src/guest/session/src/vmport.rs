//! The guest RPC of VMware's backdoor port, which VMware Tools and
//! open-vm-tools speak, as the port relays it. Each guest program polls a
//! TCLO channel for the host's commands: the host resets it, which the
//! program answers with its name, then registers its capabilities and sets
//! its options. Its requests on RPCI channels each get a reply at once; most
//! are only acknowledged, and what they say of the guest is kept.
//!
//! The daemon, `toolbox`, takes power operations and time sync; the user
//! service, `toolbox-dnd`, copies and pastes. Whichever registers as the
//! resolution server sets the guest's displays to the host's window.
mod copy_paste;
mod nic_info;

pub use copy_paste::Clip;
use copy_paste::CopyPaste;
use std::{collections::HashMap, fmt::Write};
use thufur_vmm_protocol::Relay;

const DAEMON: &str = "toolbox";
const USER_SERVICE: &str = "toolbox-dnd";
const UNKNOWN: &[u8] = b"0 Unknown command";
const VBLANK: &str = "guestinfo.vmwgfx.vkms_enable";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GuestTools {
    pub tools: Option<String>,
    pub system: Option<String>,
    pub host_name: Option<String>,
    pub address: Option<String>,
    pub resolution: bool,
}

/// Retains the last requested `heads` so a resolution server that registers later still receives them.
#[derive(Default)]
struct Resolution {
    server: Option<String>,
    set: bool,
    topology: bool,
    heads: Vec<(u32, u32)>,
}

pub(crate) enum Event {
    Tools(GuestTools),
    /// Second field is whether the clipboard changed since the last query.
    Clipboard(Clip, bool),
}

#[derive(Default)]
struct Program {
    reset: bool,
    name: Option<String>,
}

#[derive(Default)]
pub(crate) struct Rpc {
    programs: HashMap<u16, Program>,
    tools: GuestTools,
    resolution: Resolution,
    copy_paste: CopyPaste,
    out: Vec<Relay>,
    events: Vec<Event>,
}

impl Rpc {
    pub fn restart(&mut self) {
        let had = self.tools != GuestTools::default();
        let heads = std::mem::take(&mut self.resolution.heads);
        *self = Self::default();
        self.resolution.heads = heads;
        if had {
            self.events.push(Event::Tools(GuestTools::default()));
        }
    }

    pub fn take_output(&mut self) -> Vec<Relay> {
        std::mem::take(&mut self.out)
    }

    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    pub fn receive(&mut self, message: Relay) {
        match message {
            Relay::Opened {
                channel,
                commands: true,
            } => {
                self.programs.insert(channel, Program::default());
            }
            Relay::Closed { channel } => {
                let name = self
                    .programs
                    .remove(&channel)
                    .and_then(|program| program.name);
                if name.is_some() && name == self.resolution.server {
                    self.resolution.server = None;
                    self.resolution_changed();
                }
                if name.as_deref() == Some(DAEMON) {
                    self.tools = GuestTools::default();
                    self.events.push(Event::Tools(GuestTools::default()));
                }
                self.copy_paste.detach(channel);
            }
            Relay::Request { channel, text } => {
                let text = self.request(&text);
                self.out.push(Relay::Reply { channel, text });
            }
            Relay::Result { channel, text } => self.result(channel, &text),
            Relay::Opened { .. } | Relay::Reply { .. } | Relay::Command { .. } => {}
        }
    }

    pub fn power(&mut self, restart: bool) -> bool {
        let command = if restart { "OS_Reboot" } else { "OS_Halt" };
        self.command_to(DAEMON, command)
    }

    pub fn topology(&mut self, heads: &[(u32, u32)]) -> bool {
        self.resolution.heads = heads.to_vec();
        self.send_topology()
    }

    fn send_topology(&mut self) -> bool {
        let Some(server) = self.resolution.server.clone() else {
            return false;
        };
        let text = match (self.resolution.topology, &self.resolution.heads[..]) {
            (_, []) => return false,
            (true, heads) => {
                let mut text = format!("DisplayTopology_Set {}", heads.len());
                let mut x = 0;
                for &(width, height) in heads {
                    let _ = write!(text, " , {x} 0 {width} {height}");
                    x += width;
                }
                text
            }
            (false, &[(width, height), ..]) => format!("Resolution_Set {width} {height}"),
        };
        self.resolution.set && self.command_to(&server, &text)
    }

    pub fn tools(&self) -> &GuestTools {
        &self.tools
    }

    pub fn copy_paste(&self) -> bool {
        self.copy_paste.ready()
    }

    pub fn push_clipboard(&mut self, clip: &Clip) {
        self.copy_paste.push(clip, &mut self.out);
    }

    pub fn request_clipboard(&mut self) {
        self.copy_paste.request(&mut self.out);
    }

    fn command(&mut self, channel: u16, text: &str) {
        self.out.push(Relay::Command {
            channel,
            text: text.as_bytes().to_vec(),
        });
    }

    fn command_to(&mut self, name: &str, text: &str) -> bool {
        let channel = self
            .programs
            .iter()
            .find(|(_, program)| program.name.as_deref() == Some(name))
            .map(|(channel, _)| *channel);
        channel.map(|channel| self.command(channel, text)).is_some()
    }

    /// What a program sent on its TCLO channel: nothing as it starts
    /// polling, which the host answers by resetting it, or a command's
    /// result.
    fn result(&mut self, channel: u16, text: &[u8]) {
        let text = text.strip_suffix(&[0]).unwrap_or(text);
        let program = self.programs.entry(channel).or_default();
        if !program.reset {
            program.reset = true;
            self.command(channel, "reset");
            return;
        }
        let Some(name) = text.strip_prefix(b"OK ATR ") else {
            return;
        };
        let name = String::from_utf8_lossy(name).into_owned();
        program.name = Some(name.clone());
        // A program started again replaces its channel from before.
        self.programs
            .retain(|other, program| *other == channel || program.name.as_ref() != Some(&name));
        self.command(channel, "Capabilities_Register");
        match name.as_str() {
            DAEMON => {
                // The guest's clock follows the host's, stepping back too, as
                // after a restore.
                self.command(channel, "Set_Option synctime 1");
                self.command(channel, "Time_Synchronize 1");
                self.command(channel, "Set_Option broadcastIP 1");
            }
            USER_SERVICE => {
                self.copy_paste.attach(channel);
                self.command(channel, "Set_Option copypaste 1");
            }
            _ => {}
        }
    }

    fn request(&mut self, text: &[u8]) -> Vec<u8> {
        let text = match text.iter().position(|&byte| byte == b' ') {
            Some(_) => text,
            None => text.strip_suffix(&[0]).unwrap_or(text),
        };
        let (command, args) = match text.iter().position(|&byte| byte == b' ') {
            Some(space) => (&text[..space], &text[space + 1..]),
            None => (text, &[][..]),
        };
        if command == copy_paste::TRANSPORT {
            if let Some((clip, changed)) = self.copy_paste.packet(args, &mut self.out) {
                self.events.push(Event::Clipboard(clip, changed));
            }
            return b"1 ".to_vec();
        }
        if command == b"SetGuestInfo" {
            return self.guest_info(args);
        }
        // A text request carries its string's terminator.
        let args = String::from_utf8_lossy(args.strip_suffix(&[0]).unwrap_or(args));
        let reply: &[u8] = match &*String::from_utf8_lossy(command) {
            "vmx.capability.copypaste_version" => b"1 4",
            // Drags stay with Thufur Tools.
            "vmx.capability.dnd_version" => UNKNOWN,
            "dnd.is.active" => b"1 0",
            "info-set" => {
                self.info(&args);
                b"1 "
            }
            "tools.capability.resolution_set" => {
                self.resolution.set = args == "1";
                self.resolution_changed();
                b"1 "
            }
            "tools.capability.display_topology_set" => {
                self.resolution.topology = args.parse::<u32>().is_ok_and(|version| version > 0);
                b"1 "
            }
            "tools.capability.resolution_server" => {
                if let Some((name, on)) = args.split_once(' ') {
                    if on == "1" {
                        self.resolution.server = Some(name.to_owned());
                    } else if self.resolution.server.as_deref() == Some(name) {
                        self.resolution.server = None;
                    }
                    self.resolution_changed();
                }
                b"1 "
            }
            command
                if command == "log"
                    || command == "SetGuestDiskInfo"
                    || command.starts_with("tools.capability.")
                    || command.starts_with("tools.set.version")
                    || command == "tools.os.statechange.status" =>
            {
                b"1 "
            }
            // vmwgfx keeps vblanks of its own, which Linux compositors pace
            // their frames by, only where the host asks for them.
            "info-get" if args == VBLANK => b"1 1",
            "info-get" => b"0 No value found",
            _ => UNKNOWN,
        };
        reply.to_vec()
    }

    /// `guestinfo.KEY VALUE`, of which the tools' description and the
    /// address the guest broadcasts are kept. The tools broadcast it only
    /// as the host asks, when the guest may have none yet.
    fn info(&mut self, args: &str) {
        let (key, value) = args.split_once(' ').unwrap_or((args, ""));
        let value = Some(value.trim().to_owned()).filter(|value| !value.is_empty());
        match key {
            "guestinfo.vmtools.description" => self.set(|tools| &mut tools.tools, value),
            "guestinfo.ip" => self.set(|tools| &mut tools.address, value),
            _ => {}
        }
    }

    /// `SetGuestInfo  TYPE VALUE`: the host name, the system's name and the
    /// guest's address are kept. The system's name is the detailed record's
    /// pretty name; a record without one is declined, so that the guest
    /// sends its full name as text. The address comes from the adapters'
    /// record, which the tools send again whenever it changes.
    fn guest_info(&mut self, args: &[u8]) -> Vec<u8> {
        let args = &args[args.iter().take_while(|&&byte| byte == b' ').count()..];
        let (kind, record) = match args.iter().position(|&byte| byte == b' ') {
            Some(space) => (&args[..space], &args[space + 1..]),
            None => (args, &[][..]),
        };
        if kind == b"10" {
            if let Some(addresses) = nic_info::addresses(record) {
                let address = nic_info::primary(&addresses).map(|address| address.to_string());
                self.set(|tools| &mut tools.address, address);
            }
            return b"1 ".to_vec();
        }
        let raw = String::from_utf8_lossy(record.strip_suffix(&[0]).unwrap_or(record));
        let raw = raw.as_ref();
        let value = Some(raw.trim().to_owned()).filter(|value| !value.is_empty());
        match &*String::from_utf8_lossy(kind) {
            "1" => self.set(|tools| &mut tools.host_name, value),
            "5" => self.set(|tools| &mut tools.system, value),
            "11" => {
                let pretty = raw
                    .split("prettyName='")
                    .nth(1)
                    .and_then(|rest| rest.split('\'').next())
                    .filter(|name| !name.is_empty());
                let Some(pretty) = pretty else {
                    return UNKNOWN.to_vec();
                };
                self.set(|tools| &mut tools.system, Some(pretty.to_owned()));
            }
            _ => {}
        }
        b"1 ".to_vec()
    }

    fn resolution_changed(&mut self) {
        let resolution = self.resolution.set && self.resolution.server.is_some();
        if self.tools.resolution != resolution {
            self.tools.resolution = resolution;
            self.events.push(Event::Tools(self.tools.clone()));
            if resolution {
                self.send_topology();
            }
        }
    }

    fn set(&mut self, field: fn(&mut GuestTools) -> &mut Option<String>, value: Option<String>) {
        if *field(&mut self.tools) != value {
            *field(&mut self.tools) = value;
            self.events.push(Event::Tools(self.tools.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands(rpc: &mut Rpc) -> Vec<String> {
        rpc.take_output()
            .into_iter()
            .filter_map(|relay| match relay {
                Relay::Command { text, .. } => Some(String::from_utf8_lossy(&text).into_owned()),
                _ => None,
            })
            .collect()
    }

    fn reply(rpc: &mut Rpc, text: impl AsRef<[u8]>) -> String {
        rpc.receive(Relay::Request {
            channel: 9,
            text: text.as_ref().to_vec(),
        });
        // Commands the request led to stay for `commands`.
        let mut output = rpc.take_output();
        let reply = output.pop();
        rpc.out = output;
        match reply {
            Some(Relay::Reply { text, .. }) => String::from_utf8_lossy(&text).into_owned(),
            _ => panic!("no reply"),
        }
    }

    #[test]
    fn the_daemon_registers_and_takes_power_operations() {
        let mut rpc = Rpc::default();
        assert!(!rpc.power(false));
        rpc.receive(Relay::Opened {
            channel: 2,
            commands: true,
        });
        rpc.receive(Relay::Result {
            channel: 2,
            text: Vec::new(),
        });
        assert_eq!(commands(&mut rpc), ["reset"]);
        rpc.receive(Relay::Result {
            channel: 2,
            text: b"OK ATR toolbox".to_vec(),
        });
        assert_eq!(
            commands(&mut rpc),
            [
                "Capabilities_Register",
                "Set_Option synctime 1",
                "Time_Synchronize 1",
                "Set_Option broadcastIP 1"
            ]
        );
        assert_eq!(reply(&mut rpc, "SetGuestInfo  11 x"), "0 Unknown command");
        assert_eq!(reply(&mut rpc, "SetGuestInfo  5 Linux 7.3 openSUSE"), "1 ");
        let detailed =
            "SetGuestInfo  11 \u{1}\0\0\0x familyName='Linux' prettyName='openSUSE Tumbleweed'";
        assert_eq!(reply(&mut rpc, detailed), "1 ");
        assert_eq!(reply(&mut rpc, "info-set guestinfo.ip 10.0.2.15\0"), "1 ");
        assert_eq!(reply(&mut rpc, "vmx.capability.copypaste_version"), "1 4");
        assert_eq!(reply(&mut rpc, "no.such.thing"), "0 Unknown command");
        assert_eq!(
            reply(&mut rpc, "info-get guestinfo.vmwgfx.vkms_enable"),
            "1 1"
        );
        assert_eq!(
            reply(&mut rpc, "info-get guestinfo.other"),
            "0 No value found"
        );
        let last = rpc
            .take_events()
            .into_iter()
            .rev()
            .find_map(|event| match event {
                Event::Tools(tools) => Some(tools),
                Event::Clipboard(..) => None,
            });
        let tools = last.unwrap();
        assert_eq!(tools.system.as_deref(), Some("openSUSE Tumbleweed"));
        assert_eq!(tools.address.as_deref(), Some("10.0.2.15"));
        assert!(rpc.power(true));
        assert_eq!(commands(&mut rpc), ["OS_Reboot"]);
        assert!(!rpc.topology(&[(1280, 800)]));
        for capability in [
            "tools.capability.resolution_server toolbox 1",
            "tools.capability.resolution_server toolbox-dnd 0",
            "tools.capability.display_topology_set 2",
            "tools.capability.resolution_set 1",
        ] {
            assert_eq!(reply(&mut rpc, capability), "1 ");
        }
        assert_eq!(commands(&mut rpc), ["DisplayTopology_Set 1 , 0 0 1280 800"]);
        assert!(rpc.topology(&[(1280, 800), (1024, 768)]));
        assert_eq!(
            commands(&mut rpc),
            ["DisplayTopology_Set 2 , 0 0 1280 800 , 1280 0 1024 768"]
        );
        rpc.receive(Relay::Closed { channel: 2 });
        assert!(!rpc.topology(&[(1280, 800)]));
    }
}
