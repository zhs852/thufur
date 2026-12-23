//! `thufur mcp`: the Model Context Protocol on standard input and output.
//! It runs each machine it starts as `thufur run --headless --monitor
//! unix:…` and drives it through that monitor, opening no port; calls for a
//! machine the app runs go to the app's socket when the app allows agents.
use crate::bundle;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use thufur_mcp::{Kind, Tools, text, tool};
use thufur_platform::LocalStream;

/// The time between a gesture's pointer states, so the guest sees each.
const PACE: Duration = Duration::from_millis(20);

/// What this server adds to the machine tools' guidance.
const INSTRUCTIONS: &str = "This server runs Thufur virtual machine bundles without a window: \
    create or check a bundle, then run it. When the Thufur app allows agents, list also shows the \
    machines in its library, and run starts one of them in the app, in the background unless \
    show is set; one agent at a time uses each of the app's running machines.";

struct Machine {
    child: Child,
    monitor: BufReader<LocalStream>,
    runtime: thufur_config::bundle::RuntimeDirectory,
    /// The size of its last screenshot, which clicks are given in.
    size: (u32, u32),
}

impl Machine {
    fn display(&mut self) -> Result<thufur_mcp::Picture, String> {
        let file = self.runtime.join("screen.png");
        self.request(&format!("screenshot {}", file.display()))?;
        picture(&fs::read(&file).map_err(|e| e.to_string())?)
    }

    /// Sends one monitor line and waits for its answer, skipping events.
    fn request(&mut self, line: &str) -> Result<Value, String> {
        writeln!(self.monitor.get_mut(), "{line}")
            .map_err(|e| format!("the machine stopped: {e}"))?;
        loop {
            let mut text = String::new();
            if self
                .monitor
                .read_line(&mut text)
                .map_err(|e| e.to_string())?
                == 0
            {
                return Err("the machine stopped".into());
            }
            let answer: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            match answer["ok"].as_bool() {
                Some(true) => return Ok(answer),
                Some(false) => return Err(answer["error"].as_str().unwrap_or("failed").into()),
                None => {}
            }
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = writeln!(self.monitor.get_mut(), "quit");
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn app_socket() -> Option<PathBuf> {
    thufur_mcp::socket::agents().filter(|socket| socket.exists())
}

/// The connection to the app, opened at the first call that finds the app
/// allowing agents and then kept, since the app counts it as one agent and
/// can end it; once ended, it is not reopened.
#[derive(Default)]
enum App {
    #[default]
    Unopened,
    Open(BufReader<LocalStream>),
    Ended,
}

impl App {
    fn connect(path: &Path, client_info: &Value) -> Option<Self> {
        let mut stream = BufReader::new(thufur_mcp::socket::connect(path).ok()?);
        let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": thufur_mcp::PROTOCOL, "capabilities": {},
                       "clientInfo": client_info}});
        writeln!(stream.get_mut(), "{hello}").ok()?;
        let mut line = String::new();
        stream.read_line(&mut line).ok()?;
        let reply: Value = serde_json::from_str(&line).ok()?;
        if reply["id"] != 1 || reply["result"]["protocolVersion"] != thufur_mcp::PROTOCOL {
            return None;
        }
        let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        writeln!(stream.get_mut(), "{initialized}").ok()?;
        Some(Self::Open(stream))
    }
}

#[derive(Default)]
struct Server {
    machines: HashMap<PathBuf, Machine>,
    app: App,
    client_info: Value,
}

impl Server {
    /// Calls a tool of the app's, or `None` when the app does not take it.
    fn app_call(&mut self, name: &str, arguments: &Value) -> Option<Result<Vec<Value>, String>> {
        if let App::Unopened = self.app {
            self.app = App::connect(&app_socket()?, &self.client_info)?;
        }
        let App::Open(stream) = &mut self.app else {
            return None;
        };
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        let mut line = String::new();
        if writeln!(stream.get_mut(), "{call}").is_err()
            || matches!(stream.read_line(&mut line), Ok(0) | Err(_))
        {
            self.app = App::Ended;
            return None;
        }
        let reply: Value = serde_json::from_str(&line).ok()?;
        let result = &reply["result"];
        let content = result["content"].as_array().cloned().unwrap_or_default();
        Some(if result["isError"].as_bool() == Some(true) {
            Err(content
                .first()
                .and_then(|item| item["text"].as_str())
                .unwrap_or("the app failed")
                .into())
        } else {
            Ok(content)
        })
    }

    /// The app's library, one bundle and its state a line, when the app allows
    /// agents.
    fn app_library(&mut self) -> Option<String> {
        let content = self.app_call("list", &json!({}))?.ok()?;
        Some(content.first()?["text"].as_str()?.to_owned())
    }

    /// Whether the app allows agents and has the bundle at `path` in its
    /// library.
    fn in_app(&mut self, path: &Path) -> bool {
        self.app_library().is_some_and(|library| {
            library.lines().any(|line| {
                let bundle = line.rsplit_once(" (").map_or(line, |(bundle, _)| bundle);
                canonical(Path::new(bundle)).is_ok_and(|bundle| bundle == path)
            })
        })
    }

    /// Calls a tool of the app's for a machine this server does not run.
    fn forward(&mut self, name: &str, arguments: &Value) -> Result<Vec<Value>, String> {
        self.app_call(name, arguments).unwrap_or_else(|| {
            Err(if let App::Ended = self.app {
                "The app disconnected this server.".into()
            } else {
                "The machine is not running here or in an app that allows agents.".into()
            })
        })
    }
}

/// Serves MCP until standard input ends, then quits the machines it runs.
pub fn serve() -> Result<(), String> {
    let mut server = Server::default();
    thufur_mcp::serve(
        io::stdin().lock(),
        io::stdout().lock(),
        &mut server,
        &thufur_mcp::instructions(INSTRUCTIONS),
    )
    .map_err(|e| e.to_string())
}

impl Tools for Server {
    fn initialize(&mut self, client_info: &Value) {
        self.client_info = client_info.clone();
    }

    fn tools(&mut self) -> Vec<Value> {
        let path = thufur_mcp::path();
        let mut tools = vec![
            tool(
                "create",
                "Create Machine",
                "Creates a blank machine bundle, whose config.toml the user then edits before it \
                 runs.",
                json!({"path": path,
                    "disk_gib":
                        {"type": "integer", "description": "Disk size in GiB; 64 by default."},
                    "guest": {"type": "string", "enum": ["windows", "linux", "blackberry_10", "other"],
                        "description": "The system the machine is for; windows by default."},
                    "architecture": {"type": "string", "enum": thufur_config::Architecture::RUNNABLE,
                        "description": "The guest's usual architecture on this host by default."},
                    "optical": {"type": "string", "description":
                        "An installer image to copy into the bundle, which the machine then \
                         starts from."}}),
                &["path"],
                Kind::Action,
            ),
            tool(
                "check",
                "Check Bundle",
                "Validates a bundle and returns its machine and execution backend.",
                json!({"path": path, "restore": {"type": "boolean", "description":
                    "Check the saved configuration for a restore."}}),
                &["path"],
                Kind::ReadOnly,
            ),
            tool(
                "list",
                "List Machines",
                "Lists the machines this server runs, with the Thufur Tools and address of each, \
                 and the app's library and machine states when the app allows agents.",
                json!({}),
                &[],
                Kind::ReadOnly,
            ),
            tool(
                "run",
                "Run Machine",
                "Starts a bundle without a window, or in the app when it is in the app's \
                 library, continuing its saved state there.",
                json!({"path": path, "restore":
                    {"type": "boolean", "description": "Continue the bundle's saved state."},
                    "show": thufur_mcp::show()}),
                &["path"],
                Kind::Action,
            ),
        ];
        tools.extend(thufur_mcp::machine_tools());
        tools
    }

    fn display(&mut self, path: &str) -> Result<thufur_mcp::Picture, String> {
        let path = canonical(Path::new(path))?;
        let machine = self.machines.get_mut(&path);
        machine
            .ok_or("This server does not run that machine.")?
            .display()
    }

    fn call(&mut self, name: &str, arguments: &Value) -> Result<Vec<Value>, String> {
        // A guest may have shut down since the last call.
        (self.machines).retain(|_, machine| !matches!(machine.child.try_wait(), Ok(Some(_))));
        if name == "batch" {
            let path = canonical(Path::new(arguments["path"].as_str().unwrap_or_default()))?;
            if !self.machines.contains_key(&path) {
                let mut arguments = arguments.clone();
                arguments["path"] = json!(path);
                return self.forward(name, &arguments);
            }
            return thufur_mcp::batch(self, arguments);
        }
        let path = || {
            arguments["path"]
                .as_str()
                .map(PathBuf::from)
                .ok_or_else(|| "path is required".to_string())
        };
        match name {
            "create" => {
                let path = path()?;
                let blank = bundle::Blank::from_arguments(arguments)?;
                bundle::create(&path, &blank)?;
                Ok(text(format!(
                    "Created {}; edit its config.toml before running it.",
                    path.display()
                )))
            }
            "check" => {
                let resources = bundle::ResourceArgs::default().resolve()?;
                let restore = arguments["restore"].as_bool().unwrap_or(false);
                let opened = bundle::open(&path()?, &resources, restore, bundle::Mode::Check)?;
                Ok(text(opened.description(true)?))
            }
            "list" => {
                let mut lines: Vec<_> = self
                    .machines
                    .iter_mut()
                    .map(|(path, machine)| {
                        let answer = machine.request("agent").unwrap_or_default();
                        let mut about = vec!["running".to_string()];
                        if let Some(version) = answer["agent"]["version"].as_str() {
                            about.push(format!("Thufur Tools {version} connected"));
                        }
                        if let Some(system) = answer["agent"]["name"].as_str() {
                            about.push(system.into());
                        }
                        let addresses = answer["network"]["addresses"].as_array();
                        if let Some(address) = addresses.and_then(|a| a.first()?.as_str()) {
                            about.push(address.into());
                        }
                        format!("{} ({})", path.display(), about.join(", "))
                    })
                    .collect();
                if let Some(app) = self.app_library() {
                    lines.push("In the app:".into());
                    lines.extend(app.lines().map(str::to_owned));
                }
                Ok(text(lines.join("\n")))
            }
            "run" => {
                let path = canonical(&path()?)?;
                if self.machines.contains_key(&path) {
                    return Err("The machine is already running.".into());
                }
                if self.in_app(&path) {
                    let show = arguments["show"].as_bool().unwrap_or(false);
                    return self.forward(name, &json!({"path": path, "show": show}));
                }
                let restore = arguments["restore"].as_bool().unwrap_or(false);
                let machine = start(&path, restore)?;
                self.machines.insert(path.clone(), machine);
                Ok(text(format!("Running {}.", path.display())))
            }
            "snapshots" => Ok(text(crate::snapshot::list(&path()?)?)),
            _ => {
                let path = canonical(&path()?)?;
                let Some(machine) = self.machines.get_mut(&path) else {
                    if matches!(name, "snapshot" | "restore_snapshot") && !self.in_app(&path) {
                        return operate_stopped(&path, name, arguments);
                    }
                    // The app runs it, if anyone does.
                    let mut arguments = arguments.clone();
                    arguments["path"] = json!(path);
                    return self.forward(name, &arguments);
                };
                if name == "stop" {
                    self.machines.remove(&path);
                    return Ok(text("Stopped."));
                }
                operate(machine, &path, name, arguments)
            }
        }
    }
}

/// Takes or restores a snapshot of a bundle no one runs.
fn operate_stopped(path: &Path, name: &str, arguments: &Value) -> Result<Vec<Value>, String> {
    let string = |key: &str| arguments[key].as_str();
    if name == "snapshot" {
        let id = crate::snapshot::create(path, string("name").ok_or("name is required")?)?;
        return Ok(text(id.to_string()));
    }
    let snapshot = string("snapshot").ok_or("snapshot is required")?;
    crate::snapshot::restore(path, snapshot)?;
    Ok(thufur_mcp::done())
}

fn operate(
    machine: &mut Machine,
    path: &Path,
    name: &str,
    arguments: &Value,
) -> Result<Vec<Value>, String> {
    let done = || Ok(thufur_mcp::done());
    let string = |key: &str| {
        arguments[key]
            .as_str()
            .ok_or_else(|| format!("{key} is required"))
    };
    match name {
        "power" => {
            machine.request("shutdown")?;
            done()
        }
        "resize_display" => {
            let (width, height) = thufur_mcp::display_size(arguments)?;
            machine.request(&format!("viewport {width}x{height}"))?;
            done()
        }
        "screenshot" if arguments["window"].is_u64() => {
            let window = arguments["window"].as_u64().unwrap_or(0);
            let answer = machine.request(&format!("capture {window}"))?;
            let head = answer["head"].as_u64().ok_or("the machine gave no head")?;
            let file = machine.runtime.join("window.png");
            let shot = window_picture(machine, head, &file);
            let ended = machine.request("capture off");
            let image = shot?;
            ended?;
            Ok(thufur_mcp::window_picture(&picture(&image)?))
        }
        "windows" => Ok(text(pretty(&machine.request("windows")?["windows"])?)),
        "applications" => Ok(text(pretty(
            &machine.request("applications")?["applications"],
        )?)),
        "launch" => {
            let application = arguments["application"]
                .as_u64()
                .ok_or("application is required")?;
            machine.request(&format!("launch {application}"))?;
            done()
        }
        "window_control" => {
            machine.request(&format!(
                "window {}",
                thufur_mcp::window_control(arguments)?
            ))?;
            done()
        }
        "screenshot" => {
            let last = Some(machine.size);
            let (content, size) = thufur_mcp::screenshot(&machine.display()?, arguments, last)?;
            machine.size = size;
            Ok(content)
        }
        "type_text" => {
            machine.request(&format!("type {}", string("text")?.replace('\n', "\\n")))?;
            done()
        }
        "press_keys" => {
            let usages = thufur_mcp::usages(string("keys")?)?;
            let keys: Vec<_> = usages.iter().map(|usage| format!("{usage:#x}")).collect();
            machine.request(&format!("key {}", keys.join("+")))?;
            done()
        }
        "write_clipboard" => {
            machine.request(&format!("clipboard {}", json!(string("text")?)))?;
            done()
        }
        "run_program" => {
            let program = json!({
                "program": string("program")?,
                "arguments": arguments["arguments"].as_array().cloned().unwrap_or_default(),
                "directory": arguments["directory"].as_str(),
                "timeout": thufur_mcp::timeout(arguments),
            });
            let answer = machine.request(&format!("run {program}"))?;
            let text = |key: &str| answer[key].as_str().unwrap_or_default().as_bytes().to_vec();
            let timed_out = answer["timed_out"].as_bool().unwrap_or(false);
            Ok(thufur_mcp::ran(
                answer["exit"].clone(),
                &text("output"),
                &text("errors"),
                timed_out,
            ))
        }
        "write_file" => {
            let bytes = thufur_mcp::file_content(arguments)?;
            let staged = staging()?;
            std::fs::write(&staged, &bytes).map_err(|e| e.to_string())?;
            let request = json!([staged.to_string_lossy(), string("guest_path")?]);
            let answer = machine.request(&format!("put {request}"));
            let _ = std::fs::remove_file(&staged);
            Ok(text(format!("Wrote {} bytes.", answer?["bytes"])))
        }
        "read_file" => {
            let staged = staging()?;
            let request = json!([string("guest_path")?, staged.to_string_lossy()]);
            let answer = machine.request(&format!("get {request}"));
            let bytes = std::fs::read(&staged);
            let _ = std::fs::remove_file(&staged);
            answer?;
            let bytes = bytes.map_err(|e| e.to_string())?;
            match bytes.len() <= thufur_mcp::MAX_FILE {
                true => Ok(thufur_mcp::file_answer(bytes)),
                false => Err("The file is larger than 16 MiB.".into()),
            }
        }
        "read_clipboard" => {
            let answer = machine.request("clipboard")?;
            match (answer["text"].as_str(), answer["png"].as_str()) {
                (Some(text), _) => Ok(thufur_mcp::text(text)),
                (None, Some(png)) => {
                    let size = |key: &str| answer[key].as_u64().unwrap_or(0) as u32;
                    Ok(thufur_mcp::encoded_image(
                        png.to_owned(),
                        size("width"),
                        size("height"),
                    ))
                }
                (None, None) => Err("the machine gave no clipboard".into()),
            }
        }
        "click" | "drag" => {
            for (x, y, buttons) in thufur_mcp::gesture(name, arguments, machine.size)? {
                machine.request(&format!("pointer {x} {y} {buttons}"))?;
                thread::sleep(PACE);
            }
            done()
        }
        "scroll" => {
            let (x, y, vertical, horizontal) = thufur_mcp::scroll(arguments, machine.size)?;
            machine.request(&format!("pointer {x} {y} 0"))?;
            machine.request(&format!("scroll {vertical} {horizontal}"))?;
            done()
        }
        "restore_snapshot" => Err("Shut down the machine before restoring a snapshot.".into()),
        "snapshot" => {
            let staged = thufur_config::snapshot::begin(path, string("name")?)?;
            let picture = staged.preview();
            // A machine without a display has no picture, and part of one is of no use.
            if (machine.request(&format!("screenshot {}", picture.display()))).is_err() {
                let _ = std::fs::remove_file(picture);
            }
            let (id, copies) = (staged.snapshot.id, json!(staged.copies));
            machine.request(&format!("snapshot-disks {id} {copies}"))?;
            staged.commit()?;
            Ok(text(id.to_string()))
        }
        _ => Err(format!("unknown tool {name}")),
    }
}

/// Waits for a head that just began showing a window to give its picture.
fn window_picture(machine: &mut Machine, head: u64, file: &Path) -> Result<Vec<u8>, String> {
    let mut attempts = 20;
    loop {
        attempts -= 1;
        match machine.request(&format!("screenshot-head {head} {}", file.display())) {
            Ok(_) => return fs::read(file).map_err(|e| e.to_string()),
            Err(_) if attempts > 0 => thread::sleep(Duration::from_millis(50)),
            Err(error) => return Err(error),
        }
    }
}

/// A file of this process's own in the temporary directory, for a file
/// crossing through the monitor.
fn staging() -> Result<PathBuf, String> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!("thufur-mcp-{}-{next}", std::process::id());
    Ok(std::env::temp_dir().join(name))
}

fn picture(png: &[u8]) -> Result<thufur_mcp::Picture, String> {
    let (rgb, width, height) =
        thufur_vmm_protocol::png::to_rgb(png).ok_or("the machine's screenshot is unreadable")?;
    Ok(thufur_mcp::Picture { rgb, width, height })
}

fn pretty(value: &Value) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|e| e.to_string())
}

fn canonical(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Runs the bundle at `path` in a child process and connects to its
/// monitor.
fn start(path: &Path, restore: bool) -> Result<Machine, String> {
    // Consent to bridge comes before the monitor.
    let consent = cfg!(windows) && thufur_config::bundle::read_config(path)?.network.bridged();
    let timeout = Duration::from_secs(if consent { 300 } else { 30 });
    let runtime = thufur_config::bundle::runtime_directory("monitor")?;
    let socket = runtime.join("monitor");
    let log = fs::File::create(runtime.join("log")).map_err(|e| e.to_string())?;
    let mut command = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    command
        .arg("run")
        .arg(path)
        .args(["--headless", "--monitor"]);
    command.arg(format!("unix:{}", socket.display()));
    if restore {
        command.arg("--restore");
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    let stream = loop {
        if let Ok(stream) = LocalStream::connect(&socket) {
            break stream;
        }
        let error = match child.try_wait() {
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            Ok(Some(_)) => {
                let log = fs::read_to_string(runtime.join("log")).unwrap_or_default();
                let last = log.lines().rev().find(|line| line.starts_with("thufur: "));
                return Err(last
                    .unwrap_or("thufur: the machine did not start")
                    .to_string());
            }
            Ok(None) => "Timed out waiting for the machine's monitor.".into(),
            Err(error) => error.to_string(),
        };
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    };
    Ok(Machine {
        child,
        runtime,
        monitor: BufReader::new(stream),
        // The size a headless machine starts at, until a screenshot tells.
        size: thufur_vmm_protocol::VIEWPORT,
    })
}
