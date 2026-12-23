//! The machine tools' descriptions, which both front ends list.
use crate::batch::STEPS;
use serde_json::{Value, json};

/// What a tool does to its machine, which its annotations tell the client.
#[derive(Clone, Copy)]
pub enum Kind {
    /// Only looks, so a client may run it without asking.
    ReadOnly,
    /// Changes the guest or the machine in a way the user can undo.
    Action,
    /// Can lose the user's work: forces a machine off, replaces a file or
    /// runs a program.
    Destructive,
}

/// A tool's description, with a title for people and the hints the MCP
/// specification defines. Every tool stays on the host and its machines.
pub fn tool(
    name: &str,
    title: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    kind: Kind,
) -> Value {
    let read_only = matches!(kind, Kind::ReadOnly);
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": {"type": "object", "properties": properties, "required": required},
        "annotations": {
            "readOnlyHint": read_only,
            "destructiveHint": matches!(kind, Kind::Destructive),
            "idempotentHint": read_only,
            "openWorldHint": false,
        },
    })
}

/// How to use the machine tools, which each front end's instructions end
/// with.
const GUIDANCE: &str = "Every machine tool takes the machine's bundle path, a NAME.thufur \
    directory. Take a screenshot after each action to see its result, or use batch to run several \
    actions, waits and a screenshot in one call, waiting for the display to change or settle \
    rather than for a guessed time; click, drag and scroll take positions in the last \
    screenshot's pixels. With Thufur Tools in the guest, prefer windows, applications, launch and \
    window_control over clicking, and write_clipboard and a paste over type_text for text a US \
    keyboard cannot type. run_program, write_file and read_file work only where the machine's \
    Integration settings allow commands. power asks the guest to shut down; stop forces the \
    machine off and loses unsaved work.";

pub fn instructions(own: &str) -> String {
    format!("{own} {GUIDANCE}")
}

pub fn path() -> Value {
    json!({"type": "string"})
}

/// The `run` option that opens an app machine's window.
pub fn show() -> Value {
    json!({"type": "boolean", "description": "Open the machine's window in the app, only when \
        the user wants to watch; otherwise it runs in the background and the app notifies the \
        user."})
}

/// The tools that drive a running machine, which both front ends offer.
pub fn machine_tools() -> Vec<Value> {
    use Kind::*;
    let path = path();
    let number = json!({"type": "number"});
    let button = json!({"type": "string", "enum": ["left", "right", "middle"]});
    vec![
        tool(
            "power",
            "Shut Down",
            "Asks the guest to shut down, through Thufur Tools where they run and else with the \
             power button. Returns once asked; list shows when the machine has stopped.",
            json!({"path": path}),
            &["path"],
            Action,
        ),
        tool(
            "resize_display",
            "Resize Display",
            "Sets the guest's display size in pixels through Thufur's display driver or VMware \
             Tools. A guest with neither keeps its size, which the next screenshot shows.",
            json!({"path": path, "width": {"type": "integer", "minimum": 640, "maximum": 8192},
                "height": {"type": "integer", "minimum": 480, "maximum": 8192}}),
            &["path", "width", "height"],
            Action,
        ),
        tool(
            "stop",
            "Stop Machine",
            "Forces a running machine off at once, like pulling its plug; use power for a clean \
             shutdown.",
            json!({"path": path}),
            &["path"],
            Destructive,
        ),
        tool(
            "snapshot",
            "Take Snapshot",
            "Takes a named snapshot of a machine's disks, firmware and hardware settings, running \
             or stopped. It leaves out the guest's memory: save work in the guest first. \
             Returns the snapshot's ID.",
            json!({"path": path, "name": {"type": "string"}}),
            &["path", "name"],
            Action,
        ),
        tool(
            "snapshots",
            "List Snapshots",
            "Lists a machine's snapshots, the newest first: the ID, the time and the name of \
             each.",
            json!({"path": path}),
            &["path"],
            ReadOnly,
        ),
        tool(
            "restore_snapshot",
            "Restore Snapshot",
            "Returns a stopped machine to a snapshot. What changed since is lost.",
            json!({"path": path,
                "snapshot": {"type": "string", "description": "A snapshot's ID or name."}}),
            &["path", "snapshot"],
            Destructive,
        ),
        tool(
            "screenshot",
            "Take Screenshot",
            "Returns the machine's display as a PNG image, scaled down to at most 1568 pixels on \
             its longer side and about 1.15 megapixels, and its size, which click, drag and \
             scroll then take positions in. region shows a part closer up, at up to the \
             display's own pixels, and window one guest window alone through Thufur Tools; \
             neither changes the size positions are given in.",
            json!({"path": path,
                "scale": {"type": "number", "minimum": 0.25, "maximum": 1, "description":
                    "A smaller picture, for a look at progress: 0.5 costs a quarter of the \
                    tokens. Positions then follow its pixels."},
                "region": {"type": "array", "items": {"type": "number"}, "minItems": 4,
                    "maxItems": 4, "description": "Left, top, right and bottom in the last \
                    screenshot's pixels."},
                "window": {"type": "integer", "description": "A window's id from windows."}}),
            &["path"],
            ReadOnly,
        ),
        tool(
            "windows",
            "List Windows",
            "Lists the guest's open windows through Thufur Tools, front-most first: each one's \
             id, head, frame in that head's pixels, title and focus.",
            json!({"path": path}),
            &["path"],
            ReadOnly,
        ),
        tool(
            "window_control",
            "Control Window",
            "Activates, minimizes, closes or moves and resizes (frame) a guest window through \
             Thufur Tools. Windows of elevated programs ignore it, so check with windows.",
            json!({"path": path, "window": {"type": "integer"},
                "action": {"type": "string", "enum": ["activate", "minimize", "close", "frame"]},
                "x": number, "y": number, "width": number, "height": number}),
            &["path", "window", "action"],
            Action,
        ),
        tool(
            "applications",
            "List Applications",
            "Lists the applications the guest can open through Thufur Tools, each with the id \
             launch takes.",
            json!({"path": path}),
            &["path"],
            ReadOnly,
        ),
        tool(
            "launch",
            "Launch Application",
            "Opens an application by its id from the last applications list.",
            json!({"path": path, "application": {"type": "integer"}}),
            &["path", "application"],
            Action,
        ),
        tool(
            "type_text",
            "Type Text",
            "Types text as keys on a US keyboard layout; a newline presses Enter. Use \
             write_clipboard for other text.",
            json!({"path": path, "text": {"type": "string"}}),
            &["path", "text"],
            Action,
        ),
        tool(
            "press_keys",
            "Press Keys",
            "Presses keys held together, joined by +, such as ctrl+c, win+r, alt+f4, \
             shift+tab, enter or f5. Keys are named ctrl, shift, alt, win, enter, escape, \
             backspace, tab, space, delete, insert, home, end, page_up, page_down, up, down, \
             left, right, caps_lock, print_screen, menu, f1 to f12, a to z and 0 to 9, or given \
             as USB keyboard usages such as 0x2d.",
            json!({"path": path, "keys": {"type": "string"}}),
            &["path", "keys"],
            Action,
        ),
        tool(
            "write_clipboard",
            "Write Clipboard",
            "Puts text in any language on the guest's clipboard through Thufur Tools, ready to \
             paste with press_keys 0xe0+0x19. The host's clipboard is untouched.",
            json!({"path": path, "text": {"type": "string"}}),
            &["path", "text"],
            Action,
        ),
        tool(
            "read_clipboard",
            "Read Clipboard",
            "Returns the guest's clipboard through Thufur Tools, as text or else a PNG image up \
             to 16 MiB.",
            json!({"path": path}),
            &["path"],
            ReadOnly,
        ),
        tool(
            "run_program",
            "Run Program",
            "Runs a program in the guest as the signed-in user, with no input, through Thufur \
             Tools. Returns its exit, output and errors (up to 16 MiB each) and whether it hit \
             its timeout, which ends it.",
            json!({
                "path": path,
                "program": {"type": "string", "description": "A path, or a name the guest's PATH finds."},
                "arguments": {"type": "array", "items": {"type": "string"}},
                "directory": {"type": "string", "description": "Where it runs; the user's home by default."},
                "timeout": {"type": "number", "description": "Seconds before it is ended; 300 by default, at most 3600."},
            }),
            &["path", "program"],
            Destructive,
        ),
        tool(
            "write_file",
            "Write File",
            "Writes a guest file as the signed-in user through Thufur Tools, from text or \
             base64 up to 16 MiB, making missing folders and replacing any file there once \
             whole. A relative guest_path is in the user's home.",
            json!({
                "path": path,
                "guest_path": {"type": "string"},
                "text": {"type": "string"},
                "base64": {"type": "string"},
            }),
            &["path", "guest_path"],
            Destructive,
        ),
        tool(
            "read_file",
            "Read File",
            "Returns a guest file of up to 16 MiB through Thufur Tools, as text when it is UTF-8 \
             and base64 otherwise. A relative guest_path is in the user's home.",
            json!({"path": path, "guest_path": {"type": "string"}}),
            &["path", "guest_path"],
            ReadOnly,
        ),
        tool(
            "batch",
            "Run Steps",
            "Runs steps on a machine in order in one call, stopping at the first that fails, and \
             returns what they return, such as screenshots. Each step names its tool, one of \
             click, drag, scroll, type_text, press_keys, write_clipboard, window_control, \
             launch, screenshot and windows, with that tool's arguments except path, or is a \
             wait. A wait pauses for its seconds, or with until waits up to them for the display \
             to change, as when a window opens, or to stay still for a second, as when loading \
             ends; a blinking cursor counts as neither. It says how the wait ended and never \
             fails for it, so a screenshot after it shows the outcome.",
            json!({"path": path, "steps": {"type": "array", "items": {"type": "object",
                "properties": {
                    "tool": {"type": "string", "enum": STEPS.iter().chain(&["wait"]).collect::<Vec<_>>()},
                    "seconds": {"type": "number", "minimum": 0, "maximum": 300,
                        "description": "How long a wait lasts at most."},
                    "until": {"type": "string", "enum": ["change", "still"]}},
                "required": ["tool"]}}}),
            &["path", "steps"],
            Action,
        ),
        tool(
            "click",
            "Click",
            "Clicks at a position in the last screenshot's pixels.",
            json!({"path": path, "x": number, "y": number, "button": button}),
            &["path", "x", "y"],
            Action,
        ),
        tool(
            "drag",
            "Drag",
            "Presses a button at one position in the last screenshot's pixels, moves to another \
             and releases it there.",
            json!({"path": path, "x": number, "y": number, "to_x": number, "to_y": number,
                "button": button}),
            &["path", "x", "y", "to_x", "to_y"],
            Action,
        ),
        tool(
            "scroll",
            "Scroll",
            "Turns the scroll wheel with the pointer at a position in the last screenshot's \
             pixels.",
            json!({"path": path, "x": number, "y": number,
                "direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                "amount": {"type": "integer", "minimum": 1, "maximum": 20,
                    "description": "Wheel detents; 3 by default."}}),
            &["path", "x", "y", "direction"],
            Action,
        ),
    ]
}

#[cfg(test)]
mod tests {
    /// Every machine tool has a title, only the ones that look are read-only,
    /// and none reaches beyond the host.
    #[test]
    fn machine_tools_carry_their_hints() {
        let looking = [
            "snapshots",
            "screenshot",
            "windows",
            "applications",
            "read_clipboard",
            "read_file",
        ];
        for tool in super::machine_tools() {
            let name = tool["name"].as_str().unwrap();
            let hints = &tool["annotations"];
            assert!(tool["title"].is_string(), "{name}");
            assert_eq!(hints["readOnlyHint"], looking.contains(&name), "{name}");
            assert_eq!(hints["openWorldHint"], false, "{name}");
        }
    }
}
