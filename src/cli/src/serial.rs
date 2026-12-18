//! Where `thufur run --serial` connects the machine's serial port: this
//! terminal or the client of a Unix socket.
use crate::monitor::Monitor;
#[cfg(windows)]
use crate::windows::character_mode;
#[cfg(windows)]
pub use crate::windows::restore;
#[cfg(unix)]
use rustix::termios::{
    InputModes, LocalModes, OptionalActions, SpecialCodeIndex, Termios, tcgetattr, tcsetattr,
};
use std::{io, path::PathBuf, sync::Arc, thread};
use thufur_vmm::host::serial::Port;

/// The terminal's settings to put back when the run ends.
#[cfg(unix)]
static TERMINAL: std::sync::Mutex<Option<Termios>> = std::sync::Mutex::new(None);

/// The port, and the socket it listens at, which goes with the run.
pub struct Serial {
    pub port: Arc<Port>,
    _socket: Option<thufur_platform::SocketFile>,
}

impl Drop for Serial {
    fn drop(&mut self) {
        restore();
    }
}

/// Connects a port at `stdio` or `unix:PATH`; the monitor may hold
/// standard input already.
pub fn open(at: &str, monitor: &Option<Monitor>) -> Result<Serial, String> {
    if at == "stdio" {
        if matches!(monitor, Some(Monitor::Stdio)) {
            return Err(
                "the monitor has standard input; connect the serial port at unix:PATH".into(),
            );
        }
        let serial = Serial {
            port: Port::new(Box::new(io::stdout())),
            _socket: None,
        };
        character_mode();
        serial.port.listen(io::stdin()).map_err(|e| e.to_string())?;
        return Ok(serial);
    }
    let path = at
        .strip_prefix("unix:")
        .map(PathBuf::from)
        .ok_or_else(|| format!("not a serial port: {at}; use stdio or unix:PATH"))?;
    let listener =
        thufur_platform::listen(&path).map_err(|e| format!("serial {}: {e}", path.display()))?;
    // Until a client connects the guest's output has nowhere to go.
    let port = Port::new(Box::new(io::sink()));
    let serving = Arc::clone(&port);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let Ok(writer) = stream.try_clone() else {
                continue;
            };
            serving.connect(Box::new(writer));
            let _ = serving.listen(stream);
        }
    });
    Ok(Serial {
        port,
        _socket: Some(thufur_platform::SocketFile::bound(&path)),
    })
}

/// Hands the terminal's keys to the guest one at a time and unechoed, as a
/// serial console expects; interrupts still reach this process, so Ctrl-C
/// quits the machine.
#[cfg(unix)]
fn character_mode() {
    let input = io::stdin();
    let Ok(settings) = tcgetattr(&input) else {
        return;
    };
    let mut raw = settings.clone();
    raw.local_modes
        .remove(LocalModes::ICANON | LocalModes::ECHO);
    raw.input_modes.remove(InputModes::ICRNL | InputModes::IXON);
    raw.special_codes[SpecialCodeIndex::VMIN] = 1;
    raw.special_codes[SpecialCodeIndex::VTIME] = 0;
    // The signal thread must not restore the terminal halfway through the change.
    let mut saved = TERMINAL.lock().unwrap();
    *saved = Some(settings);
    let _ = tcsetattr(&input, OptionalActions::Now, &raw);
}

/// Gives the terminal back as it was found, with the colors the guest's
/// console set reset.
#[cfg(unix)]
pub fn restore() {
    use io::Write;
    if let Some(settings) = TERMINAL.lock().unwrap().take() {
        let mut terminal = io::stdout();
        let _ = terminal
            .write_all(b"\x1b[0m")
            .and_then(|()| terminal.flush());
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &settings);
    }
}
