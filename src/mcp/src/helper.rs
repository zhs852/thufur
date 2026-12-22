//! What the helper does on every host: answer the handshake and the tool
//! list itself, and relay the first tool call and all after it to the app.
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
use thufur_mcp::access::Access;
use thufur_platform::LocalStream;

/// How long the app has to open its socket after the helper opens it.
pub const LAUNCH: Duration = Duration::from_secs(15);

const OFF: &str = "External agents are turned off in Thufur's settings.";

/// Serves the client, reaching the app as `access` allows and opening it
/// with `open_app` for Always.
pub fn main(access: fn() -> Access, open_app: fn() -> Result<(), String>) -> ExitCode {
    if access() == Access::Never {
        return refuse(OFF);
    }
    let Some(socket) = thufur_mcp::socket::agents() else {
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
    let instructions = thufur_mcp::app_instructions();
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
                        Err(reason) => json!({"result": thufur_mcp::result(Err(reason))}),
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

/// The answer to a request other than a tool call, which needs no app.
fn answer(method: &str, instructions: &str) -> Value {
    match method {
        "initialize" => json!({"result": thufur_mcp::handshake(instructions)}),
        "ping" => json!({"result": {}}),
        "tools/list" => json!({"result": {"tools": thufur_mcp::app_tools()}}),
        method => json!({"error": {"code": -32601, "message": format!("unknown method {method}")}}),
    }
}

/// Reaches the app's server as the setting allows, opening the app for Always.
fn connect(
    socket: &Path,
    access: Access,
    open_app: fn() -> Result<(), String>,
) -> Result<LocalStream, String> {
    if access == Access::Never {
        return Err(OFF.into());
    }
    match thufur_mcp::socket::connect(socket) {
        Ok(stream) => Ok(stream),
        Err(_) if access == Access::WhileOpen => Err("Thufur isn't open.".into()),
        Err(_) => (open_app().and_then(|()| wait(socket)))
            .map_err(|error| format!("Thufur didn't open: {error}")),
    }
}

/// Relays the client to the app until either side ends, after replaying the
/// handshake the client made before the app was reached, so the app knows
/// the client, and the call that reached it.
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
    // The app ends the connection when the client's input ends or the user
    // disconnects the client.
    match forward(&mut answers, &mut output) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("thufur-mcp: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Passes each answer on as it arrives. Not io::copy: on Linux it holds an
/// answer that came in with the handshake's in the reader's buffer until the
/// app sends more, which a client waiting for that answer never makes it do.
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

/// Answers every request with `reason` until the client's input ends, so
/// the client shows it.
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
        match thufur_mcp::socket::connect(socket) {
            Ok(stream) => return Ok(stream),
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
            Err(error) => return Err(format!("it served no agents in time ({error})")),
        }
    }
}
