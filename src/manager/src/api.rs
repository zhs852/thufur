use crate::{
    config::{Architecture, Config, Guest},
    session::{State, Status},
    storage::{DiskEntry, ImageSource, Machine, setup::Setup},
    ves,
};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, process::Command};
use thufur_platform::hypervisor::Obstacle;
use uuid::Uuid;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    pub vmm: PathBuf,
    pub firmware: PathBuf,
    pub backend: PathBuf,
    /// The Thufur Tools image, which a machine's optical drive takes once
    /// automatic setup's disk ejects.
    #[serde(default)]
    pub tools: Option<PathBuf>,
    /// Whether removed storage and deleted machines go to the Trash, as in
    /// the app; without, they are deleted.
    #[serde(default = "keeps_trash")]
    pub trash: bool,
    /// By default `Logs/Global` beside the library.
    #[serde(default)]
    pub logs: Option<PathBuf>,
}

fn keeps_trash() -> bool {
    true
}

impl Resources {
    pub(crate) fn vmm_command(&self) -> Command {
        let mut command = Command::new(&self.vmm);
        crate::host::hide_console(&mut command);
        command
    }
}

#[derive(Serialize)]
pub struct MachineView {
    #[serde(flatten)]
    pub machine: Machine,
    pub state: State,
    /// Whether the package is outside the library, opened where it is.
    pub linked: bool,
    /// Why it runs on the translator, more slowly than it could.
    pub obstacle: Option<Obstacle>,
}

impl MachineView {
    /// Whether the guest's Thufur Tools are older than the app's, or, on
    /// Windows for ARM64, run without the display driver an update installs.
    pub fn tools_need_update(&self) -> bool {
        let (config, state) = (&self.machine.config, &self.state);
        state.tools_outdated
            || (config.guest.kind == Guest::Windows
                && config.hardware.architecture == Architecture::Aarch64
                && state.tools.is_some()
                && !state.native_display_active)
    }

    /// Whether a snapshot can be taken now, which needs a disk.
    pub fn can_take_snapshot(&self) -> bool {
        matches!(
            self.state.status,
            Status::Stopped | Status::Running | Status::Paused | Status::Saved
        ) && self.machine.config.storage.disks().next().is_some()
    }
}

/// A snapshot as the app lists it.
#[derive(Deserialize, Serialize)]
pub struct SnapshotView {
    #[serde(flatten)]
    pub snapshot: thufur_config::snapshot::Snapshot,
    /// The picture of its screen, which only one of a running machine has.
    pub preview: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    List,
    /// What seamless mode follows of a running machine's desktop, which
    /// changes apart from the list.
    Desktop {
        id: Uuid,
    },
    Preset {
        guest: Guest,
    },
    /// `config` moved to `architecture`, with UEFI if `uefi`, as
    /// [`Config::select`] moves it.
    Select {
        config: Config,
        architecture: Architecture,
        #[serde(default)]
        uefi: bool,
    },
    /// `config` without the devices its guest has no drivers for.
    DropUnrecommended {
        config: Config,
    },
    /// Sorts files chosen to import beside the machine's optical `images`
    /// and `floppies`.
    InspectMedia {
        paths: Vec<PathBuf>,
        images: Vec<String>,
        floppies: Vec<String>,
    },
    /// The size of the disk `disk`, by its entry in the storage list.
    DiskInfo {
        id: Uuid,
        disk: String,
    },
    Create {
        config: Config,
        images: Vec<ImageSource>,
        floppies: Vec<ImageSource>,
        disks: Vec<DiskEntry>,
        /// Automatic setup's account, for a Windows machine.
        #[serde(default)]
        setup: Option<Setup>,
    },
    /// Opens a package where it is, `resolution` saying how when its
    /// identity is a machine's that is not available.
    Open {
        path: PathBuf,
        #[serde(default)]
        resolution: Option<crate::manager::Resolution>,
    },
    /// Reads again a package of the library's that could not be read.
    Reload {
        path: PathBuf,
    },
    /// Follows a linked package to where the app found it.
    Relink {
        id: Uuid,
        path: PathBuf,
    },
    /// Copies a machine into the library as one of its own.
    Duplicate {
        id: Uuid,
        name: String,
    },
    /// Moves a machine's package into the library, or, linked, into a folder.
    Move {
        id: Uuid,
        #[serde(default)]
        destination: Option<PathBuf>,
    },
    /// Stops the copy or import that makes or changes machine `id`, which
    /// then fails as cancelled and leaves what it had as it was.
    Cancel {
        id: Uuid,
    },
    /// Removes a linked machine from the library, keeping its package.
    Unlink {
        id: Uuid,
    },
    Update {
        config: Config,
        images: Vec<ImageSource>,
        floppies: Vec<ImageSource>,
        disks: Vec<DiskEntry>,
    },
    Delete {
        id: Uuid,
    },
    Start {
        id: Uuid,
    },
    Pause {
        id: Uuid,
    },
    Peripherals {
        id: Uuid,
    },
    ChangeMedia {
        id: Uuid,
        device: String,
        image: Option<PathBuf>,
    },
    Sharing {
        id: Uuid,
        config: crate::sharing::Config,
    },
    /// Gives a running machine a USB device of the host's: the host's handle
    /// for it, as `UsbAccessory::accessory`, its ID `device`, which names it
    /// from then on, and the name the app shows.
    UsbAttach {
        id: Uuid,
        device: u64,
        name: String,
        accessory: Vec<u8>,
    },
    UsbDetach {
        id: Uuid,
        device: u64,
    },
    /// The host's USB devices the user gave the app, which its agents list
    /// and give to machines.
    UsbDevices {
        devices: Vec<UsbAccessory>,
    },
    Resume {
        id: Uuid,
    },
    Stop {
        id: Uuid,
    },
    Restart {
        id: Uuid,
    },
    ForceStop {
        id: Uuid,
    },
    SaveState {
        id: Uuid,
    },
    CommitState {
        id: Uuid,
        generation: u64,
    },
    CancelState {
        id: Uuid,
        error: String,
        generation: u64,
    },
    WaitSaved {
        ids: Vec<Uuid>,
    },
    Restore {
        id: Uuid,
    },
    DiscardState {
        id: Uuid,
    },
    /// The machine's snapshots, the newest first.
    Snapshots {
        id: Uuid,
    },
    /// Takes a snapshot of a machine, stopped or running, which then goes on.
    CreateSnapshot {
        id: Uuid,
        name: String,
    },
    /// Returns a stopped machine to `snapshot`.
    RestoreSnapshot {
        id: Uuid,
        snapshot: Uuid,
    },
    RenameSnapshot {
        id: Uuid,
        snapshot: Uuid,
        name: String,
    },
    /// Deletes a snapshot; a running machine's disks give up its space once
    /// it stopped.
    DeleteSnapshot {
        id: Uuid,
        snapshot: Uuid,
    },
    /// A key going down or up, by its USB HID keyboard usage.
    Key {
        id: Uuid,
        usage: u8,
        down: bool,
    },
    Pointer {
        id: Uuid,
        /// Absolute desktop coordinates normalized to 0..=32767.
        x: u16,
        y: u16,
        dx: i32,
        dy: i32,
        buttons: u8,
        /// Moves by `dx` and `dy` instead, as a mouse does, while the guest
        /// holds the pointer.
        #[serde(default)]
        relative: bool,
    },
    /// The wheel's turn, as the VMM's request has it.
    Wheel {
        id: Uuid,
        vertical: i16,
        horizontal: i16,
    },
    Release {
        id: Uuid,
    },
    DisplayInfo {
        id: Uuid,
        info: crate::display::Info,
    },
    Ves {
        id: Uuid,
        control: ves::Control,
    },
    Focus {
        id: Uuid,
        focused: bool,
    },
    /// Files dragged across the machine's view, at a position in a guest
    /// head's pixels.
    Drag {
        id: Uuid,
        event: Drag,
    },
    Seamless {
        id: Uuid,
        on: bool,
    },
    /// Whether the console shows the guest's pointer as the host's own, so
    /// that its pictures leave the guest's out.
    HostPointer {
        id: Uuid,
        on: bool,
    },
    Window {
        id: Uuid,
        window: u64,
        control: WindowControl,
    },
    Media {
        id: Uuid,
        command: thufur_guest::protocol::message::MediaCommand,
    },
    Artwork {
        id: Uuid,
    },
    Applications {
        id: Uuid,
    },
    WindowIcons {
        id: Uuid,
    },
    Tray {
        id: Uuid,
    },
    /// Clicks an icon of the guest's notification area, whose program shows
    /// what it opens at that place on head `head`.
    TrayClick {
        id: Uuid,
        icon: u32,
        click: thufur_guest::protocol::message::TrayClick,
        head: u32,
        x: u32,
        y: u32,
    },
    /// Closes the menu the last secondary click on an icon of the guest's
    /// notification area opened, if it is still open.
    TrayDismiss {
        id: Uuid,
    },
    Launch {
        id: Uuid,
        application: u32,
    },
    Agents {
        socket: Option<PathBuf>,
    },
    /// Whether agents are allowed and which clients are connected.
    AgentStatus,
    DisconnectAgent {
        id: Uuid,
    },
    Logs {
        id: Option<Uuid>,
    },
    ReadLog {
        id: Option<Uuid>,
        session: Uuid,
    },
    /// The log as the user shares it, without private paths and request
    /// arguments.
    ExportLog {
        id: Option<Uuid>,
        session: Uuid,
    },
    ClearLogs {
        id: Option<Uuid>,
    },
    Shutdown,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UsbAccessory {
    pub id: u64,
    pub name: String,
    pub vendor: u16,
    pub product: u16,
    /// `low`, `full`, `high` or `super`.
    pub speed: String,
    /// The XPC representation on macOS, the usbfs node on Linux or, on
    /// Windows, the path of the device's own WinUSB interface or else its
    /// instance ID. Texts are UTF-8.
    pub accessory: Vec<u8>,
}

/// What the app asks of a guest window, in its head's pixels.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WindowControl {
    Activate,
    Frame {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
    Minimize,
    Close,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "drag", rename_all = "snake_case", deny_unknown_fields)]
pub enum Drag {
    /// Files from the host entered the view.
    Enter {
        paths: Vec<PathBuf>,
        head: u32,
        x: u32,
        y: u32,
    },
    Move {
        head: u32,
        x: u32,
        y: u32,
    },
    Drop,
    Leave,
    /// The pointer left the view with a button held.
    Query {
        head: u32,
        x: u32,
        y: u32,
    },
}

#[cfg(test)]
mod tests {
    use super::Request;

    /// `flatten` beside `deny_unknown_fields` refuses every field it would
    /// flatten, so requests the app sends are checked as text.
    #[test]
    fn the_apps_nested_requests_parse() {
        let id = "00000000-0000-0000-0000-000000000000";
        for body in [
            r#""operation":"drag","event":{"drag":"leave"}"#,
            r#""operation":"drag","event":{"drag":"move","head":0,"x":1,"y":2}"#,
            r#""operation":"window","window":7,"control":{"kind":"activate"}"#,
            r#""operation":"window","window":7,"control":{"kind":"frame","x":-1,"y":2,"width":3,"height":4}"#,
            r#""operation":"media","command":"Toggle""#,
            r#""operation":"media","command":{"Seek":12}"#,
            r#""operation":"tray_click","icon":3,"click":"Right","head":0,"x":640,"y":12"#,
        ] {
            let text = format!(r#"{{"id":"{id}",{body}}}"#);
            serde_json::from_str::<Request>(&text).expect(&text);
        }
    }
}

/// The icon of what one of the guest's windows belongs to, for the launcher.
#[derive(Clone, Serialize)]
pub struct GuestWindowIcon {
    pub window: u64,
    /// As a PNG, in Base64.
    pub icon: String,
}

/// An icon of the guest's notification area, for the launcher.
#[derive(Clone, Serialize)]
pub struct GuestTrayIcon {
    pub id: u32,
    pub tip: String,
    /// Whether Windows shows it on the taskbar rather than among the hidden
    /// icons.
    pub promoted: bool,
    /// Its image as a PNG, in Base64, once the guest sent it.
    pub image: Option<String>,
}

/// An application the guest can open, for the launcher.
#[derive(Clone, Serialize)]
pub struct GuestApplication {
    pub id: u32,
    pub name: String,
    /// Its icon as a PNG, in Base64, once the guest sent it.
    pub icon: Option<String>,
}
