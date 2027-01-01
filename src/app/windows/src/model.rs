use crate::{
    agents::used_by,
    app::shared,
    i18n::{tr, tr_f},
};
use thufur_manager::{
    MachineView, Obstacle, Request,
    config::{
        Architecture, BlackBerryDevice, Guest, NetworkMode, clipboard::Clipboard,
        graphics::Identity,
    },
    session::Status,
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Start,
    ShutDown,
    TurnOff,
    Reset,
    Pause,
    Resume,
    Save,
    Restore,
    DeleteSavedState,
    Delete,
    Duplicate,
    Move,
    Snapshots,
}

impl Operation {
    const ALL: [Self; 12] = [
        Self::Start,
        Self::ShutDown,
        Self::TurnOff,
        Self::Reset,
        Self::Pause,
        Self::Resume,
        Self::Save,
        Self::Restore,
        Self::DeleteSavedState,
        Self::Delete,
        Self::Duplicate,
        Self::Move,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::ShutDown => "shut-down",
            Self::TurnOff => "turn-off",
            Self::Reset => "reset",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Save => "save",
            Self::Restore => "restore",
            Self::DeleteSavedState => "delete-saved-state",
            Self::Delete => "delete",
            Self::Duplicate => "duplicate",
            Self::Move => "move",
            Self::Snapshots => "snapshots",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|operation| operation.key() == key)
    }

    pub fn request(self, id: Uuid) -> Option<Request> {
        Some(match self {
            Self::Start => Request::Start { id },
            Self::ShutDown => Request::Stop { id },
            Self::TurnOff => Request::ForceStop { id },
            Self::Reset => Request::Restart { id },
            Self::Pause => Request::Pause { id },
            Self::Resume => Request::Resume { id },
            Self::Save => Request::SaveState { id },
            Self::Restore => Request::Restore { id },
            Self::DeleteSavedState => Request::DiscardState { id },
            Self::Delete => Request::Delete { id },
            Self::Duplicate | Self::Move | Self::Snapshots => return None,
        })
    }

    /// Its failure is the library's to tell, not the run's.
    pub fn library(self) -> bool {
        matches!(
            self,
            Self::Delete | Self::Duplicate | Self::Move | Self::Snapshots
        )
    }

    pub fn transfers(self) -> bool {
        matches!(self, Self::Duplicate | Self::Move)
    }

    /// The guest can still prompt the user after a shutdown request.
    pub fn activity(self) -> Option<&'static str> {
        Some(match self {
            Self::Start => tr("StatusStarting"),
            Self::Restore => tr("StatusRestoring"),
            Self::Pause => tr("StatusPausing"),
            Self::Resume => tr("StatusResuming"),
            Self::Save => tr("StatusSaving"),
            Self::Delete => tr("StatusDeleting"),
            Self::Duplicate => tr("StatusDuplicating"),
            Self::Move => tr("StatusMoving"),
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Start => tr("CommandStart"),
            Self::ShutDown => tr("CommandShutDown"),
            Self::TurnOff => tr("CommandTurnOff"),
            Self::Reset => tr("CommandReset"),
            Self::Pause => tr("CommandPause"),
            Self::Resume => tr("CommandResume"),
            Self::Save => tr("CommandSave"),
            Self::Restore => tr("CommandRestore"),
            Self::DeleteSavedState => tr("CommandDeleteSavedState"),
            Self::Delete => tr("CommandDelete"),
            Self::Duplicate => tr("CommandDuplicate"),
            Self::Move => tr("CommandMove"),
            Self::Snapshots => tr("Snapshots"),
        }
    }

    pub fn starting(status: Status) -> Option<Self> {
        match status {
            Status::Stopped => Some(Self::Start),
            Status::Saved => Some(Self::Restore),
            Status::Paused => Some(Self::Resume),
            _ => None,
        }
    }

    pub fn allowed(self, status: Status) -> bool {
        match self {
            Self::Start => status == Status::Stopped,
            Self::Restore | Self::DeleteSavedState => status == Status::Saved,
            Self::Resume => status == Status::Paused,
            Self::Pause | Self::Reset => status == Status::Running,
            Self::Save | Self::ShutDown => matches!(status, Status::Running | Status::Paused),
            Self::TurnOff => status.active() && status != Status::Saving,
            Self::Delete | Self::Duplicate | Self::Move => !status.active(),
            Self::Snapshots => true,
        }
    }
}

pub fn confirmation(operation: Operation) -> Option<(&'static str, &'static str, &'static str)> {
    Some(match operation {
        Operation::TurnOff => (
            tr("ConfirmTurnOffTitle"),
            tr("ConfirmTurnOff"),
            operation.label(),
        ),
        Operation::ShutDown => (
            tr("ConfirmShutDownTitle"),
            tr("ConfirmShutDown"),
            operation.label(),
        ),
        Operation::Reset => (
            tr("ConfirmResetTitle"),
            tr("ConfirmReset"),
            operation.label(),
        ),
        Operation::DeleteSavedState => (
            tr("ConfirmDeleteSavedStateTitle"),
            tr("ConfirmDeleteSavedState"),
            tr("CommandDelete"),
        ),
        _ => return None,
    })
}

pub fn status(status: Status) -> &'static str {
    match status {
        Status::Stopped => tr("StatusOff"),
        Status::Starting => tr("StatusStarting"),
        Status::Running => tr("StatusRunning"),
        Status::Paused => tr("StatusPaused"),
        Status::Saving => tr("StatusSaving"),
        Status::Saved => tr("StatusSaved"),
        Status::Stopping => tr("StatusShuttingDown"),
    }
}

pub fn guest(guest: Guest) -> &'static str {
    match guest {
        Guest::Windows => "Windows",
        Guest::Linux => "Linux",
        Guest::BlackBerry10 => "BlackBerry 10",
        Guest::Other => tr("GuestOther"),
    }
}

pub fn architecture(architecture: Architecture) -> &'static str {
    match architecture {
        Architecture::X86 => "x86",
        Architecture::X86_64 => "x64",
        Architecture::Aarch64 => "Arm64",
    }
}

pub fn obstacle(obstacle: Obstacle) -> String {
    match obstacle {
        Obstacle::Absent => tr("ObstacleAbsent").into(),
        Obstacle::Off | Obstacle::Denied => tr("ObstacleOff").into(),
        Obstacle::Incomplete => tr_f("ObstacleIncomplete", &[]),
    }
}

pub fn network(mode: NetworkMode) -> &'static str {
    match mode {
        NetworkMode::Nat => "NAT",
        NetworkMode::Bridged => tr("NetworkBridged"),
    }
}

pub fn identity(identity: Identity) -> &'static str {
    match identity {
        Identity::Automatic => tr("Automatic"),
        Identity::Thufur => "Thufur",
    }
}

pub fn clipboard(clipboard: Clipboard) -> &'static str {
    match clipboard {
        Clipboard::Off => tr("ClipboardOff"),
        Clipboard::Both => tr("ClipboardBoth"),
        Clipboard::ToGuest => tr("ClipboardToGuest"),
        Clipboard::ToHost => tr("ClipboardToHost"),
    }
}

pub fn blackberry_device(device: BlackBerryDevice) -> String {
    use BlackBerryDevice::*;
    let size = |size| [("size", size)];
    match device {
        AllTouch1280x768 => tr_f("DeviceAllTouch", &size("1280 × 768")),
        AllTouch1280x720 => tr_f("DeviceAllTouch", &size("1280 × 720")),
        Keyboard720x720 => tr_f("DeviceKeyboard", &size("720 × 720")),
        Keyboard1440x1440 => tr_f("DeviceKeyboard", &size("1440 × 1440")),
        Classic720x720 => tr_f("DeviceClassic", &size("720 × 720")),
    }
}

/// Windows writes binary units as MB and GB.
pub fn memory(megabytes: u32) -> String {
    if megabytes >= 1024 && megabytes.is_multiple_of(1024) {
        tr_f(
            "SizeGigabytes",
            &[("size", &(megabytes / 1024).to_string())],
        )
    } else {
        tr_f("SizeMegabytes", &[("size", &megabytes.to_string())])
    }
}

pub fn size(bytes: u64) -> String {
    let megabytes = bytes.div_ceil(1 << 20);
    if megabytes < 1024 {
        return tr_f("SizeMegabytes", &[("size", &megabytes.to_string())]);
    }
    let size = format!("{:.1}", megabytes as f64 / 1024.0);
    tr_f(
        "SizeGigabytes",
        &[("size", size.strip_suffix(".0").unwrap_or(&size))],
    )
}

pub fn state(view: &MachineView) -> String {
    let id = view.machine.config.id;
    let activity = shared().operation(id).and_then(Operation::activity);
    (activity.map(str::to_owned))
        .or_else(|| shared().agent(id).map(|agent| used_by(&agent)))
        .or_else(|| {
            let failed = view.state.status == Status::Stopped && shared().failure(view).is_some();
            failed.then(|| tr("ErrorTitle").to_owned())
        })
        .unwrap_or_else(|| status(view.state.status).to_owned())
}
