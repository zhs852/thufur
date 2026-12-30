//! The app's tools and guidance, which its helper gives too, so a client's
//! handshake and tool list need no running app.
use crate::{Kind, instructions, machine_tools, path, show, tool};
use serde_json::{Value, json};

const INSTRUCTIONS: &str = "These are the machines in the Thufur app's library. run starts one \
    in the background, where the app notifies the user, unless show opens its window for the \
    user to watch. One agent at a time uses a running machine, from its first call on it until \
    the agent disconnects or the machine stops. Each connection is one agent, so keep one open \
    for the whole task rather than starting the server again for each step.";

pub fn app_instructions() -> String {
    instructions(INSTRUCTIONS)
}

pub fn app_tools() -> Vec<Value> {
    let mut tools = vec![
        tool(
            "list",
            "List Machines",
            "Lists the app's library machines by bundle path and state, with the Thufur Tools \
             connected in each and any other agent using it.",
            json!({}),
            &[],
            Kind::ReadOnly,
        ),
        tool(
            "run",
            "Run Machine",
            "Starts a library machine in the app, continuing its saved state if it has one.",
            json!({"path": path(), "show": show()}),
            &["path"],
            Kind::Action,
        ),
    ];
    tools.extend(machine_tools());
    tools.extend(usb_tools());
    tools
}

fn usb_tools() -> Vec<Value> {
    let device = json!({"type": "integer", "description": "A device's number from usb_devices."});
    vec![
        tool(
            "usb_devices",
            "List USB Devices",
            "Lists the USB devices the user gave the app with Use with Thufur in macOS's Virtual \
             Machine Accessories: each one's number, vendor and product IDs, name, speed and \
             holding machine. Only the user can give the app a device.",
            json!({}),
            &[],
            Kind::ReadOnly,
        ),
        tool(
            "usb_attach",
            "Attach USB Device",
            "Plugs a device from usb_devices into a running machine, as the console's USB \
             Devices menu does.",
            json!({"path": path(), "device": device}),
            &["path", "device"],
            Kind::Action,
        ),
        tool(
            "usb_detach",
            "Detach USB Device",
            "Unplugs a USB device from a running machine, as the console's USB Devices menu \
             does.",
            json!({"path": path(), "device": device}),
            &["path", "device"],
            Kind::Destructive,
        ),
    ]
}
