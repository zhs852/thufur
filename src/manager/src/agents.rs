//! Agents on the app's machines: while the user allows it, a local socket
//! serves the Model Context Protocol tools that drive a running machine, for
//! `thufur mcp` to forward to. Each connection is one agent; the user sees
//! which clients are connected and can disconnect them individually. One
//! agent at a time holds a running machine, from its first call on it until
//! the connection or that run ends; a client whose process ends lets go at
//! once, even while a call of its goes on. The app tells the user when an agent
//! starts a machine in the background, or opens its window when the agent
//! asks.
use crate::{
    DETENT, MachineView, Manager, Request,
    display::{Frame, Snapshot},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    io::BufReader,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use thufur_guest::protocol::message::{Answer, Exit, Query};
use thufur_mcp::{Tools, text};
use thufur_platform::{LocalStream, SocketFile, disconnect, plain_path};
use uuid::Uuid;

const DISCONNECTED: &str = "The app disconnected this server.";

struct Listener {
    socket: SocketFile,
    stopping: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

struct Connection {
    id: Uuid,
    name: Option<String>,
    /// The machines this agent holds, by their run's process, so a claim
    /// lapses when that run ends.
    machines: BTreeMap<Uuid, u32>,
    stream: LocalStream,
}

/// A machine's run that an agent started, kept while the run lasts however
/// briefly the agent stayed connected, so the app announces it once.
struct Start {
    pid: u32,
    name: Option<String>,
    show: bool,
}

type Connections = Arc<Mutex<Vec<Connection>>>;
type Starts = Arc<Mutex<HashMap<Uuid, Start>>>;

#[derive(Default)]
pub struct Agents {
    listener: Option<Listener>,
    connections: Connections,
    starts: Starts,
}

impl Agents {
    pub fn set(&mut self, manager: &Arc<Manager>, socket: Option<PathBuf>) -> Result<(), String> {
        if self
            .listener
            .as_ref()
            .map(|listener| listener.socket.path())
            == socket.as_deref()
        {
            return Ok(());
        }
        self.stop();
        manager.set_agents_enabled(false);
        let Some(socket) = socket else { return Ok(()) };
        let listener = thufur_mcp::socket::bind(&socket).map_err(|e| e.to_string())?;
        let stopping = Arc::new(AtomicBool::new(false));
        let (weak, connections) = (Arc::downgrade(manager), Arc::clone(&self.connections));
        let starts = Arc::clone(&self.starts);
        let flag = Arc::clone(&stopping);
        let thread = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if flag.load(Ordering::Acquire) {
                    break;
                }
                accept(stream, &weak, &connections, &starts);
            }
        });
        self.listener = Some(Listener {
            socket: SocketFile::bound(&socket),
            stopping,
            thread,
        });
        manager.set_agents_enabled(true);
        Ok(())
    }

    /// Whether agents are allowed, which clients are connected and the
    /// running machines each holds, and the current runs agents started.
    pub fn status(&self, manager: &Manager) -> Value {
        let runs: HashMap<_, _> = manager
            .views()
            .into_iter()
            .filter_map(|view| Some((view.machine.config.id, view.state.pid?)))
            .collect();
        let connected: Vec<_> = self
            .connections
            .lock()
            .unwrap()
            .iter()
            .map(|connection| {
                let machines = connection
                    .machines
                    .iter()
                    .filter(|&(id, pid)| runs.get(id) == Some(pid))
                    .map(|(id, _)| id);
                json!({
                    "id": connection.id,
                    "name": connection.name,
                    "machines": machines.collect::<Vec<_>>(),
                })
            })
            .collect();
        // Each machine keeps only its latest start, so an ended run's is
        // left out rather than removed: `runs` may predate a start that
        // the lock let in meanwhile.
        let started: Vec<_> = (self.starts.lock().unwrap().iter())
            .filter(|&(id, start)| runs.get(id) == Some(&start.pid))
            .map(|(id, start)| {
                json!({"machine": id, "pid": start.pid, "name": start.name, "show": start.show})
            })
            .collect();
        json!({
            "enabled": self.listener.is_some(),
            "connected": connected,
            "started": started,
        })
    }

    /// Ends one connection, which may already have closed.
    pub fn disconnect(&self, id: Uuid) {
        end(&self.connections, id);
    }

    fn stop(&mut self) {
        if let Some(listener) = self.listener.take() {
            listener.stopping.store(true, Ordering::Release);
            // Wake the accepting thread, which then sees the flag.
            let _ = thufur_mcp::socket::connect(listener.socket.path());
            let _ = listener.thread.join();
        }
        for connection in self.connections.lock().unwrap().drain(..) {
            disconnect(&connection.stream);
        }
    }
}

impl Drop for Agents {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Ends a connection and gives up its machines, unless it already ended.
fn end(connections: &Mutex<Vec<Connection>>, id: Uuid) {
    let mut connections = connections.lock().unwrap();
    if let Some(index) = connections
        .iter()
        .position(|connection| connection.id == id)
    {
        disconnect(&connections.remove(index).stream);
    }
}

/// Ends connection `id` once its client is gone, since a call can run long
/// after the client that made it, as a killed one's typing does.
fn watch(manager: Weak<Manager>, connections: Connections, id: Uuid) {
    loop {
        thread::sleep(Duration::from_secs(1));
        let gone = match connections.lock().unwrap().iter().find(|c| c.id == id) {
            Some(connection) => thufur_platform::peer_gone(&connection.stream),
            None => return,
        };
        if gone {
            end(&connections, id);
            if let Some(manager) = manager.upgrade() {
                manager.updates.state.notify();
            }
            return;
        }
    }
}

fn accept(
    stream: LocalStream,
    manager: &Weak<Manager>,
    connections: &Connections,
    starts: &Starts,
) {
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    let Ok(held) = stream.try_clone() else { return };
    let id = Uuid::new_v4();
    connections.lock().unwrap().push(Connection {
        id,
        name: None,
        machines: BTreeMap::new(),
        stream: held,
    });
    let mut tools = AppTools {
        manager: manager.clone(),
        id,
        connections: Arc::clone(connections),
        starts: Arc::clone(starts),
        sizes: HashMap::new(),
    };
    tools.changed();
    let (watched, connected) = (manager.clone(), Arc::clone(connections));
    thread::spawn(move || watch(watched, connected, id));
    thread::spawn(move || {
        let instructions = thufur_mcp::app_instructions();
        let _ = thufur_mcp::serve(BufReader::new(&stream), writer, &mut tools, &instructions);
        tools
            .connections
            .lock()
            .unwrap()
            .retain(|connection| connection.id != id);
        tools.changed();
    });
}

struct AppTools {
    manager: Weak<Manager>,
    id: Uuid,
    connections: Connections,
    starts: Starts,
    /// Each machine's last screenshot size, which clicks are given in.
    sizes: HashMap<Uuid, (u32, u32)>,
}

impl AppTools {
    fn attached(&self) -> bool {
        (self.connections.lock().unwrap().iter()).any(|connection| connection.id == self.id)
    }

    fn changed(&self) {
        if let Some(manager) = self.manager.upgrade() {
            manager.updates.state.notify();
        }
    }

    fn manager(&self) -> Result<Arc<Manager>, String> {
        self.manager
            .upgrade()
            .ok_or_else(|| "The app has closed.".into())
    }

    /// The name of another agent that holds `view`'s current run.
    fn holder(&self, connections: &[Connection], view: &MachineView) -> Option<String> {
        let (id, pid) = (view.machine.config.id, view.state.pid?);
        let holder = connections.iter().find(|connection| {
            connection.id != self.id && connection.machines.get(&id) == Some(&pid)
        })?;
        Some(
            holder
                .name
                .clone()
                .unwrap_or_else(|| "Another agent".into()),
        )
    }

    fn machine(manager: &Manager, path: &Path) -> Result<MachineView, String> {
        let path = path.canonicalize().map_err(|e| e.to_string())?;
        manager
            .views()
            .into_iter()
            .find(|view| view.machine.path.canonicalize().ok().as_deref() == Some(&path))
            .ok_or_else(|| "The app's library has no machine at that path.".into())
    }

    /// Moves the pointer with the tablet's buttons held: left, right and
    /// middle from bit 0.
    fn pointer(manager: &Manager, id: Uuid, (x, y): (u16, u16), buttons: u8) -> Result<(), String> {
        // The app's buttons are left, middle and right from bit 0.
        let buttons = buttons & 1 | (buttons & 2) << 1 | (buttons & 4) >> 1;
        manager.request(Request::Pointer {
            id,
            x,
            y,
            dx: 0,
            dy: 0,
            buttons,
            relative: false,
        })?;
        thread::sleep(Duration::from_millis(20));
        Ok(())
    }

    fn key(manager: &Manager, id: Uuid, usage: u8, down: bool) -> Result<(), String> {
        manager.request(Request::Key { id, usage, down })?;
        Ok(())
    }
}

impl Tools for AppTools {
    fn initialize(&mut self, client_info: &Value) {
        let name = ["title", "name"]
            .into_iter()
            .filter_map(|key| client_info[key].as_str().map(str::trim))
            .find(|name| !name.is_empty());
        if let Some(connection) = self
            .connections
            .lock()
            .unwrap()
            .iter_mut()
            .find(|connection| connection.id == self.id)
        {
            connection.name = name.map(str::to_owned);
        }
        self.changed();
    }

    fn tools(&mut self) -> Vec<Value> {
        thufur_mcp::app_tools()
    }

    fn call(&mut self, name: &str, arguments: &Value) -> Result<Vec<Value>, String> {
        if name == "batch" {
            return thufur_mcp::batch(self, arguments);
        }
        let manager = self.manager()?;
        let mut connections = self.connections.lock().unwrap();
        // A disconnected client's reader may still have buffered requests.
        let index = connections
            .iter()
            .position(|connection| connection.id == self.id)
            .ok_or(DISCONNECTED)?;
        if name == "list" {
            let lines: Vec<_> = manager
                .views()
                .iter()
                .map(|view| describe(view, self.holder(&connections, view)))
                .collect();
            return Ok(text(lines.join("\n")));
        }
        if name == "usb_devices" {
            return Ok(text(usb_devices(&manager)));
        }
        let path = arguments["path"].as_str().ok_or("path is required")?;
        let path = Path::new(path);
        let mut view = Self::machine(&manager, path)?;
        let id = view.machine.config.id;
        if let Some(holder) = self.holder(&connections, &view) {
            return Err(format!("{holder} is using this machine in the app."));
        }
        if matches!(name, "snapshot" | "snapshots" | "restore_snapshot") {
            drop(connections);
            return snapshot(&manager, &view, name, arguments);
        }
        if name == "run" {
            if view.state.status.active() {
                return Err("The machine is already running in the app.".into());
            }
            // The app restores a machine with a saved state, which a plain
            // start refuses.
            if view
                .machine
                .path
                .join(thufur_config::bundle::SAVED_STATE)
                .exists()
            {
                manager.request(Request::Restore { id })?;
            } else {
                manager.request(Request::Start { id })?;
            }
            // Hold the lock through launch and claim so another agent cannot
            // claim this run as soon as the worker appears.
            view = Self::machine(&manager, path)?;
        }
        let pid = view
            .state
            .pid
            .filter(|_| view.state.status.active())
            .ok_or("The machine is not running in the app.")?;
        let connection = &mut connections[index];
        let claimed = connection.machines.insert(id, pid) != Some(pid);
        if name == "run" {
            let start = Start {
                pid,
                name: connection.name.clone(),
                show: arguments["show"].as_bool().unwrap_or(false),
            };
            self.starts.lock().unwrap().insert(id, start);
        }
        drop(connections);
        if claimed {
            self.changed();
        }
        if name == "run" {
            return Ok(text("Running in the app."));
        }
        let string = |key: &str| {
            arguments[key]
                .as_str()
                .ok_or_else(|| format!("{key} is required"))
        };
        match name {
            "power" => manager.request(Request::Stop { id }).map(drop)?,
            "stop" => manager.request(Request::ForceStop { id }).map(drop)?,
            "resize_display" => {
                let (width, height) = thufur_mcp::display_size(arguments)?;
                let info = crate::display::Info {
                    head: 0,
                    width,
                    height,
                    refresh: 60_000,
                };
                manager
                    .request(Request::DisplayInfo { id, info })
                    .map(drop)?
            }
            "read_clipboard" => {
                return Ok(match manager.session(id)?.read_clipboard()? {
                    thufur_guest::Clipboard::Text(text) => thufur_mcp::text(text),
                    thufur_guest::Clipboard::Png(png) => {
                        let (width, height) =
                            thufur_vmm_protocol::png::size(&png).unwrap_or_default();
                        let data = thufur_mcp::base64::encode(&png);
                        thufur_mcp::encoded_image(data, width, height)
                    }
                });
            }
            "screenshot" if arguments["window"].is_u64() => {
                let session = manager.session(id)?;
                let window = arguments["window"].as_u64().unwrap_or(0);
                let Answer::Captured(Some(head)) = session.query(Query::Capture(window))? else {
                    return Err("Windows cannot capture this window now.".into());
                };
                let picture = window_picture(&manager, id, head);
                session.query(Query::EndCapture)?;
                return picture;
            }
            "windows" => {
                let Answer::Windows(windows) = manager.session(id)?.query(Query::Windows)? else {
                    return Err("The guest's agent gave another answer.".into());
                };
                return pretty(&windows);
            }
            "applications" => {
                let answer = manager.session(id)?.query(Query::Applications)?;
                let Answer::Applications(applications) = answer else {
                    return Err("The guest's agent gave another answer.".into());
                };
                return pretty(&applications);
            }
            "launch" => {
                let application = arguments["application"]
                    .as_u64()
                    .and_then(|application| u32::try_from(application).ok())
                    .ok_or("application is required")?;
                manager.session(id)?.launch_application(application)?;
            }
            "window_control" => {
                let words = thufur_mcp::window_control(arguments)?;
                let (window, control) = thufur_guest::window_request(&words)?;
                manager.session(id)?.control_window(window, control)?;
            }
            "screenshot" => {
                let last = self.sizes.get(&id).copied();
                let (content, size) =
                    thufur_mcp::screenshot(&display(&manager, id)?, arguments, last)?;
                self.sizes.insert(id, size);
                return Ok(content);
            }
            "type_text" => {
                const SHIFT: u8 = 0xe1;
                for character in string("text")?.chars() {
                    // Typing goes on for a while, and a client that is gone
                    // should leave the guest's keyboard alone.
                    if !self.attached() {
                        return Err(DISCONNECTED.into());
                    }
                    let (usage, shift) = thufur_config::keys::character(character)
                        .ok_or_else(|| format!("cannot type {character:?}"))?;
                    if shift {
                        Self::key(&manager, id, SHIFT, true)?;
                    }
                    Self::key(&manager, id, usage, true)?;
                    Self::key(&manager, id, usage, false)?;
                    if shift {
                        Self::key(&manager, id, SHIFT, false)?;
                    }
                    thread::sleep(thufur_config::keys::TYPING_PACE);
                }
            }
            "press_keys" => {
                let usages = thufur_mcp::usages(string("keys")?)?;
                for &usage in &usages {
                    Self::key(&manager, id, usage, true)?;
                }
                for &usage in usages.iter().rev() {
                    Self::key(&manager, id, usage, false)?;
                }
                thread::sleep(thufur_config::keys::TYPING_PACE);
            }
            "write_clipboard" => manager.session(id)?.write_clipboard(string("text")?)?,
            "usb_attach" => {
                let device = arguments["device"].as_u64().ok_or("device is required")?;
                let usb = (manager.usb_devices().into_iter())
                    .find(|usb| usb.id == device)
                    .ok_or("The user has not given the app that USB device.")?;
                manager.request(Request::UsbAttach {
                    id,
                    device,
                    name: usb.name,
                    accessory: usb.accessory,
                })?;
            }
            "usb_detach" => {
                let device = arguments["device"].as_u64().ok_or("device is required")?;
                manager.request(Request::UsbDetach { id, device })?;
            }
            "run_program" => {
                let words: Vec<String> = arguments["arguments"]
                    .as_array()
                    .map(|words| {
                        words
                            .iter()
                            .filter_map(|word| word.as_str().map(Into::into))
                            .collect()
                    })
                    .unwrap_or_default();
                let program = string("program")?;
                let limit = Duration::from_secs(thufur_mcp::timeout(arguments));
                let directory = arguments["directory"].as_str();
                let ran = manager
                    .session(id)?
                    .run(program, &words, directory, limit)?;
                let exit = match ran.exit {
                    Exit::Code(code) => json!({"code": code}),
                    Exit::Signal(signal) => json!({"signal": signal}),
                    Exit::Failed(reason) => json!({"failed": reason}),
                };
                return Ok(thufur_mcp::ran(
                    exit,
                    &ran.output,
                    &ran.errors,
                    ran.timed_out,
                ));
            }
            "write_file" => {
                let bytes = thufur_mcp::file_content(arguments)?;
                let path = string("guest_path")?;
                let size = manager.session(id)?.put_file(path, bytes)?;
                return Ok(text(format!("Wrote {size} bytes.")));
            }
            "read_file" => {
                let path = string("guest_path")?;
                let bytes = manager.session(id)?.get_file(path, thufur_mcp::MAX_FILE)?;
                return Ok(thufur_mcp::file_answer(bytes));
            }
            "click" | "drag" => {
                let size = self.sizes.get(&id).copied().unwrap_or((1920, 1080));
                for (x, y, buttons) in thufur_mcp::gesture(name, arguments, size)? {
                    Self::pointer(&manager, id, (x, y), buttons)?;
                }
            }
            "scroll" => {
                let size = self.sizes.get(&id).copied().unwrap_or((1920, 1080));
                let (x, y, vertical, horizontal) = thufur_mcp::scroll(arguments, size)?;
                Self::pointer(&manager, id, (x, y), 0)?;
                manager.request(Request::Wheel {
                    id,
                    vertical: i16::from(vertical) * DETENT,
                    horizontal: i16::from(horizontal) * DETENT,
                })?;
            }
            _ => return Err(format!("unknown tool {name}")),
        }
        Ok(thufur_mcp::done())
    }

    fn display(&mut self, path: &str) -> Result<thufur_mcp::Picture, String> {
        let manager = self.manager()?;
        let view = Self::machine(&manager, Path::new(path))?;
        if let Some(holder) = self.holder(&self.connections.lock().unwrap(), &view) {
            return Err(format!("{holder} is using this machine in the app."));
        }
        display(&manager, view.machine.config.id)
    }
}

/// What a machine's primary display shows.
fn display(manager: &Manager, id: Uuid) -> Result<thufur_mcp::Picture, String> {
    let snapshot: Arc<Snapshot> = manager
        .frame(id, 0)
        .ok_or("The machine shows nothing yet.")?;
    let frame = (snapshot.frames.iter())
        .find(|frame| frame.primary())
        .or_else(|| snapshot.frames.first())
        .ok_or("The display is off or shows no signal.")?;
    Ok(picture(frame))
}

fn picture(frame: &Frame) -> thufur_mcp::Picture {
    let (width, height) = (frame.width(), frame.height());
    let stride = frame.stride() as usize;
    let rgb = thufur_vmm_protocol::png::rgb_from_bgra(frame.pixels(), width, height, stride);
    thufur_mcp::Picture { rgb, width, height }
}

/// The picture of the head that just began showing a guest window, which may
/// take a moment to arrive.
fn window_picture(manager: &Manager, id: Uuid, head: u32) -> Result<Vec<Value>, String> {
    for _ in 0..20 {
        let snapshot = manager.frame(id, 0);
        let frame = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.windows.iter().find(|frame| frame.head() == head));
        if let Some(frame) = frame {
            return Ok(thufur_mcp::window_picture(&picture(frame)));
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err("The window's picture did not arrive.".into())
}

/// What `list` says of a machine, which `holder` uses.
fn describe(view: &MachineView, holder: Option<String>) -> String {
    let status = serde_json::to_value(view.state.status).unwrap_or_default();
    let mut about = vec![status.as_str().unwrap_or("unknown").to_owned()];
    // What the guest says of itself, from either set of tools.
    let tools = view.state.tools.as_ref();
    let vmware = view.state.vmware_tools.as_ref();
    about.extend(tools.map(|tools| format!("Thufur Tools {} connected", tools.version)));
    about.extend(
        tools
            .map(|tools| tools.system.clone())
            .or_else(|| vmware.and_then(|tools| tools.system.clone())),
    );
    about.extend(
        tools
            .and_then(|tools| tools.addresses.first().cloned())
            .or_else(|| vmware.and_then(|tools| tools.address.clone())),
    );
    about.extend(holder.map(|holder| format!("used by {holder}")));
    let path = plain_path(&view.machine.path);
    format!("{} ({})", path.display(), about.join(", "))
}

/// The `usb_devices` answer, one device a line.
fn usb_devices(manager: &Manager) -> String {
    let views = manager.views();
    let lines: Vec<_> = (manager.usb_devices().iter())
        .map(|device| {
            let holder = views
                .iter()
                .find(|view| view.state.usb.iter().any(|usb| usb.id == device.id))
                .map_or("on no machine".into(), |view| {
                    format!("on {}", plain_path(&view.machine.path).display())
                });
            format!(
                "{} {:04x}:{:04x} {} ({} speed, {holder})",
                device.id, device.vendor, device.product, device.name, device.speed
            )
        })
        .collect();
    match lines.is_empty() {
        true => "No USB devices: the user gives the app one with “Use with Thufur” in \
                 Virtual Machine Accessories, in the menu bar."
            .into(),
        false => lines.join("\n"),
    }
}

fn snapshot(
    manager: &Manager,
    view: &MachineView,
    operation: &str,
    arguments: &Value,
) -> Result<Vec<Value>, String> {
    let id = view.machine.config.id;
    let string = |key: &str| arguments[key].as_str().map(str::to_owned);
    let request = match operation {
        "snapshots" => return pretty(&manager.request(Request::Snapshots { id })?),
        "snapshot" => Request::CreateSnapshot {
            id,
            name: string("name").ok_or("name is required")?,
        },
        _ => {
            let wanted = string("snapshot").ok_or("snapshot is required")?;
            let found = thufur_config::snapshot::find(&view.machine.path, &wanted)?;
            Request::RestoreSnapshot {
                id,
                snapshot: found.ok_or("The machine has no such snapshot.")?,
            }
        }
    };
    let answer = manager.request(request)?;
    Ok(answer["id"].as_str().map_or_else(thufur_mcp::done, text))
}

fn pretty(value: &impl serde::Serialize) -> Result<Vec<Value>, String> {
    let printed = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    Ok(text(printed))
}

#[cfg(test)]
mod tests {
    use std::{io::Write, net::Shutdown};
    use thufur_platform::{LocalStream, peer_gone};

    #[test]
    fn a_client_that_only_stops_writing_is_not_gone() {
        let (app, client) = LocalStream::pair().unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        assert!(!peer_gone(&app));
        (&app).write_all(b"reply").unwrap();
        drop(client);
        assert!(peer_gone(&app));
    }
}
