//! The monitor: requests one line at a time from
//! standard input or a Unix socket, each answered with one line of JSON once
//! the machine has carried it out, and the machine's state changes as JSON
//! lines between them.
use crate::tools::{Report, Session};
use serde_json::{Map, Value, json};
use std::{
    collections::VecDeque,
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
    thread,
    time::Duration,
};
use thufur_guest::{
    Clipboard,
    protocol::message::{Answer as QueryAnswer, Position, Query, TrayClick},
};
use thufur_platform::{LocalStream, SocketFile, listen};
use thufur_vmm::control::Events;
use thufur_vmm_protocol::{Battery, Envelope, Event, Request};

/// What `thufur help run` lists after the options.
pub const HELP: &str = "\
Monitor requests (--monitor), one per line, each answered with a line of JSON:
  power, reset, quit             Press the power button, reset, quit
  shutdown, reboot               Ask Thufur Tools, or else press power or reset
  pause, resume                  Pause or resume the machine
  save PATH                      Save the machine state to PATH
  snapshot NAME PATH             Snapshot the machine and its disks
  snapshot-disks NAME [[FROM, TO], …]
                                 Snapshot the disks alone and copy files of the same moment, then
                                 go on
  key, type, down USAGE, up USAGE, pointer, scroll
                                 Keyboard and pointer input
  screenshot                     Capture the display
  viewport WIDTHxHEIGHT[@HZ]     Ask the guest for a display size, or unplug it with 0x0
  optical, floppy                Change removable media
  cable in|out                   Plug the network cable in or pull it out
  reclaim MEGABYTES|auto         Hold back memory the guest's driver returns, or follow the host's need
  agent, clipboard [TEXT], windows, applications, window, launch,
  seamless on|off, tray, tray dismiss, media
                                 Thufur Tools: status, clipboard, windows, apps, tray, media
  run, put HOST GUEST, get GUEST HOST
                                 Run a program, copy files in or out, where the machine allows commands
Events arrive on the same channel: agent, agent_gone, guest_offer, network, media.

When included, Thufur Tools.iso is in Thufur.app/Contents/Resources on macOS
or share/thufur beside bin on Linux and Windows. Use optical PATH to insert it.";

#[derive(Clone)]
pub enum Monitor {
    Stdio,
    Unix(PathBuf),
}

impl Monitor {
    pub fn socket(&self) -> Option<SocketFile> {
        match self {
            Self::Stdio => None,
            Self::Unix(path) => Some(SocketFile::bound(path)),
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "stdio" => Ok(Self::Stdio),
            _ => text
                .strip_prefix("unix:")
                .map(|path| Self::Unix(path.into()))
                .ok_or_else(|| format!("not a monitor: {text}; use stdio or unix:PATH")),
        }
    }
}

/// A client may finish writing before its last request completes. Only
/// unsolicited events follow the most recent connection.
#[derive(Default)]
struct Replies {
    client: Option<Arc<LocalStream>>,
    lines: VecDeque<Line>,
}

struct Line {
    client: Option<Arc<LocalStream>>,
    last: Option<u64>,
    reply: Answer,
}

type Answer = Result<Map<String, Value>, String>;

fn send(client: Option<&LocalStream>, value: Value) {
    fn line(mut output: impl Write, value: Value) {
        let _ = writeln!(output, "{value}");
        let _ = output.flush();
    }
    match client {
        Some(stream) => line(stream, value),
        None => line(io::stdout().lock(), value),
    }
}

impl Replies {
    fn write(&self, value: Value) {
        send(self.client.as_deref(), value);
    }

    /// Answers the lines at the front that wait for no request.
    fn flush(&mut self) {
        while let Some(line) = self.lines.pop_front_if(|line| line.last.is_none()) {
            send(line.client.as_deref(), answer(line.reply));
        }
    }
}

/// Starts reading `monitor`, sending its requests to the machine and the
/// clipboard's to the Thufur Tools session, and returns the events callback
/// that answers them and the session's report.
pub fn serve(
    monitor: &Monitor,
    requests: Sender<Envelope>,
    tools: Arc<OnceLock<Arc<dyn Session>>>,
) -> Result<(Events, Report), String> {
    let replies = Arc::new(Mutex::new(Replies::default()));
    let listener = match monitor {
        Monitor::Stdio => None,
        Monitor::Unix(path) => {
            Some(listen(path).map_err(|e| format!("monitor {}: {e}", path.display()))?)
        }
    };
    {
        let replies = Arc::clone(&replies);
        thread::spawn(move || {
            let mut id = 0;
            match listener {
                None => read(io::stdin().lock(), &replies, &requests, &tools, &mut id),
                Some(listener) => {
                    for stream in listener.incoming().flatten() {
                        let stream = Arc::new(stream);
                        replies.lock().unwrap().client = Some(Arc::clone(&stream));
                        read(
                            BufReader::new(&*stream),
                            &replies,
                            &requests,
                            &tools,
                            &mut id,
                        );
                    }
                }
            }
        });
    }
    let said = Arc::clone(&replies);
    let report: Report = Arc::new(move |value| said.lock().unwrap().write(value));
    let events: Events = Arc::new(move |event| {
        let mut replies = replies.lock().unwrap();
        match event {
            Event::Done { id, result } => {
                let Some(line) = replies.lines.front_mut() else {
                    return;
                };
                if let (Err(message), Ok(_)) = (result, &line.reply) {
                    line.reply = Err(message);
                }
                if line.last == Some(id) {
                    line.last = None;
                    replies.flush();
                }
            }
            Event::Running => replies.write(json!({"event": "running"})),
            Event::Paused => replies.write(json!({"event": "paused"})),
            Event::Reset => replies.write(json!({"event": "reset"})),
            Event::NativeDisplay(on) => {
                NATIVE.store(on, Ordering::SeqCst);
                replies.write(json!({"event": "native_display", "on": on}));
            }
            Event::AbsolutePointer(on) => {
                replies.write(json!({"event": "absolute_pointer", "on": on}));
            }
            Event::Asleep(on) => replies.write(json!({"event": "asleep", "on": on})),
            Event::OpticalEjected => replies.write(json!({"event": "optical_ejected"})),
            Event::RemovableEjected => replies.write(json!({"event": "removable_ejected"})),
            Event::UsbRemoved(id) => replies.write(json!({"event": "usb_removed", "id": id})),
            Event::Notice(text) => replies.write(json!({"event": "notice", "text": text})),
            // The terminal shows the machine's reports.
            Event::Report(_) => {}
            Event::Exited(_) => {}
        }
    });
    Ok((events, report))
}

/// Whether Thufur's display driver runs, which then takes a viewport
/// itself.
static NATIVE: AtomicBool = AtomicBool::new(false);

fn answer(reply: Answer) -> Value {
    match reply {
        Ok(mut fields) => {
            fields.insert("ok".into(), true.into());
            fields.into()
        }
        Err(error) => json!({"ok": false, "error": error}),
    }
}

/// Sends each line's requests; a line with none is answered in its turn.
fn read(
    input: impl BufRead,
    replies: &Mutex<Replies>,
    requests: &Sender<Envelope>,
    tools: &OnceLock<Arc<dyn Session>>,
    id: &mut u64,
) {
    for line in input.lines() {
        let Ok(line) = line else { break };
        let mut batch = Vec::new();
        let session = || {
            tools
                .get()
                .ok_or_else(|| "the machine has no Thufur Tools session".to_string())
        };
        let reply = match line.split_once(' ') {
            None if line.trim() == "agent" => session().map(|tools| {
                let agent = tools.agent().map(|agent| {
                    json!({"name": agent.name, "version": agent.version, "features": features(&agent)})
                });
                fields(json!({"agent": agent, "network": tools.network()}))
            }),
            None if line.trim() == "clipboard" => session()
                .and_then(|tools| tools.read_clipboard())
                .map(clipboard_answer),
            Some(("clipboard", text)) => clipboard(text)
                .and_then(|text| session().and_then(|tools| tools.write_clipboard(&text)))
                .map(|()| Map::new()),
            Some(("media", command)) => media_command(command.trim()).and_then(|command| {
                session()?.media(command);
                Ok(Map::new())
            }),
            Some(("run", command)) => program(command).and_then(|program| {
                let limit = Duration::from_secs(program.timeout);
                let directory = program.directory.as_deref();
                session()?
                    .run(&program.program, &program.arguments, directory, limit)
                    .map(ran)
            }),
            Some(("put", paths)) => two_paths(paths).and_then(|(from, to)| {
                let file = std::fs::File::open(&from).map_err(|e| format!("{from}: {e}"))?;
                let size = file.metadata().map_err(|e| e.to_string())?.len();
                let bytes = session()?.put_file(&to, Box::new(file), size)?;
                Ok(fields(json!({"bytes": bytes})))
            }),
            Some(("get", paths)) => two_paths(paths).and_then(|(from, to)| {
                let file = std::fs::File::create(&to).map_err(|e| format!("{to}: {e}"))?;
                let bytes = session()?.get_file(&from, Box::new(file))?;
                Ok(fields(json!({"bytes": bytes})))
            }),
            // As the app's Shut Down, the guest's tools first, Thufur's or
            // else VMware's, where the power button might only put it to
            // sleep, and else the power button or, to restart, a reset.
            None if matches!(line.trim(), "shutdown" | "reboot") => {
                let restart = line.trim() == "reboot";
                let asked = tools.get().is_some_and(|tools| tools.guest_power(restart));
                let through = match (asked, restart) {
                    (true, _) => "tools",
                    (false, false) => {
                        batch.push(Request::PowerButton);
                        "power button"
                    }
                    (false, true) => {
                        batch.push(Request::Reset);
                        "reset"
                    }
                };
                Ok(fields(json!({"through": through})))
            }
            None if line.trim() == "vmware" => session().map(|tools| {
                let mut answer = fields(crate::tools::vmware_tools(&tools.guest_tools()));
                answer.remove("event");
                answer
            }),
            None if line.trim() == "windows" => session()
                .and_then(|tools| tools.query(Query::Windows))
                .map(answered),
            None if line.trim() == "applications" => session()
                .and_then(|tools| tools.query(Query::Applications))
                .map(answered),
            Some(("capture", "off")) => session()
                .and_then(|tools| tools.query(Query::EndCapture))
                .map(|_| Map::new()),
            Some(("capture", window)) => match window.parse() {
                Ok(window) => session()
                    .and_then(|tools| tools.query(Query::Capture(window)))
                    .and_then(captured),
                Err(_) => Err("capture takes a window's number or off".to_string()),
            },
            Some(("window", rest)) => thufur_guest::window_request(rest).and_then(|(window, control)| {
                session().map(|tools| {
                    tools.window_control(window, control);
                    Map::new()
                })
            }),
            Some(("focus", state @ ("on" | "off"))) => session().map(|tools| {
                tools.focus(state == "on");
                Map::new()
            }),
            Some(("tray", "dismiss")) => session().map(|tools| {
                tools.tray_dismiss();
                Map::new()
            }),
            Some(("tray", rest)) => tray_click(rest).and_then(|(id, click, at)| {
                session().map(|tools| {
                    tools.tray_click(id, click, at);
                    Map::new()
                })
            }),
            Some(("launch", id)) => match id.parse() {
                Ok(id) => session().map(|tools| {
                    tools.launch(id);
                    Map::new()
                }),
                Err(_) => Err("launch takes an application's number".to_string()),
            },
            // As in the app, the guest's windows show with the host's pointer.
            Some(("seamless", state @ ("on" | "off"))) => session().map(|tools| {
                tools.seamless(state == "on");
                batch.push(Request::HostPointer(state == "on"));
                Map::new()
            }),
            _ => command(&line, &mut |request| batch.push(request)).map(|()| {
                // As in the app, VMware Tools take the size where Thufur's
                // display driver does not.
                if let Some(Request::Viewport { width, height, .. }) = batch.first()
                    && !NATIVE.load(Ordering::SeqCst)
                    && let Some(tools) = tools.get()
                {
                    tools.guest_topology(&[(*width, *height)]);
                }
                Map::new()
            }),
        };
        {
            let mut replies = replies.lock().unwrap();
            let last = batch.len().checked_sub(1).map(|last| *id + 1 + last as u64);
            let client = replies.client.clone();
            replies.lines.push_back(Line {
                client,
                last,
                reply,
            });
            replies.flush();
        }
        for request in batch {
            *id += 1;
            // A key's press and release, with any modifiers around them, go
            // back to back; the pace follows each release of a key that is
            // not a modifier.
            let pace = matches!(request, Request::Key { usage, down: false } if usage < 0xe0);
            let _ = requests.send(Envelope { id: *id, request });
            if pace {
                thread::sleep(thufur_config::keys::TYPING_PACE);
            }
        }
    }
}

fn answered(answer: QueryAnswer) -> Map<String, Value> {
    fields(match answer {
        QueryAnswer::Windows(windows) => json!({"windows": windows}),
        QueryAnswer::Applications(applications) => json!({"applications": applications}),
        QueryAnswer::Captured(head) => json!({"head": head}),
    })
}

/// A capture's head, without which the window cannot be seen on its own.
fn captured(answer: QueryAnswer) -> Answer {
    match answer {
        QueryAnswer::Captured(Some(head)) => Ok(fields(json!({"head": head}))),
        _ => Err("Windows cannot capture this window now.".into()),
    }
}

fn clipboard_answer(clipboard: Clipboard) -> Map<String, Value> {
    fields(match clipboard {
        Clipboard::Text(text) => json!({"text": text}),
        Clipboard::Png(png) => {
            let (width, height) = thufur_vmm_protocol::png::size(&png).unwrap_or_default();
            json!({"png": thufur_mcp::base64::encode(&png), "width": width, "height": height})
        }
    })
}

/// A command for the guest's player: play, pause, toggle, stop, next,
/// previous or seek with microseconds.
fn media_command(text: &str) -> Result<thufur_guest::protocol::message::MediaCommand, String> {
    use thufur_guest::protocol::message::MediaCommand;
    Ok(match text.split_once(' ').unwrap_or((text, "")) {
        ("play", _) => MediaCommand::Play,
        ("pause", _) => MediaCommand::Pause,
        ("toggle", _) => MediaCommand::Toggle,
        ("stop", _) => MediaCommand::Stop,
        ("next", _) => MediaCommand::Next,
        ("previous", _) => MediaCommand::Previous,
        ("seek", at) => {
            MediaCommand::Seek(at.trim().parse().map_err(|_| "seek takes microseconds")?)
        }
        _ => return Err(format!("not a player command: {text}")),
    })
}

/// A program the monitor runs, with where and, in seconds, for how long.
struct Program {
    program: String,
    arguments: Vec<String>,
    directory: Option<String>,
    timeout: u64,
}

/// Seconds a program runs before it is ended, unless told otherwise.
const TIMEOUT: u64 = 300;

/// A program and its arguments: words, a JSON array of strings, or a JSON
/// object with `program`, `arguments`, `directory` and `timeout`.
fn program(text: &str) -> Result<Program, String> {
    let text = text.trim();
    let strings = |value: &Value| -> Result<Vec<String>, String> {
        value
            .as_array()
            .ok_or("arguments are an array of strings")?
            .iter()
            .map(|item| {
                item.as_str()
                    .map(Into::into)
                    .ok_or_else(|| "arguments are strings".into())
            })
            .collect()
    };
    if text.starts_with('{') {
        let object: Value =
            serde_json::from_str(text).map_err(|e| format!("not a program: {e}"))?;
        return Ok(Program {
            program: object["program"]
                .as_str()
                .ok_or("program is required")?
                .into(),
            arguments: match &object["arguments"] {
                Value::Null => Vec::new(),
                value => strings(value)?,
            },
            directory: object["directory"].as_str().map(Into::into),
            timeout: object["timeout"].as_u64().unwrap_or(TIMEOUT),
        });
    }
    let words = match text.starts_with('[') {
        true => strings(&serde_json::from_str(text).map_err(|e| format!("not a command: {e}"))?)?,
        false => text.split_whitespace().map(Into::into).collect(),
    };
    let (program, arguments) = words.split_first().ok_or("run takes a program")?;
    Ok(Program {
        program: program.clone(),
        arguments: arguments.to_vec(),
        directory: None,
        timeout: TIMEOUT,
    })
}

/// A notification-area click: the icon, `left`, `right` or `double`, and
/// where on which head its program shows what it opens.
fn tray_click(text: &str) -> Result<(u32, TrayClick, Position), String> {
    let wrong = || format!("not a tray click: {text}");
    let words: Vec<&str> = text.split_whitespace().collect();
    let [id, click, head, x, y] = words[..] else {
        return Err(wrong());
    };
    let click = match click {
        "left" => TrayClick::Left,
        "right" => TrayClick::Right,
        "double" => TrayClick::Double,
        _ => return Err(wrong()),
    };
    let number = |word: &str| word.parse().map_err(|_| wrong());
    Ok((
        number(id)?,
        click,
        Position {
            head: number(head)?,
            x: number(x)?,
            y: number(y)?,
        },
    ))
}

/// Two paths: a JSON array of two strings, or two words.
fn two_paths(text: &str) -> Result<(String, String), String> {
    let text = text.trim();
    let paths: Vec<String> = match text.starts_with('[') {
        true => serde_json::from_str(text).map_err(|e| format!("not two paths: {e}"))?,
        false => text.split_whitespace().map(Into::into).collect(),
    };
    match <[String; 2]>::try_from(paths) {
        Ok([from, to]) => Ok((from, to)),
        Err(_) => Err("takes a path to read and a path to write".into()),
    }
}

fn ran(ran: thufur_guest::Ran) -> Map<String, Value> {
    let exit = match ran.exit {
        thufur_guest::protocol::message::Exit::Code(code) => json!({"code": code}),
        thufur_guest::protocol::message::Exit::Signal(signal) => json!({"signal": signal}),
        thufur_guest::protocol::message::Exit::Failed(reason) => json!({"failed": reason}),
    };
    fields(json!({
        "exit": exit,
        "output": String::from_utf8_lossy(&ran.output),
        "errors": String::from_utf8_lossy(&ran.errors),
        "timed_out": ran.timed_out,
    }))
}

fn fields(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        _ => Map::new(),
    }
}

fn features(agent: &thufur_guest::Agent) -> Vec<u16> {
    agent.capabilities.iter().map(|c| c.feature.0).collect()
}

fn command(line: &str, send: &mut impl FnMut(Request)) -> Result<(), String> {
    let line = line.trim_start();
    let (verb, rest) = line.split_once(' ').unwrap_or((line.trim_end(), ""));
    match verb {
        "power" => send(Request::PowerButton),
        // A key held down between two requests, as a game's movement needs.
        "down" | "up" => {
            let usage = rest.trim();
            let usage = match usage.strip_prefix("0x") {
                Some(hex) => u8::from_str_radix(hex, 16),
                None => usage.parse(),
            }
            .map_err(|_| format!("not a key usage: {usage}"))?;
            send(Request::Key {
                usage,
                down: verb == "down",
            });
        }
        "key" => {
            let usages = rest.trim().split('+').map(|usage| {
                match usage.strip_prefix("0x") {
                    Some(hex) => u8::from_str_radix(hex, 16),
                    None => usage.parse(),
                }
                .map_err(|_| format!("not a key usage: {usage}"))
            });
            let usages = usages.collect::<Result<Vec<u8>, _>>()?;
            let (last, held) = usages.split_last().ok_or("key takes a usage")?;
            for &usage in held {
                send(Request::Key { usage, down: true });
            }
            tap(send, *last, false);
            for &usage in held.iter().rev() {
                send(Request::Key { usage, down: false });
            }
        }
        "type" => {
            let text = rest.replace("\\n", "\n");
            for character in text.chars() {
                let (usage, shift) = thufur_config::keys::character(character)
                    .ok_or_else(|| format!("cannot type {character:?}"))?;
                tap(send, usage, shift);
            }
        }
        "battery" => send(Request::Battery(
            parse_battery(rest.trim()).ok_or_else(|| format!("not a battery status: {rest}"))?,
        )),
        "pause" => send(Request::Pause),
        "resume" => send(Request::Resume),
        "cable" => send(Request::NetworkCable(match rest.trim() {
            "in" => true,
            "out" => false,
            _ => return Err("cable takes in or out".into()),
        })),
        "save" if rest.trim().is_empty() => return Err("save takes a path".into()),
        "save" => send(Request::Save(PathBuf::from(rest.trim()))),
        "snapshot" => match rest.trim().split_once(' ') {
            Some((name, path)) => send(Request::Snapshot {
                name: name.into(),
                state: PathBuf::from(path.trim()),
            }),
            None => return Err("snapshot takes a name and a path".into()),
        },
        "snapshot-disks" => match rest.trim().split_once(' ') {
            Some((name, copies)) => send(Request::SnapshotDisks {
                name: name.into(),
                copies: serde_json::from_str(copies)
                    .map_err(|e| format!("not the files to copy: {e}"))?,
            }),
            None => return Err("snapshot-disks takes a name and the files to copy".into()),
        },
        "screenshot" => send(Request::Screenshot {
            path: PathBuf::from(rest.trim()),
            head: 0,
        }),
        // A head by number, for the heads that show one guest window.
        "screenshot-head" => {
            let (head, path) = rest
                .trim()
                .split_once(' ')
                .ok_or("screenshot-head needs a head and a path")?;
            send(Request::Screenshot {
                path: PathBuf::from(path),
                head: head.parse().map_err(|_| "a head is a number")?,
            })
        }
        "optical" => send(Request::Optical(
            Some(rest.trim())
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
        )),
        "floppy" => send(Request::Floppy(
            Some(rest.trim())
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
        )),
        "viewport" => {
            let rest = rest.trim();
            let (size, hz) = rest.split_once('@').unwrap_or((rest, "60"));
            let parsed = size.split_once('x').and_then(|(width, height)| {
                Some((
                    width.parse().ok()?,
                    height.parse().ok()?,
                    hz.parse::<f64>().ok()?,
                ))
            });
            let (width, height, hz) = parsed.ok_or_else(|| format!("not a viewport: {rest}"))?;
            send(Request::Viewport {
                head: 0,
                width,
                height,
                refresh_mhz: (hz * 1000.0).round() as u32,
            });
        }
        // As the app does in seamless mode while every window is captured.
        "desktop" => match rest.trim() {
            "paced" => send(Request::DesktopPaced(true)),
            "shown" => send(Request::DesktopPaced(false)),
            other => return Err(format!("desktop takes paced or shown, not {other}")),
        },
        "pointer" => {
            let mut values = rest.split_whitespace().map(str::parse::<u16>);
            let mut next = || values.next().transpose().ok().flatten();
            let (x, y) = next()
                .zip(next())
                .filter(|&(x, y)| x <= 32767 && y <= 32767)
                .ok_or_else(|| format!("not a pointer position: {rest}"))?;
            let buttons = next().unwrap_or(0).min(7) as u8;
            send(Request::Pointer { x, y, buttons });
        }
        "motion" => {
            let mut values = rest.split_whitespace().map(str::parse::<i32>);
            let mut next = || values.next().transpose().ok().flatten();
            let (dx, dy) = next()
                .zip(next())
                .ok_or_else(|| format!("not a motion: {rest}"))?;
            let buttons = next().unwrap_or(0).clamp(0, 7) as u8;
            send(Request::Motion { dx, dy, buttons });
        }
        "scroll" => {
            let mut values = rest.split_whitespace().map(str::parse::<i8>);
            let mut next = || values.next().transpose().ok().flatten();
            let (vertical, horizontal) = next()
                .zip(next())
                .ok_or_else(|| format!("not wheel detents: {rest}"))?;
            send(Request::Scroll {
                vertical,
                horizontal,
            });
        }
        // Megabytes the host would like back, of which the guest returns
        // what it can, or `auto` for as much as the host is short.
        "reclaim" => send(Request::Reclaim(match rest.trim() {
            "auto" => None,
            megabytes => Some(
                megabytes
                    .parse::<u64>()
                    .map_err(|_| "reclaim takes megabytes or auto")?
                    << 20,
            ),
        })),
        "reset" => send(Request::Reset),
        "quit" => send(Request::Quit),
        "" => {}
        _ => return Err(format!("unknown command {verb}")),
    }
    Ok(())
}

/// The text of `clipboard TEXT`: the rest of the line, or a JSON string
/// for text with line breaks.
fn clipboard(text: &str) -> Result<String, String> {
    match text.starts_with('"') {
        true => serde_json::from_str(text).map_err(|e| format!("clipboard text: {e}")),
        false => Ok(text.to_string()),
    }
}

/// Presses and releases a key, with left shift held if `shift`; the reader
/// paces key changes so the guest sees each one.
fn tap(send: &mut impl FnMut(Request), usage: u8, shift: bool) {
    const SHIFT: u8 = 0xe1;
    let mut key = |usage, down| send(Request::Key { usage, down });
    if shift {
        key(SHIFT, true);
    }
    key(usage, true);
    key(usage, false);
    if shift {
        key(SHIFT, false);
    }
}

/// A battery status: `none`, or a percentage with `:ac`, `:charging` or
/// `:critical` unless it runs on battery.
fn parse_battery(text: &str) -> Option<Battery> {
    if text == "none" {
        return Some(Battery {
            online: true,
            ..Battery::default()
        });
    }
    let (percent, power) = text.split_once(':').unwrap_or((text, ""));
    let percent = percent.parse().ok().filter(|&percent| percent <= 100)?;
    let (online, charging, critical) = match power {
        "" => (false, false, false),
        "ac" => (true, false, false),
        "charging" => (true, true, false),
        "critical" => (false, false, true),
        _ => return None,
    };
    Some(Battery {
        present: true,
        online,
        charging,
        critical,
        percent,
    })
}
