use crate::batch::STEPS;
use serde_json::{Value, json};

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

const GUIDANCE: &str = "Each machine tool takes a NAME.thufur directory as its path. Keep the \
    same connection open for the whole task, including final checks. Reconnecting clears \
    pointer coordinates. Input may return before the guest responds. Use batch to wait for \
    the display to change or settle, then check a screenshot before retrying or answering a \
    prompt. With Thufur Tools, prefer windows, applications, launch and window_control over \
    clicking. If windows returns null, use a full-screen screenshot and keyboard or pointer \
    input. For text a US keyboard cannot type, use write_clipboard and paste. run_program, \
    write_file and read_file work only if Integration settings allow commands. power requests \
    shutdown. stop forces the machine off and loses unsaved work.";

pub fn instructions(own: &str) -> String {
    format!("{own} {GUIDANCE}")
}

pub fn path() -> Value {
    json!({"type": "string"})
}

pub fn show() -> Value {
    json!({"type": "boolean", "description": "Open the machine's window in the app, only when \
        the user wants to watch; otherwise it runs in the background and the app notifies the \
        user."})
}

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
            "Returns the display as a PNG and its size, up to 1568 pixels on the longer side \
             and about 1.15 megapixels. For pointer input, take a full-screen screenshot after \
             connecting, restarting or resizing. Neither region nor window changes pointer \
             coordinates.",
            json!({"path": path,
                "scale": {"type": "number", "minimum": 0.25, "maximum": 1, "description":
                    "For quick checks, 0.5 halves each side. Pointer positions use the scaled \
                    full-screen pixels."},
                "region": {"type": "array", "items": {"type": "number"}, "minItems": 4,
                    "maxItems": 4, "description": "Left, top, right and bottom in the last \
                    full-screen screenshot's pixels by default. The close-up can show detail \
                    at the display's own resolution."},
                "relative": {"type": "boolean", "description":
                    "With region, use display fractions (0 to 1). No prior screenshot needed."},
                "window": {"type": "integer", "minimum": 0, "description":
                    "A window's id from windows. Omit scale, region and relative."}}),
            &["path"],
            ReadOnly,
        ),
        tool(
            "windows",
            "List Windows",
            "Lists the guest's open windows through Thufur Tools, front-most first, with id, \
             head, frame in that head's pixels, title and focus. May return null at sign-in \
             or a system prompt.",
            json!({"path": path}),
            &["path"],
            ReadOnly,
        ),
        tool(
            "window_control",
            "Control Window",
            "Activates, minimizes, closes or moves and resizes (frame) a guest window through \
             Thufur Tools. Windows of elevated programs may ignore it, so check with windows.",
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
             as USB keyboard usages such as 0x2d. Check the screen before answering a prompt.",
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
            "Runs steps in order and returns their results. Each step names its tool and gives \
             its arguments except path. The first error stops the batch. Earlier actions still \
             take effect, but results including screenshots are discarded and any changed pointer \
             coordinates are cleared. A wait pauses for the given seconds. With until, it waits \
             up to that long for the display to change or stay still for a second, ignoring a \
             blinking cursor. It reports the outcome and continues even on timeout.",
            json!({"path": path, "steps": {"type": "array", "items": {"type": "object",
                "properties": {
                    "tool": {"type": "string", "enum": STEPS.iter().chain(&["wait"]).collect::<Vec<_>>()},
                    "seconds": {"type": "number", "minimum": 0, "maximum": 300,
                        "description": "Required for wait, even with until."},
                    "until": {"type": "string", "enum": ["change", "still"]}},
                "required": ["tool"]}}}),
            &["path", "steps"],
            Action,
        ),
        tool(
            "click",
            "Click",
            "Clicks at a pixel in this connection's last full-screen screenshot.",
            json!({"path": path, "x": number, "y": number, "button": button}),
            &["path", "x", "y"],
            Action,
        ),
        tool(
            "drag",
            "Drag",
            "Presses a button at one pixel in this connection's last full-screen screenshot, \
             moves to another and releases it there.",
            json!({"path": path, "x": number, "y": number, "to_x": number, "to_y": number,
                "button": button}),
            &["path", "x", "y", "to_x", "to_y"],
            Action,
        ),
        tool(
            "scroll",
            "Scroll",
            "Turns the scroll wheel at a pixel in this connection's last full-screen screenshot.",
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
