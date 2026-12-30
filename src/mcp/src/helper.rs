use crate::access::Access;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Write},
    net::Shutdown,
    path::Path,
    process::ExitCode,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use thufur_platform::LocalStream;

pub const LAUNCH: Duration = Duration::from_secs(15);

const OFF: &str = "External agents are turned off in Thufur's settings.";

pub fn main(access: fn() -> Access, open_app: fn() -> Result<(), String>) -> ExitCode {
    if access() == Access::Never {
        return refuse(OFF);
    }
    let Some(socket) = crate::socket::agents() else {
        return refuse("Thufur's agent socket has no home folder.");
    };
    let (sender, requests) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let instructions = crate::app_instructions();
    let mut output = io::stdout().lock();
    let mut handshake = None;
    while let Ok(line) = requests.recv() {
        let mut reply = match serde_json::from_str::<Value>(&line) {
            Ok(message) => {
                // Notifications, which carry no identity, need no answer.
                let Some(id) = message.get("id").cloned() else {
                    continue;
                };
                let method = message["method"].as_str().unwrap_or("");
                let mut reply = match method {
                    "tools/call" => match connect(&socket, access(), open_app) {
                        Ok(stream) => return relay(stream, handshake, line, requests, output),
                        Err(reason) => json!({"result": crate::result(Err(reason))}),
                    },
                    _ => answer(method, &instructions),
                };
                if method == "initialize" {
                    handshake = Some(line.clone());
                }
                reply["id"] = id;
                reply
            }
            Err(_) if line.trim().is_empty() => continue,
            Err(error) => {
                json!({"id": null, "error": {"code": -32700, "message": error.to_string()}})
            }
        };
        reply["jsonrpc"] = json!("2.0");
        if writeln!(output, "{reply}").is_err() {
            break;
        }
    }
    ExitCode::SUCCESS
}

fn answer(method: &str, instructions: &str) -> Value {
    match method {
        "initialize" => json!({"result": crate::handshake(instructions)}),
        "ping" => json!({"result": {}}),
        "tools/list" => json!({"result": {"tools": crate::app_tools()}}),
        method => json!({"error": {"code": -32601, "message": format!("unknown method {method}")}}),
    }
}

fn connect(
    socket: &Path,
    access: Access,
    open_app: fn() -> Result<(), String>,
) -> Result<LocalStream, String> {
    if access == Access::Never {
        return Err(OFF.into());
    }
    match crate::socket::connect(socket) {
        Ok(stream) => Ok(stream),
        Err(_) if access == Access::WhileOpen => Err("Thufur isn't open.".into()),
        Err(_) => (open_app().and_then(|()| wait(socket)))
            .map_err(|error| format!("Thufur didn't open: {error}")),
    }
}

/// Replays the initial handshake so the app learns the client identity, then relays.
fn relay(
    stream: LocalStream,
    handshake: Option<String>,
    call: String,
    requests: mpsc::Receiver<String>,
    mut output: io::StdoutLock,
) -> ExitCode {
    let Ok(mut writer) = stream.try_clone() else {
        return ExitCode::FAILURE;
    };
    let replayed = handshake.is_some();
    thread::spawn(move || {
        for line in handshake.into_iter().chain([call]).chain(requests) {
            if writeln!(writer, "{line}").is_err() {
                break;
            }
        }
        let _ = writer.shutdown(Shutdown::Write);
    });
    let mut answers = BufReader::new(&stream);
    // The client already has the handshake's answer.
    if replayed && answers.read_line(&mut String::new()).is_err() {
        return ExitCode::FAILURE;
    }
    match forward(&mut answers, &mut output) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("thufur-mcp: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Cannot use `io::copy`: on Linux it buffers an answer that arrived with the
/// handshake reply until the app sends more, deadlocking the client.
fn forward(answers: &mut impl BufRead, output: &mut impl Write) -> io::Result<()> {
    loop {
        let buffer = answers.fill_buf()?;
        if buffer.is_empty() {
            return Ok(());
        }
        output.write_all(buffer)?;
        output.flush()?;
        let length = buffer.len();
        answers.consume(length);
    }
}

/// Stays alive to reply to each request with `reason` so the client surfaces it.
fn refuse(reason: &str) -> ExitCode {
    eprintln!("thufur-mcp: {reason}");
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(id) = request.get("id") {
            let error = json!({"code": -32000, "message": reason});
            println!("{}", json!({"jsonrpc": "2.0", "id": id, "error": error}));
        }
    }
    ExitCode::FAILURE
}

fn wait(socket: &Path) -> Result<LocalStream, String> {
    let deadline = Instant::now() + LAUNCH;
    loop {
        match crate::socket::connect(socket) {
            Ok(stream) => return Ok(stream),
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
            Err(error) => return Err(format!("it served no agents in time ({error})")),
        }
    }
}
