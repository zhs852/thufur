//! What the library shows of a machine in words, and the operations the app
//! runs on one, as the manager takes them.
use crate::i18n::{gettext, gettext_f};
use std::path::PathBuf;
use thufur_manager::{
    MachineView, Request,
    config::{
        Architecture, BlackBerryDevice, Chipset, Guest, NetworkMode, NetworkModel, SoundModel,
        clipboard::Clipboard, graphics::Identity,
    },
    session::{State, Status},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Start,
    Stop,
    ForceStop,
    Reset,
    Pause,
    Resume,
    SaveState,
    Restore,
    DiscardState,
    Trash,
    Duplicate,
    Move,
}

impl Operation {
    /// The request of an operation that takes nothing but the machine.
    pub fn request(self, id: Uuid) -> Option<Request> {
        Some(match self {
            Self::Start => Request::Start { id },
            Self::Stop => Request::Stop { id },
            Self::ForceStop => Request::ForceStop { id },
            Self::Reset => Request::Restart { id },
            Self::Pause => Request::Pause { id },
            Self::Resume => Request::Resume { id },
            Self::SaveState => Request::SaveState { id },
            Self::Restore => Request::Restore { id },
            Self::DiscardState => Request::DiscardState { id },
            Self::Trash => Request::Delete { id },
            Self::Duplicate | Self::Move => return None,
        })
    }

    /// Whether it changes the library rather than a run, so that its
    /// failure is the library's to tell.
    pub fn library(self) -> bool {
        matches!(self, Self::Trash | Self::Duplicate | Self::Move)
    }

    /// Whether it copies the machine's package, which shows its progress.
    pub fn transfers(self) -> bool {
        matches!(self, Self::Duplicate | Self::Move)
    }

    /// What the machine shows while it runs. Shutting down shows nothing of
    /// its own: it only presses the power button, and the guest shows what
    /// it does until it powers off.
    pub fn activity(self) -> Option<&'static str> {
        Some(match self {
            Self::Start | Self::Restore => gettext("Starting…"),
            Self::Pause => gettext("Pausing…"),
            Self::Resume => gettext("Resuming…"),
            Self::SaveState => gettext("Saving…"),
            Self::Trash => gettext("Moving to Trash…"),
            Self::Duplicate => gettext("Copying…"),
            Self::Move => gettext("Moving…"),
            _ => return None,
        })
    }
}

/// Where a library item is: a machine, or a package that could not be read.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Key {
    Machine(Uuid),
    Package(PathBuf),
}

pub fn status(status: Status) -> &'static str {
    match status {
        Status::Stopped => gettext("Stopped"),
        Status::Starting => gettext("Starting…"),
        Status::Running => gettext("Running"),
        Status::Paused => gettext("Paused"),
        Status::Saving => gettext("Saving…"),
        Status::Saved => gettext("Saved"),
        Status::Stopping => gettext("Shutting Down…"),
    }
}

pub fn guest(guest: Guest) -> &'static str {
    match guest {
        Guest::Windows => "Windows",
        Guest::Linux => "Linux",
        Guest::BlackBerry10 => "BlackBerry 10",
        Guest::Other => gettext("Other"),
    }
}

pub fn guest_icon(guest: Guest) -> &'static str {
    match guest {
        Guest::BlackBerry10 => "phone-symbolic",
        _ => "computer-symbolic",
    }
}

pub fn architecture(architecture: Architecture) -> &'static str {
    match architecture {
        Architecture::X86 => "x86",
        Architecture::X86_64 => "x86-64",
        Architecture::Aarch64 => "Arm64",
    }
}

pub fn network(mode: NetworkMode) -> &'static str {
    match mode {
        NetworkMode::Nat => "NAT",
        NetworkMode::Bridged => gettext("Bridged"),
    }
}

pub fn chipset(chipset: Chipset) -> &'static str {
    match chipset {
        Chipset::I440fx => "i440FX",
        Chipset::Q35 => "Q35",
        Chipset::Virt => "Thufur Virt",
    }
}

pub fn sound_card(card: SoundModel) -> &'static str {
    match card {
        SoundModel::Hda => "Intel HD Audio",
        SoundModel::Ac97 => "AC97",
        SoundModel::Es1371 => "Ensoniq AudioPCI",
    }
}

pub fn network_adapter(adapter: NetworkModel) -> &'static str {
    match adapter {
        NetworkModel::Vmxnet3 => "VMware VMXNET3",
        NetworkModel::Rtl8139 => "Realtek RTL8139",
        NetworkModel::Pcnet => "AMD PCnet",
    }
}

pub fn identity(identity: Identity) -> &'static str {
    match identity {
        Identity::Automatic => gettext("Automatic"),
        Identity::Thufur => "Thufur",
    }
}

pub fn clipboard(clipboard: Clipboard) -> &'static str {
    match clipboard {
        Clipboard::Off => gettext("Off"),
        Clipboard::Both => gettext("Both Directions"),
        Clipboard::ToGuest => gettext("This Computer to Virtual Machine"),
        Clipboard::ToHost => gettext("Virtual Machine to This Computer"),
    }
}

pub fn blackberry_device(device: BlackBerryDevice) -> String {
    use BlackBerryDevice::*;
    let size = |size| [("size", size)];
    match device {
        AllTouch1280x768 => gettext_f("All-Touch ({size})", &size("1280 × 768")),
        AllTouch1280x720 => gettext_f("All-Touch ({size})", &size("1280 × 720")),
        Keyboard720x720 => gettext_f("Keyboard ({size})", &size("720 × 720")),
        Keyboard1440x1440 => gettext_f("Keyboard ({size})", &size("1440 × 1440")),
        Classic720x720 => gettext_f("Classic ({size})", &size("720 × 720")),
    }
}

/// The guest's address on its network, once its Tools tell it.
pub fn address(state: &State) -> Option<&str> {
    let thufur = (state.tools.as_ref()).and_then(|tools| tools.addresses.first());
    let vmware = (state.vmware_tools.as_ref()).and_then(|tools| tools.address.as_ref());
    thufur.or(vmware).map(String::as_str)
}

/// Whether the guest's Thufur Tools are older than the app's, or, on Windows
/// for ARM64, run without the display driver an update installs.
pub fn tools_need_update(view: &MachineView) -> bool {
    let (config, state) = (&view.machine.config, &view.state);
    state.tools_outdated
        || (config.guest.kind == Guest::Windows
            && config.hardware.architecture == Architecture::Aarch64
            && state.tools.is_some()
            && !state.native_display_active)
}
