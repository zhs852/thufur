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
    /// Mount after Windows Setup ejects its answer disk.
    #[serde(default)]
    pub tools: Option<PathBuf>,
    /// If false, removal permanently deletes packages and storage.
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
    /// Linked packages live outside the built-in library.
    pub linked: bool,
    pub obstacle: Option<Obstacle>,
}

impl MachineView {
    /// Updating Tools can restore a missing display driver on ARM64 Windows.
    pub fn tools_need_update(&self) -> bool {
        let (config, state) = (&self.machine.config, &self.state);
        state.tools_outdated
            || (config.guest.kind == Guest::Windows
                && config.hardware.architecture == Architecture::Aarch64
                && state.tools.is_some()
                && !state.native_display_active)
    }

    pub fn can_take_snapshot(&self) -> bool {
        matches!(
            self.state.status,
            Status::Stopped | Status::Running | Status::Paused | Status::Saved
        ) && self.machine.config.storage.disks().next().is_some()
    }
}

#[derive(Deserialize, Serialize)]
pub struct SnapshotView {
    #[serde(flatten)]
    pub snapshot: thufur_config::snapshot::Snapshot,
    /// Only live snapshots can have a preview.
    pub preview: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    List,
    /// Seamless desktop updates arrive independently of library changes.
    Desktop {
        id: Uuid,
    },
    Preset {
        guest: Guest,
    },
    Select {
        config: Config,
        architecture: Architecture,
        #[serde(default)]
        uefi: bool,
    },
    DropUnrecommended {
        config: Config,
    },
    InspectMedia {
        paths: Vec<PathBuf>,
        images: Vec<String>,
        floppies: Vec<String>,
    },
    DiskInfo {
        id: Uuid,
        disk: String,
    },
    Destination {
        path: PathBuf,
    },
    Create {
        destination: Option<PathBuf>,
        config: Config,
        floppies: Vec<ImageSource>,
        disks: Vec<DiskEntry>,
        #[serde(default)]
        setup: Option<Setup>,
    },
    /// When the original is offline, ask whether the package moved or was copied.
    Open {
        path: PathBuf,
        #[serde(default)]
        resolution: Option<crate::manager::Resolution>,
    },
    Reload {
        path: PathBuf,
    },
    Relink {
        id: Uuid,
        path: PathBuf,
    },
    Duplicate {
        destination: Option<PathBuf>,
        id: Uuid,
        name: String,
    },
    Move {
        id: Uuid,
        #[serde(default)]
        destination: Option<PathBuf>,
    },
    /// Cancellation leaves the original package intact.
    Cancel {
        id: Uuid,
    },
    /// Unlinking leaves the package on disk.
    Unlink {
        id: Uuid,
    },
    Update {
        config: Config,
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
    /// Subsequent USB requests refer to the host handle by device ID.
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
    /// Agents can only attach devices the user granted to the app.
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
    CreateSnapshot {
        id: Uuid,
        name: String,
    },
    RestoreSnapshot {
        id: Uuid,
        snapshot: Uuid,
    },
    RenameSnapshot {
        id: Uuid,
        snapshot: Uuid,
        name: String,
    },
    /// A running machine reclaims disk space after it stops.
    DeleteSnapshot {
        id: Uuid,
        snapshot: Uuid,
    },
    /// Keys use USB HID usage codes.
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
        /// Relative motion while the guest captures the pointer.
        #[serde(default)]
        relative: bool,
    },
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
    /// Drop coordinates use guest display pixels.
    Drag {
        id: Uuid,
        event: Drag,
    },
    Seamless {
        id: Uuid,
        on: bool,
    },
    /// Suppress the guest cursor in frames when the console draws it locally.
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
    Notifications,
    Tray {
        id: Uuid,
    },
    TrayClick {
        id: Uuid,
        icon: u32,
        click: thufur_guest::protocol::message::TrayClick,
        head: u32,
        x: u32,
        y: u32,
    },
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
    /// Exclude private paths and request arguments from shared logs.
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
    /// XPC data on macOS, a usbfs node on Linux, or a WinUSB path or instance ID on
    /// Windows. Paths and IDs use UTF-8.
    pub accessory: Vec<u8>,
}

/// Coordinates use guest display pixels.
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

    /// Serde rejects flattened fields under `deny_unknown_fields`.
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

#[derive(Clone, Serialize)]
pub struct GuestWindowIcon {
    pub window: u64,
    /// Base64-encoded PNG.
    pub icon: String,
}

#[derive(Clone, Serialize)]
pub struct GuestTrayIcon {
    pub id: u32,
    pub tip: String,
    /// Visible on the taskbar when true.
    pub promoted: bool,
    /// Base64-encoded PNG once available.
    pub image: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct GuestApplication {
    pub id: u32,
    pub name: String,
    /// Base64-encoded PNG once available.
    pub icon: Option<String>,
}
