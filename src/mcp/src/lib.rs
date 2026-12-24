//! The Model Context Protocol as both front ends serve it: one JSON-RPC
//! message per line over a stream, the tools that drive a running machine,
//! and their screenshots. `thufur mcp` serves it on standard input and output;
//! the app serves its machines on a local socket that `thufur mcp` forwards
//! to and the app's `thufur-mcp` helper relays to.
pub mod access;
mod app;
pub mod base64;
mod batch;
mod catalog;
#[cfg(target_os = "linux")]
pub mod freedesktop;
pub mod helper;
mod input;
#[cfg(windows)]
pub mod package;
mod picture;
#[cfg_attr(windows, path = "socket/windows.rs")]
pub mod socket;
#[cfg(windows)]
pub mod windows;

pub use app::{app_instructions, app_tools};
pub use batch::batch;
pub use catalog::{Kind, instructions, machine_tools, path, show, tool};
pub use input::{gesture, scroll, usages, window_control};
pub use picture::{Picture, screenshot, window_picture};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};

pub const PROTOCOL: &str = "2025-06-18";

pub trait Tools {
    /// Receives the client's implementation information from the MCP handshake.
    fn initialize(&mut self, client_info: &Value);
    /// The tools' descriptions, as tools/list returns them.
    fn tools(&mut self) -> Vec<Value>;
    fn call(&mut self, name: &str, arguments: &Value) -> Result<Vec<Value>, String>;
    /// What the display of the machine at bundle `path` shows now.
    fn display(&mut self, path: &str) -> Result<Picture, String>;
}

/// Serves `tools` until `input` ends.
pub fn serve(
    input: impl BufRead,
    mut output: impl Write,
    tools: &mut impl Tools,
    instructions: &str,
) -> io::Result<()> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(error) => {
                let error = json!({"code": -32700, "message": error.to_string()});
                writeln!(
                    output,
                    "{}",
                    json!({"jsonrpc": "2.0", "id": null, "error": error})
                )?;
                output.flush()?;
                continue;
            }
        };
        // Notifications, which carry no identity, need no answer.
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let reply = match answer(&message, tools, instructions) {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, text)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}})
            }
        };
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    Ok(())
}

fn answer(
    message: &Value,
    tools: &mut impl Tools,
    instructions: &str,
) -> Result<Value, (i32, String)> {
    match message["method"].as_str().unwrap_or("") {
        "initialize" => {
            tools.initialize(&message["params"]["clientInfo"]);
            Ok(handshake(instructions))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools.tools()})),
        "tools/call" => {
            let parameters = &message["params"];
            let name = parameters["name"].as_str().unwrap_or("");
            Ok(result(tools.call(name, &parameters["arguments"])))
        }
        method => Err((-32601, format!("unknown method {method}"))),
    }
}

/// The initialize result.
pub fn handshake(instructions: &str) -> Value {
    json!({
        "protocolVersion": PROTOCOL,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "thufur", "version": env!("CARGO_PKG_VERSION")},
        "instructions": instructions,
    })
}

/// A tools/call result.
pub fn result(outcome: Result<Vec<Value>, String>) -> Value {
    match outcome {
        Ok(content) => json!({"content": content, "isError": false}),
        Err(error) => json!({"content": [{"type": "text", "text": error}], "isError": true}),
    }
}

pub fn text(text: impl Into<String>) -> Vec<Value> {
    vec![json!({"type": "text", "text": text.into()})]
}

/// The answer of a tool that only acted.
pub fn done() -> Vec<Value> {
    text("Done.")
}

/// The most bytes a file tool carries in one answer or request.
pub const MAX_FILE: usize = 16 << 20;

/// The display size a tool's arguments ask for, within what a guest's
/// display drivers take.
pub fn display_size(arguments: &Value) -> Result<(u32, u32), String> {
    let side = |key: &str, least: u64| {
        arguments[key]
            .as_u64()
            .filter(|side| (least..=8192).contains(side))
            .map(|side| side as u32)
            .ok_or_else(|| format!("{key} must be a whole number from {least} to 8192"))
    };
    Ok((side("width", 640)?, side("height", 480)?))
}

/// Seconds a program runs before it is ended, from a tool's arguments.
pub fn timeout(arguments: &Value) -> u64 {
    arguments["timeout"].as_u64().unwrap_or(300).clamp(1, 3600)
}

pub fn ran(exit: Value, output: &[u8], errors: &[u8], timed_out: bool) -> Vec<Value> {
    let answer = json!({
        "exit": exit,
        "output": String::from_utf8_lossy(output),
        "errors": String::from_utf8_lossy(errors),
        "timed_out": timed_out,
    });
    text(serde_json::to_string_pretty(&answer).unwrap_or_default())
}

/// The bytes `write_file` writes: its `text`, or its `base64`.
pub fn file_content(arguments: &Value) -> Result<Vec<u8>, String> {
    let bytes = match (arguments["text"].as_str(), arguments["base64"].as_str()) {
        (Some(text), None) => text.as_bytes().to_vec(),
        (None, Some(encoded)) => base64::decode(encoded)?,
        _ => return Err("give the file as text or as base64".into()),
    };
    match bytes.len() <= MAX_FILE {
        true => Ok(bytes),
        false => Err("the file is larger than 16 MiB".into()),
    }
}

/// A file's bytes as `read_file`'s answer: text when it is UTF-8.
pub fn file_answer(bytes: Vec<u8>) -> Vec<Value> {
    match String::from_utf8(bytes) {
        Ok(content) => text(content),
        Err(error) => {
            let answer = json!({"base64": base64::encode(error.as_bytes())});
            text(answer.to_string())
        }
    }
}

pub fn encoded_image(data: String, width: u32, height: u32) -> Vec<Value> {
    vec![
        json!({"type": "image", "data": data, "mimeType": "image/png"}),
        json!({"type": "text", "text": format!("{width}×{height} pixels")}),
    ]
}
