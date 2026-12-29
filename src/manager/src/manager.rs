//! The VM library. Its index is locked only to look up, add or remove VMs.
//! Each VM serializes its own lifecycle and configuration operations, which
//! may copy or convert disks for minutes, while listing, other VMs and its
//! running session's controls stay available.
use crate::{
    MachineView, Request, Resources, SnapshotView, display,
    links::Links,
    logs,
    session::{self, Action, Session},
    storage::{self, Machine},
    transfer::{self, Transfer},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use thufur_config::bundle;
use thufur_guest::protocol::message::FirmwareSetting;
use thufur_vmm_protocol::Severity;
use uuid::Uuid;

/// The session of a machine that runs, or still stops.
fn active(vm: &Vm) -> Option<Arc<Session>> {
    vm.session()
        .filter(|session| session.state().status.active())
}

/// A package of the library's, or one opened elsewhere, that could not be
/// read, and why.
#[derive(Clone, Serialize)]
pub struct UnavailableMachine {
    pub path: PathBuf,
    pub error: String,
    /// The identity of a package opened elsewhere, which keeps its place
    /// while its disk is not connected.
    pub id: Option<Uuid>,
}

/// The library as the app shows it: its machines, the packages that could
/// not be read, and the copies and imports running, by the machine each
/// makes or changes.
#[derive(Serialize)]
pub struct Library {
    pub machines: Vec<MachineView>,
    pub unavailable: Vec<UnavailableMachine>,
    pub transfers: BTreeMap<Uuid, transfer::Progress>,
}

/// How to open a package whose identity is a machine's that is not
/// available: as that machine, moved, or as a copy with its own identity.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Replace,
    Copy,
}

pub struct Manager {
    root: PathBuf,
    logs: logs::Store,
    errors: logs::Archive,
    resources: Resources,
    machines: Mutex<BTreeMap<Uuid, Arc<Vm>>>,
    /// Held while a starting VM claims memory, graphics memory and host ports.
    launching: Mutex<()>,
    pub(crate) session_handles: SessionHandles,
    unavailable: Mutex<Vec<UnavailableMachine>>,
    links: Mutex<Links>,
    _library_lock: thufur_platform::DirectoryLock,
    pub(crate) updates: crate::updates::Channels,
    /// The manager itself, for a session that starts its machine again.
    this: Weak<Manager>,
    /// The host's USB devices the app last said the user gave it.
    usb: Mutex<Vec<crate::api::UsbAccessory>>,
    /// The copies and imports running now, by the machine each makes or
    /// changes.
    transfers: Mutex<BTreeMap<Uuid, Arc<Transfer>>>,
    /// Whether agents may use the machines, which decides the idle pause of
    /// machines that leave it to the default.
    agents_enabled: Arc<AtomicBool>,
}

impl Manager {
    /// Records whether agents may use the machines, for the sessions that
    /// leave their idle pause unset.
    pub(crate) fn set_agents_enabled(&self, on: bool) {
        self.agents_enabled.store(on, Ordering::Release);
    }
}

/// One VM. `operation` is held for a whole lifecycle or configuration
/// operation; the others only while reading or replacing their value.
struct Vm {
    operation: Mutex<()>,
    machine: Mutex<Machine>,
    session: Mutex<Option<Arc<Session>>>,
    logs: Mutex<Option<(logs::Store, logs::Archive)>>,
}

impl Vm {
    fn new(machine: Machine) -> Arc<Self> {
        Arc::new(Self {
            operation: Mutex::default(),
            machine: Mutex::new(machine),
            session: Mutex::default(),
            logs: Mutex::default(),
        })
    }

    fn machine(&self) -> Machine {
        self.machine.lock().unwrap().clone()
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.session.lock().unwrap().clone()
    }

    fn view(&self, root: &Path) -> MachineView {
        let machine = self.machine();
        let linked = machine.path.parent() != Some(root);
        let mut state = self
            .session()
            .map(|session| session.state())
            .unwrap_or_default();
        if !state.status.active() && machine.path.join(bundle::SAVED_STATE).is_file() {
            state.status = session::Status::Saved;
        }
        MachineView {
            obstacle: machine.config.obstacle(),
            machine,
            state,
            linked,
        }
    }

    /// The VM's log store and error archive, opened on first use.
    fn logs(&self) -> Result<(logs::Store, logs::Archive), String> {
        let mut logs = self.logs.lock().unwrap();
        if let Some(logs) = &*logs {
            return Ok(logs.clone());
        }
        let machine = self.machine();
        let metadata = fs::symlink_metadata(&machine.path).map_err(|e| e.to_string())?;
        if !metadata.is_dir() || thufur_platform::linked(&metadata) {
            return Err("VM package must be an owned directory without a symlink.".into());
        }
        let store = logs::Store::new(machine.path.join("Logs"), logs::VM_LIMIT)?;
        let errors = store.archive(&machine.config.name);
        Ok(logs.insert((store, errors)).clone())
    }
}

impl Manager {
    pub fn open(root: &Path, resources: Resources) -> Result<Arc<Self>, String> {
        if !resources.vmm.is_file() {
            return Err(format!(
                "Missing bundled executable: {}",
                resources.vmm.display()
            ));
        }
        // A host whose device library draws through its own backend names none.
        let backend = resources.backend.as_os_str().is_empty() || resources.backend.is_file();
        if !resources.firmware.is_dir() || !backend {
            return Err(
                "The application is missing bundled firmware or its graphics backend.".into(),
            );
        }
        crate::host::prepare_file_limits()?;
        fs::create_dir_all(root).map_err(|e| e.to_string())?;
        let root = fs::canonicalize(root).map_err(|e| e.to_string())?;
        let library_lock = storage::lock(&root)?;
        let log_root = match &resources.logs {
            Some(logs) => logs.clone(),
            None => root
                .parent()
                .ok_or("The library needs a parent directory.")?
                .join("Logs/Global"),
        };
        let logs = logs::Store::new(log_root, logs::GLOBAL_LIMIT)?;
        let links = Links::open(&root)?;
        let entries = fs::read_dir(&root)
            .map_err(|e| e.to_string())?
            .map(|entry| entry.map(|entry| entry.path()).map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Arc::new_cyclic(|this| {
            let mut manager = Self {
                root,
                errors: logs.archive("Thufur"),
                logs,
                resources,
                machines: Mutex::default(),
                launching: Mutex::default(),
                session_handles: Arc::default(),
                unavailable: Mutex::default(),
                links: Mutex::new(links),
                _library_lock: library_lock,
                updates: Default::default(),
                this: this.clone(),
                usb: Mutex::default(),
                transfers: Mutex::default(),
                agents_enabled: Arc::new(AtomicBool::new(false)),
            };
            for path in entries {
                // A package that was being made when the app stopped.
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if name.starts_with(".import-") {
                    let _ = fs::remove_dir_all(&path);
                    continue;
                }
                if path.extension().and_then(|s| s.to_str()) != Some(storage::EXTENSION) {
                    continue;
                }
                if let Err(error) = manager.load_machine(&path) {
                    let _ = manager.errors.record(
                        Severity::Error,
                        &format!(
                            "Cannot open {}: {error}",
                            thufur_platform::plain_path(&path).display()
                        ),
                        None,
                    );
                    manager
                        .unavailable
                        .get_mut()
                        .unwrap()
                        .push(UnavailableMachine {
                            path,
                            error,
                            id: None,
                        });
                }
            }
            for (id, path) in manager.linked() {
                let _ = manager.load_link(id, &path);
            }
            manager
        }))
    }

    /// Adds the package at `path` to the library's machines, unless it
    /// cannot be read or is a machine the library has.
    fn load_machine(&self, path: &Path) -> Result<Uuid, String> {
        if !fs::symlink_metadata(path)
            .map_err(|e| e.to_string())?
            .is_dir()
        {
            return Err("VM package must be a directory, without a symlink.".into());
        }
        // Another session or application running it keeps it as it is.
        if let Ok(lock) = storage::lock(path) {
            storage::recover(path, &self.resources)?;
            drop(lock);
            // A failure keeps the machine from starting, which tells it.
            let _ = storage::recover_snapshots(&self.resources, path);
        }
        let config = storage::read_config(path)?;
        thufur_config::bundle::disks(path, &config)?;
        for name in config.storage.optical_images() {
            storage::images::path(path, name)?;
        }
        thufur_config::bundle::floppy_drive_of(path, &config)?;
        let id = config.id;
        if self.machines.lock().unwrap().contains_key(&id) {
            return Err("Duplicate virtual machine identity; import the package as a separate virtual machine.".into());
        }
        self.insert(Machine {
            config,
            path: path.into(),
        });
        Ok(id)
    }

    fn linked(&self) -> Vec<(Uuid, PathBuf)> {
        (self.links.lock().unwrap().iter())
            .map(|(id, path)| (id, path.to_owned()))
            .collect()
    }

    /// Loads the package linked as `id` at `path`, unless its disk is not
    /// connected or it is no longer that machine.
    fn load_link(&self, id: Uuid, path: &Path) -> Result<(), String> {
        if !path.is_dir() {
            return Err(match path.strip_prefix("/Volumes") {
                Ok(rest) => format!(
                    "Connect the disk “{}” that holds this virtual machine.",
                    rest.iter().next().unwrap_or_default().to_string_lossy()
                ),
                Err(_) => "This virtual machine is no longer where it was opened from.".into(),
            });
        }
        if storage::read_config(path)?.id != id {
            return Err("This package is now another virtual machine.".into());
        }
        self.load_machine(path).map(|_| ())
    }

    /// The machines whose packages are not available: those in the library
    /// that cannot be read, and those opened elsewhere that are missing.
    /// These leave the library's machines, unless an operation holds them,
    /// and load again once their disk is back, as they may have changed on
    /// another host meanwhile.
    fn unavailable(&self) -> Vec<UnavailableMachine> {
        let mut unavailable = self.unavailable.lock().unwrap().clone();
        for (id, path) in self.linked() {
            let error = match self.vm(id) {
                Ok(vm) if self.present(&vm) => continue,
                Ok(vm) => {
                    if vm.operation.try_lock().is_ok() {
                        self.forget(id);
                    }
                    self.load_link(id, &vm.machine().path).err()
                }
                Err(_) => self.load_link(id, &path).err(),
            };
            if let Some(error) = error {
                unavailable.push(UnavailableMachine {
                    path,
                    error,
                    id: Some(id),
                });
            }
        }
        unavailable
    }

    /// Reads again the library's package at `path` that could not be read,
    /// as after the user fixed it outside the app; one gone from the library
    /// leaves the list. A linked package is read again with each listing.
    fn reload(&self, path: &Path) {
        let mut unavailable = self.unavailable.lock().unwrap();
        let Some(at) = unavailable.iter().position(|machine| machine.path == path) else {
            return;
        };
        if fs::symlink_metadata(path).is_err() {
            unavailable.remove(at);
            return;
        }
        match self.load_machine(path) {
            Ok(_) => {
                unavailable.remove(at);
            }
            Err(error) => unavailable[at].error = error,
        }
    }

    /// Whether `vm`'s package is where the library has it, as one on a disk
    /// that was disconnected is not; a running machine keeps its files open.
    fn present(&self, vm: &Vm) -> bool {
        let path = vm.machine().path;
        path.parent() == Some(&self.root)
            || path.is_dir()
            || vm
                .session()
                .is_some_and(|session| session.state().status.active())
    }

    fn forget(&self, id: Uuid) {
        self.machines.lock().unwrap().remove(&id);
        self.session_handles.lock().unwrap().remove(&id);
    }

    fn insert(&self, machine: Machine) -> Uuid {
        let id = machine.config.id;
        self.machines.lock().unwrap().insert(id, Vm::new(machine));
        self.session_handles.lock().unwrap().insert(id, None);
        id
    }

    fn vms(&self) -> Vec<Arc<Vm>> {
        self.machines.lock().unwrap().values().cloned().collect()
    }

    fn vm(&self, id: Uuid) -> Result<Arc<Vm>, String> {
        self.machines
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| "VM was not found.".into())
    }

    /// Runs `operation` as the VM's only lifecycle or configuration
    /// operation, unless the VM was deleted while it waited.
    fn operate<T>(
        &self,
        id: Uuid,
        operation: impl FnOnce(&Vm) -> Result<T, String>,
    ) -> Result<T, String> {
        let vm = self.vm(id)?;
        let _operation = vm.operation.lock().unwrap();
        self.vm(id)?;
        operation(&vm)
    }

    /// Runs `work` as the transfer of machine `id`, which the list shows
    /// and a cancellation ends.
    fn transfer<T>(
        &self,
        id: Uuid,
        work: impl FnOnce(&Transfer) -> Result<T, String>,
    ) -> Result<T, String> {
        let transfer = Arc::new(Transfer::new(self.updates.state.clone()));
        self.transfers.lock().unwrap().insert(id, transfer.clone());
        let result = work(&transfer);
        let mut transfers = self.transfers.lock().unwrap();
        if transfers
            .get(&id)
            .is_some_and(|held| Arc::ptr_eq(held, &transfer))
        {
            transfers.remove(&id);
        }
        drop(transfers);
        self.updates.state.notify();
        result
    }

    pub fn usb_devices(&self) -> Vec<crate::api::UsbAccessory> {
        self.usb.lock().unwrap().clone()
    }

    /// What wakes the frontend, whose handlers only signal it: they must not
    /// call the manager or block.
    pub fn updates(&self) -> &crate::Channels {
        &self.updates
    }

    pub fn library(&self) -> Library {
        Library {
            unavailable: self.unavailable(),
            transfers: (self.transfers.lock().unwrap().iter())
                .map(|(id, transfer)| (*id, transfer.progress()))
                .collect(),
            machines: self.views(),
        }
    }

    pub fn views(&self) -> Vec<MachineView> {
        let mut views: Vec<_> = (self.vms().iter())
            .filter(|vm| self.present(vm))
            .map(|vm| vm.view(&self.root))
            .collect();
        views.sort_by_key(|view| view.machine.config.name.to_lowercase());
        views
    }

    /// Ends the VM's finished session; fails while one is active.
    fn ensure_stopped(&self, id: Uuid, vm: &Vm) -> Result<(), String> {
        let mut slot = vm.session.lock().unwrap();
        if slot
            .as_ref()
            .is_some_and(|session| session.state().status.active())
        {
            return Err(
                "Stop this virtual machine before editing its startup configuration or deleting it.".into(),
            );
        }
        let ended = slot.take();
        drop(slot);
        self.session_handles.lock().unwrap().insert(id, None);
        drop(ended);
        Ok(())
    }

    pub fn frame(&self, id: Uuid, after: u64) -> Option<Arc<display::Snapshot>> {
        self.vm(id).ok()?.session()?.display.snapshot(after)
    }

    /// What seamless mode follows of the guest's desktop.
    pub fn desktop(&self, id: Uuid) -> Option<crate::session::Desktop> {
        Some(self.session(id).ok()?.desktop())
    }

    pub fn applications(&self, id: Uuid) -> Vec<crate::GuestApplication> {
        self.session(id)
            .map_or_else(|_| Vec::new(), |s| s.applications())
    }

    pub fn window_icons(&self, id: Uuid) -> Vec<crate::GuestWindowIcon> {
        self.session(id)
            .map_or_else(|_| Vec::new(), |s| s.window_icons())
    }

    pub fn tray(&self, id: Uuid) -> Vec<crate::GuestTrayIcon> {
        self.session(id).map_or_else(|_| Vec::new(), |s| s.tray())
    }

    /// The artwork of the guest's player, as an encoded image.
    pub fn artwork(&self, id: Uuid) -> Option<Vec<u8>> {
        self.session(id).ok()?.artwork()
    }

    pub fn preview(&self, id: Uuid) -> Option<Arc<display::Preview>> {
        self.vm(id).ok()?.session()?.preview()
    }

    pub fn request(&self, request: Request) -> Result<Value, String> {
        if let Some(result) = shared_request(&self.session_handles, &request) {
            return result;
        }
        match &request {
            Request::Sharing { config, .. } => crate::sharing::validate_files(config)?,
            Request::Create { config, .. } | Request::Update { config, .. } => {
                crate::sharing::validate_files(&config.sharing)?
            }
            _ => {}
        }
        let details = serde_json::to_value(&request).map_err(|e| e.to_string())?;
        let result = self.handle(request);
        if let Err(error) = &result
            && !matches!(
                error.as_str(),
                "This action is unavailable in the virtual machine's current state."
                    | "This virtual machine has no running session."
                    | "The session has ended."
                    | thufur_vmm_protocol::STOPPED
                    | "This physical key is unsupported."
                    | "Stop this virtual machine before editing its startup configuration or deleting it."
                    | "VES controls require a running virtual machine with its VES service active."
                    | "The virtual machine's VES service is not ready."
                    | "These navigation keys require the Classic device type."
                    | transfer::CANCELLED
            )
        {
            let vm = details
                .get("id")
                .or_else(|| details["config"].get("id"))
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
                .and_then(|id| self.vm(id).ok());
            let state = vm.as_ref().map(|vm| {
                let state = vm.view(&self.root).state;
                json!({
                    "status": state.status, "pid": state.pid,
                    "save_ready": state.save_ready, "error": state.error
                })
            });
            let archive = match &vm {
                Some(vm) => match vm.session() {
                    Some(session) => session.archive.clone(),
                    None => vm
                        .logs()
                        .ok()
                        .map(|(_, archive)| archive)
                        .filter(|archive| archive.path().parent().is_some_and(Path::is_dir))
                        .unwrap_or_else(|| self.errors.clone()),
                },
                None => self.errors.clone(),
            };
            let _ = archive.failure(&details, state, error);
        }
        result
    }

    fn handle(&self, request: Request) -> Result<Value, String> {
        match request {
            Request::List => {
                return serde_json::to_value(self.library()).map_err(|e| e.to_string());
            }
            Request::Desktop { id } => {
                return serde_json::to_value(self.session(id)?.desktop())
                    .map_err(|e| e.to_string());
            }
            Request::Select {
                mut config,
                architecture,
                uefi,
            } => {
                config.select(architecture, uefi);
                return serde_json::to_value(config).map_err(|e| e.to_string());
            }
            Request::DropUnrecommended { mut config } => {
                config.drop_unrecommended();
                return serde_json::to_value(config).map_err(|e| e.to_string());
            }
            Request::Preset { guest } => return crate::presets::answer(guest),
            Request::InspectMedia {
                paths,
                images,
                floppies,
            } => {
                return serde_json::to_value(storage::images::select(&paths, &images, &floppies)?)
                    .map_err(|e| e.to_string());
            }
            Request::Create {
                config,
                images,
                floppies,
                disks,
                setup,
            } => {
                let sources = storage::Sources {
                    images,
                    floppies,
                    disks,
                    setup,
                };
                let machine = self.transfer(config.id, |transfer| {
                    storage::create(&self.root, &self.resources, config, sources, transfer)
                })?;
                return Ok(json!({"id": self.insert(machine)}));
            }
            Request::Open { path, resolution } => return self.open_package(&path, resolution),
            Request::Relink { id, path } => return self.relink(id, &path),
            Request::Duplicate { id, name } => {
                let machine = self.operate(id, |vm| {
                    self.ensure_stopped(id, vm)?;
                    let machine = vm.machine();
                    let _lock = storage::lock(&machine.path)?;
                    self.transfer(id, |transfer| {
                        storage::duplicate(&self.root, &machine, &name, transfer)
                    })
                })?;
                return Ok(json!({"id": self.insert(machine)}));
            }
            Request::Move { id, destination } => {
                return self.operate(id, |vm| self.move_package(id, vm, destination));
            }
            Request::Cancel { id } => {
                if let Some(transfer) = self.transfers.lock().unwrap().get(&id) {
                    transfer.cancel();
                }
            }
            Request::Unlink { id } => {
                if self.links.lock().unwrap().get(id).is_none() {
                    return Err("Only a virtual machine opened from another location can be removed from the library.".into());
                }
                if self.vm(id).is_ok() {
                    self.operate(id, |vm| {
                        self.ensure_stopped(id, vm)?;
                        self.forget(id);
                        Ok(())
                    })?;
                }
                self.links.lock().unwrap().remove(id)?;
            }
            Request::DiskInfo { id, disk } => {
                return self.operate(id, |vm| {
                    self.ensure_stopped(id, vm)?;
                    let path = vm.machine().path;
                    let info = storage::disk_info(&self.resources, &path, &disk)?;
                    serde_json::to_value(info).map_err(|e| e.to_string())
                });
            }
            Request::Update {
                config,
                images,
                floppies,
                disks,
            } => {
                let id = config.id;
                self.operate(id, |vm| {
                    self.ensure_stopped(id, vm)?;
                    let mut machine = vm.machine();
                    if machine.path.join(bundle::SAVED_STATE).exists() {
                        return Err(
                            "Restore or discard the saved state before editing this virtual machine.".into()
                        );
                    }
                    let owned = machine.path.parent() == Some(&self.root);
                    let sources = storage::Sources {
                        images,
                        floppies,
                        disks,
                        setup: None,
                    };
                    let resources = &self.resources;
                    let result = self.transfer(id, |transfer| {
                        storage::update(&mut machine, resources, owned, config, sources, transfer)
                    });
                    *vm.machine.lock().unwrap() = machine;
                    *vm.logs.lock().unwrap() = None;
                    result
                })?;
            }
            Request::Delete { id } => self.operate(id, |vm| {
                self.ensure_stopped(id, vm)?;
                let path = vm.machine().path;
                let _lock = storage::lock(&path)?;
                crate::trash::discard(&self.resources, &path)?;
                self.links.lock().unwrap().remove(id)?;
                self.machines.lock().unwrap().remove(&id);
                self.session_handles.lock().unwrap().remove(&id);
                Ok(())
            })?,
            Request::Start { id } | Request::Restore { id } => {
                let restore = matches!(request, Request::Restore { .. });
                self.operate(id, |vm| self.launch(id, vm, restore))?;
            }
            Request::Pause { id } => self.session(id)?.action(Action::Pause)?,
            Request::Resume { id } => self.session(id)?.action(Action::Resume)?,
            Request::Stop { id } => self.session(id)?.action(Action::Stop)?,
            Request::Restart { id } => self.session(id)?.action(Action::Restart)?,
            Request::ForceStop { id } => self.session(id)?.action(Action::ForceStop)?,
            Request::SaveState { id } => self.session(id)?.action(Action::SaveState)?,
            Request::CommitState { id, generation } => {
                self.session(id)?.action(Action::CommitState(generation))?
            }
            Request::CancelState {
                id,
                generation,
                error,
            } => self
                .session(id)?
                .action(Action::CancelState(generation, error))?,
            Request::WaitSaved { .. } => unreachable!(),
            Request::DiscardState { id } => self.operate(id, |vm| {
                self.ensure_stopped(id, vm)?;
                let path = vm.machine().path;
                let saved = bundle::SAVED_STATE.trim_start_matches("State/");
                fs::remove_file(storage::owned_in(&path, bundle::STATE, saved)?)
                    .map_err(|e| e.to_string())?;
                let _ = fs::remove_file(path.join(bundle::SAVED_PREVIEW));
                let _ = fs::remove_file(path.join(bundle::SAVED_HARDWARE));
                Ok(())
            })?,
            Request::Snapshots { id } => {
                let path = self.vm(id)?.machine().path;
                let snapshots = thufur_config::snapshot::list(&path)?
                    .into_iter()
                    .map(|snapshot| SnapshotView {
                        preview: thufur_config::snapshot::preview(&path, snapshot.id),
                        snapshot,
                    });
                return serde_json::to_value(snapshots.collect::<Vec<_>>())
                    .map_err(|e| e.to_string());
            }
            Request::CreateSnapshot { id, name } => {
                let snapshot = self.operate(id, |vm| {
                    if let Some(session) = active(vm) {
                        return session.snapshot(name).map(|id| id.to_string());
                    }
                    self.ensure_stopped(id, vm)?;
                    let path = vm.machine().path;
                    storage::snapshot_command(&self.resources, "create", &path, &[&name])
                })?;
                return Ok(json!({"id": snapshot}));
            }
            Request::RestoreSnapshot { id, snapshot } => self.operate(id, |vm| {
                self.ensure_stopped(id, vm)?;
                let path = vm.machine().path;
                let snapshot = snapshot.to_string();
                let result =
                    storage::snapshot_command(&self.resources, "restore", &path, &[&snapshot]);
                vm.machine.lock().unwrap().config = storage::read_config(&path)?;
                result.map(drop)
            })?,
            Request::RenameSnapshot { id, snapshot, name } => self.operate(id, |vm| {
                thufur_config::snapshot::rename(&vm.machine().path, snapshot, &name)
            })?,
            Request::DeleteSnapshot { id, snapshot } => self.operate(id, |vm| {
                let path = vm.machine().path;
                if active(vm).is_some() {
                    // The next start takes it off the disks.
                    return thufur_config::snapshot::retire(&path, snapshot);
                }
                let snapshot = snapshot.to_string();
                storage::snapshot_command(&self.resources, "delete", &path, &[&snapshot]).map(drop)
            })?,
            Request::Key { .. }
            | Request::Pointer { .. }
            | Request::Wheel { .. }
            | Request::Release { .. }
            | Request::DisplayInfo { .. } => {
                unreachable!()
            }
            Request::Ves { id, control } => self.session(id)?.ves(control)?,
            Request::Focus { id, focused } => self.session(id)?.focus(focused),
            Request::Drag { id, event } => self.session(id)?.drag(event)?,
            Request::Seamless { id, on } => self.session(id)?.seamless(on)?,
            Request::HostPointer { id, on } => self.session(id)?.console_pointer(on)?,
            Request::Media { id, command } => self.session(id)?.media_command(command)?,
            Request::Applications { id } => {
                return serde_json::to_value(self.session(id)?.applications())
                    .map_err(|e| e.to_string());
            }
            Request::WindowIcons { id } => {
                return serde_json::to_value(self.session(id)?.window_icons())
                    .map_err(|e| e.to_string());
            }
            Request::Tray { id } => {
                return serde_json::to_value(self.session(id)?.tray()).map_err(|e| e.to_string());
            }
            Request::TrayClick {
                id,
                icon,
                click,
                head,
                x,
                y,
            } => self.session(id)?.tray_click(
                icon,
                click,
                thufur_guest::protocol::message::Position { head, x, y },
            )?,
            Request::TrayDismiss { id } => self.session(id)?.tray_dismiss()?,
            Request::Launch { id, application } => {
                self.session(id)?.launch_application(application)?
            }
            Request::Artwork { id } => {
                return serde_json::to_value(self.session(id)?.artwork())
                    .map_err(|e| e.to_string());
            }
            Request::Window {
                id,
                window,
                control,
            } => self.session(id)?.window_control(window, control)?,
            Request::Peripherals { id } => {
                return serde_json::to_value(
                    self.session(id)?
                        .peripherals(crate::peripherals::Operation::Query)?,
                )
                .map_err(|e| e.to_string());
            }
            Request::ChangeMedia { id, device, image } => {
                return serde_json::to_value(
                    self.session(id)?
                        .peripherals(crate::peripherals::Operation::Media { device, image })?,
                )
                .map_err(|e| e.to_string());
            }
            Request::UsbAttach {
                id,
                device,
                name,
                accessory,
            } => self.session(id)?.usb(crate::session::Usb::Attach {
                device,
                name,
                accessory,
            })?,
            Request::UsbDetach { id, device } => {
                self.session(id)?.usb(crate::session::Usb::Detach(device))?;
            }
            Request::UsbDevices { devices } => *self.usb.lock().unwrap() = devices,
            Request::Sharing { id, config } => {
                let config = crate::sharing::canonicalize(config)?;
                self.operate(id, |vm| {
                    let path = vm.machine().path;
                    if path.join(bundle::SAVED_STATE).exists() {
                        return Err(
                            "Restore or discard the saved state before editing file sharing."
                                .into(),
                        );
                    }
                    let result = match active(vm) {
                        Some(session) => session.sharing(&path, config),
                        None => {
                            self.ensure_stopped(id, vm)?;
                            let _lock = storage::lock(&path)?;
                            crate::sharing::write_config(&path, &config)
                        }
                    };
                    vm.machine.lock().unwrap().config = storage::read_config(&path)?;
                    result
                })?;
            }
            Request::Agents { .. } | Request::AgentStatus | Request::DisconnectAgent { .. } => {
                return Err("Agents are served through the app's manager handle.".into());
            }
            Request::Reload { path } => self.reload(&path),
            Request::Logs { id } => {
                return serde_json::to_value(self.log_store(id)?.list()?)
                    .map_err(|e| e.to_string());
            }
            Request::ReadLog { id, session } => {
                return serde_json::to_value(self.log_store(id)?.read(session)?)
                    .map_err(|e| e.to_string());
            }
            Request::ExportLog { id, session } => {
                return Ok(Value::String(self.log_store(id)?.export(session)?));
            }
            Request::ClearLogs { id } => self.log_store(id)?.clear()?,
            Request::Shutdown => self.shutdown(),
        }
        Ok(json!({}))
    }

    /// Opens the package at `path` where it is: a machine the library knows
    /// by its place, one new to it linked in, or a copy of one it has, which
    /// takes an identity of its own. Unless told, it leaves a package whose
    /// identity is a machine's that is not available, which it may be moved
    /// from or copied from, to the user.
    fn open_package(&self, path: &Path, resolution: Option<Resolution>) -> Result<Value, String> {
        let path = fs::canonicalize(path).map_err(|e| e.to_string())?;
        if path.extension().and_then(|s| s.to_str()) != Some(storage::EXTENSION)
            || !fs::symlink_metadata(&path)
                .map_err(|e| e.to_string())?
                .is_dir()
        {
            return Err("Choose a .thufur package.".into());
        }
        let opened = |id: Uuid| json!({"id": id, "linked": path.parent() != Some(&self.root)});
        if let Some(vm) = self.vms().iter().find(|vm| vm.machine().path == path) {
            return Ok(opened(vm.machine().config.id));
        }
        let linked = self.linked();
        if let Some((id, _)) = linked.iter().find(|(_, linked)| *linked == path) {
            self.load_link(*id, &path)?;
            return Ok(opened(*id));
        }
        let _lock = storage::lock(&path)?;
        let mut config = storage::read_config(&path)?;
        let id = config.id;
        let known = match self.vm(id) {
            Ok(vm) => Some((vm.machine().path, self.present(&vm))),
            Err(_) => linked
                .into_iter()
                .find(|(linked, _)| *linked == id)
                .map(|(_, path)| (path, false)),
        };
        match (known, resolution) {
            (None, _) => {}
            (Some((_, true)), _) | (Some(_), Some(Resolution::Copy)) => {
                config.id = Uuid::new_v4();
                storage::write_config(&path, &config)?;
            }
            (Some((known, false)), None) => {
                return Ok(json!({"conflict": {"id": id, "path": known}}));
            }
            (Some(_), Some(Resolution::Replace)) => {
                if self.vm(id).is_ok() {
                    self.operate(id, |vm| {
                        self.ensure_stopped(id, vm)?;
                        self.forget(id);
                        Ok(())
                    })?;
                }
                self.links.lock().unwrap().remove(id)?;
            }
        }
        let id = self.load_machine(&path)?;
        if path.parent() != Some(&self.root) {
            self.links.lock().unwrap().set(id, &path)?;
        }
        Ok(opened(id))
    }

    /// Follows the package linked as `id` to `path`, where the app found it
    /// after it moved or its disk came back under another name.
    fn relink(&self, id: Uuid, path: &Path) -> Result<Value, String> {
        let path = fs::canonicalize(path).map_err(|e| e.to_string())?;
        let Some(linked) = self.links.lock().unwrap().get(id).map(Path::to_owned) else {
            return Err("This virtual machine is not opened from another location.".into());
        };
        if linked != path {
            if storage::read_config(&path)?.id != id {
                return Err("This package is now another virtual machine.".into());
            }
            if self.vm(id).is_ok() {
                self.operate(id, |vm| {
                    self.ensure_stopped(id, vm)?;
                    self.forget(id);
                    Ok(())
                })?;
            }
            self.links.lock().unwrap().set(id, &path)?;
        }
        if self.vm(id).is_err() {
            self.load_link(id, &path)?;
        }
        Ok(json!({}))
    }

    /// Moves `vm`'s package into the library, or into the folder
    /// `destination`, where the library links it; to another volume, it is
    /// copied and the original goes to the Trash.
    fn move_package(
        &self,
        id: Uuid,
        vm: &Vm,
        destination: Option<PathBuf>,
    ) -> Result<Value, String> {
        self.ensure_stopped(id, vm)?;
        let machine = vm.machine();
        let destination = match destination {
            Some(folder) => Some(fs::canonicalize(folder).map_err(|e| e.to_string())?),
            None => None,
        };
        let target = match destination.filter(|folder| *folder != self.root) {
            Some(folder) => {
                let name = machine.path.file_name().ok_or("The package has no name.")?;
                let target = folder.join(name);
                if target == machine.path {
                    return Ok(json!({"path": target, "linked": true}));
                }
                if fs::symlink_metadata(&target).is_ok() {
                    return Err(
                        "An item with the same name already exists in the destination.".into(),
                    );
                }
                target
            }
            None if machine.path.parent() == Some(&self.root) => {
                return Ok(json!({"path": machine.path, "linked": false}));
            }
            None => storage::package_path(&self.root, &machine.config, None)?,
        };
        let lock = storage::lock(&machine.path)?;
        let mut kept = None;
        match thufur_platform::move_path(&machine.path, &target) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
                let staging = target.with_file_name(format!(".import-{id}"));
                self.transfer(id, |transfer| {
                    storage::copy_package(&machine.path, &staging, transfer)
                })?;
                if let Err(error) = thufur_config::bundle::rename(&staging, &target) {
                    let _ = fs::remove_dir_all(&staging);
                    return Err(error.to_string());
                }
                drop(lock);
                kept = crate::trash::discard(&self.resources, &machine.path).err();
            }
            Err(error) => return Err(error.to_string()),
        }
        vm.machine.lock().unwrap().path = target.clone();
        *vm.logs.lock().unwrap() = None;
        let linked = target.parent() != Some(&self.root);
        let mut links = self.links.lock().unwrap();
        if linked {
            links.set(id, &target)?;
        } else {
            links.remove(id)?;
        }
        thufur_config::bundle::sync_parents(&machine.path, &target).map_err(|e| e.to_string())?;
        match kept {
            Some(error) => Err(format!(
                "The virtual machine was copied, but its original could not be moved to the Trash: {error}"
            )),
            None => Ok(json!({"path": target, "linked": linked})),
        }
    }

    fn log_store(&self, id: Option<Uuid>) -> Result<logs::Store, String> {
        match id {
            Some(id) => Ok(self.vm(id)?.logs()?.0),
            None => Ok(self.logs.clone()),
        }
    }

    pub(crate) fn session(&self, id: Uuid) -> Result<Arc<Session>, String> {
        self.vm(id)?
            .session()
            .ok_or_else(|| "This virtual machine has no running session.".into())
    }

    /// Starts the stopped VM, claiming its resources against the sessions
    /// already active.
    fn launch(&self, id: Uuid, vm: &Vm, restore: bool) -> Result<(), String> {
        self.ensure_stopped(id, vm)?;
        let mut machine = vm.machine();
        storage::recover_snapshots(&self.resources, &machine.path)?;
        // A session may have changed the file since: Thufur's display driver
        // took the adapter's identity, or the guest ejected its answer disk.
        machine.config = storage::read_config(&machine.path)?;
        if restore {
            let saved = bundle::SAVED_STATE.trim_start_matches("State/");
            storage::owned_in(&machine.path, bundle::STATE, saved)?;
        } else if machine.path.join(bundle::SAVED_STATE).exists() {
            return Err(
                "Restore or discard the saved state before starting this virtual machine.".into(),
            );
        }
        let logs = vm.logs()?.0;
        let _launching = self.launching.lock().unwrap();
        let mut occupied = session::Reservations::default();
        for session in self.vms().iter().filter_map(|vm| vm.session()) {
            let state = session.state();
            if state.status.active() {
                occupied.memory += u64::from(session.memory);
                occupied.graphics += session.graphics_reservation();
                occupied.ports.extend(
                    state
                        .ports
                        .into_iter()
                        .map(|port| (port.protocol, port.host_port)),
                );
            }
        }
        // A guest that shuts down to have a firmware setting changed starts
        // again with it, from a thread of its own, since its session's
        // worker ends first.
        let manager = self.this.clone();
        let relaunch: session::Relaunch = Box::new(move |setting| {
            std::thread::spawn(move || {
                if let Some(manager) = manager.upgrade() {
                    manager.restart_with(id, setting);
                }
            });
        });
        let session = Session::launch(
            &mut machine,
            &self.resources,
            &logs,
            &occupied,
            &self.updates,
            session::Launch {
                restore,
                agents_enabled: Arc::clone(&self.agents_enabled),
                relaunch,
            },
        );
        *vm.machine.lock().unwrap() = machine;
        let session = Arc::new(session?);
        self.session_handles
            .lock()
            .unwrap()
            .insert(id, Some(session.handle()));
        *vm.session.lock().unwrap() = Some(session);
        Ok(())
    }

    /// Starts the stopped VM again with `setting` changed, as its guest
    /// asked before it shut down.
    fn restart_with(&self, id: Uuid, setting: FirmwareSetting) {
        let result = self.operate(id, |vm| {
            self.ensure_stopped(id, vm)?;
            let path = vm.machine().path;
            {
                let _lock = storage::lock(&path)?;
                match setting {
                    FirmwareSetting::SecureBoot(on) => bundle::set_secure_boot(&path, on)?,
                    FirmwareSetting::ThufurDisplay { secure_boot } => {
                        bundle::set_thufur_display(&path, secure_boot)?;
                    }
                }
                vm.machine.lock().unwrap().config = storage::read_config(&path)?;
            }
            self.launch(id, vm, false)
        });
        if let Err(error) = result {
            let archive = self.vm(id).ok().and_then(|vm| vm.logs().ok());
            let archive = archive.map_or_else(|| self.errors.clone(), |(_, archive)| archive);
            let _ = archive.failure(
                &json!({"restart_with": format!("{setting:?}")}),
                None,
                &error,
            );
        }
    }

    pub fn shutdown(&self) {
        let sessions: Vec<_> = self.vms().iter().filter_map(|vm| vm.session()).collect();
        // Signal all sessions before waiting for their guests to shut down.
        for session in &sessions {
            if session.state().status.active() {
                session.request_shutdown();
            }
        }
        for session in &sessions {
            session.join();
        }
    }
}

pub(crate) type SessionHandles = Arc<Mutex<BTreeMap<Uuid, Option<session::SessionHandle>>>>;

pub(crate) fn shared_request(
    targets: &SessionHandles,
    request: &Request,
) -> Option<Result<Value, String>> {
    use crate::input::Event;
    let (id, event) = match request {
        Request::DisplayInfo { id, info } => {
            let target = targets.lock().unwrap().get(id).cloned();
            return Some((|| {
                let target = target.ok_or("VM was not found.")?;
                if let Some(target) = target {
                    target.display_info(*info)?;
                }
                Ok(json!({}))
            })());
        }
        Request::Key { id, usage, down } => (
            *id,
            Event::Key {
                usage: *usage,
                down: *down,
            },
        ),
        Request::Pointer {
            id,
            x,
            y,
            dx,
            dy,
            buttons,
            relative,
        } => (
            *id,
            Event::Pointer {
                x: *x,
                y: *y,
                dx: *dx,
                dy: *dy,
                buttons: *buttons,
                relative: *relative,
            },
        ),
        Request::Wheel {
            id,
            vertical,
            horizontal,
        } => (
            *id,
            Event::Wheel {
                vertical: *vertical,
                horizontal: *horizontal,
            },
        ),
        Request::Release { id } => (*id, Event::Release),
        Request::WaitSaved { ids } => {
            let targets = targets.lock().unwrap();
            let sessions: Result<Vec<_>, _> = ids
                .iter()
                .map(|id| {
                    targets
                        .get(id)
                        .and_then(Clone::clone)
                        .ok_or("This virtual machine has no running session.")
                })
                .collect();
            drop(targets);
            return Some((|| {
                let deadline = Instant::now() + Duration::from_secs(300);
                for session in sessions.map_err(str::to_string)? {
                    session.wait_saved(deadline)?;
                }
                Ok(json!({}))
            })());
        }
        _ => return None,
    };
    let target = targets.lock().unwrap().get(&id).cloned();
    Some((|| {
        let target = target.ok_or("VM was not found.")?;
        if let Some(target) = target {
            target.input(
                event,
                &serde_json::to_value(request).map_err(|e| e.to_string())?,
            )?;
        }
        Ok(json!({}))
    })())
}
impl Drop for Manager {
    fn drop(&mut self) {
        self.shutdown();
    }
}
