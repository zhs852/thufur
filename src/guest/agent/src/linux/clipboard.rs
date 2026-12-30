//! Uses Wayland `ext-data-control-v1` (KDE Plasma, wlroots). GNOME lacks a
//! data-control protocol, so there the agent announces no clipboard and VMware
//! Tools handles copy/paste instead.
use super::desktop::AGENT;
use crate::convert;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fd::{AsFd, OwnedFd},
    io::{Errno, read, write},
    pipe::{PipeFlags, pipe_with},
};
use std::{
    fs::File,
    io::Write,
    sync::{Mutex, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};
use thufur_guest_protocol::{
    MAX_CLIPBOARD,
    message::{Item, Offer, Outcome, Representation},
    transfer::Bytes,
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry::WlRegistry, wl_seat::WlSeat},
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};

/// A type the agent's own sources offer, by which it knows its selection.
const MARKER: &str = "application/x-thufur-host";
const FETCH: Duration = Duration::from_secs(10);
const READ: Duration = Duration::from_secs(5);

/// Each representation's media type, the guest's types it is read from in
/// order of preference, and those it is offered as.
const TYPES: [(&str, &[&str], &[&str]); 4] = [
    (
        convert::TEXT,
        &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"],
        &[
            "text/plain;charset=utf-8",
            "text/plain",
            "UTF8_STRING",
            "STRING",
            "TEXT",
        ],
    ),
    (convert::HTML, &["text/html"], &["text/html"]),
    (
        convert::RTF,
        &["text/rtf", "application/rtf"],
        &["text/rtf", "application/rtf"],
    ),
    (convert::PNG, &["image/png"], &["image/png"]),
];

pub(crate) enum Command {
    Announce,
    Take(Offer),
}

struct Thread {
    commands: Mutex<mpsc::Sender<Command>>,
    wake: OwnedFd,
    connection: Connection,
}

static THREAD: OnceLock<Thread> = OnceLock::new();

struct Selection {
    offer: ExtDataControlOfferV1,
    types: Vec<(&'static str, String)>,
}

static SELECTION: Mutex<Option<Selection>> = Mutex::new(None);

pub fn start() -> bool {
    let Ok(connection) = Connection::connect_to_env() else {
        return false;
    };
    let Ok((globals, mut queue)) = registry_queue_init::<Client>(&connection) else {
        return false;
    };
    let handle = queue.handle();
    let (Ok(seat), Ok(manager)) = (
        globals.bind::<WlSeat, _, _>(&handle, 1..=1, ()),
        globals.bind::<ExtDataControlManagerV1, _, _>(&handle, 1..=1, ()),
    ) else {
        return false;
    };
    let Ok((woken, wake)) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK) else {
        return false;
    };
    let device = manager.get_data_device(&seat, &handle, ());
    let (sender, commands) = mpsc::channel();
    let thread = Thread {
        commands: Mutex::new(sender),
        wake,
        connection: connection.clone(),
    };
    if THREAD.set(thread).is_err() {
        return false;
    }
    let mut client = Client {
        manager,
        device,
        source: None,
    };
    let spawned = thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            let result = (|| -> Result<(), String> {
                loop {
                    queue
                        .dispatch_pending(&mut client)
                        .map_err(|e| e.to_string())?;
                    while let Ok(command) = commands.try_recv() {
                        client.command(command, &handle);
                    }
                    queue.flush().map_err(|e| e.to_string())?;
                    let Some(guard) = queue.prepare_read() else {
                        continue;
                    };
                    let connection = guard.connection_fd();
                    let mut fds = [
                        PollFd::new(&connection, PollFlags::IN),
                        PollFd::new(&woken, PollFlags::IN),
                    ];
                    match poll(&mut fds, None) {
                        Ok(_) | Err(Errno::INTR) => {}
                        Err(error) => return Err(error.to_string()),
                    }
                    let (events, woke) =
                        (!fds[0].revents().is_empty(), !fds[1].revents().is_empty());
                    if events {
                        match guard.read() {
                            Ok(_) => {}
                            Err(wayland_client::backend::WaylandError::Io(error))
                                if error.kind() == std::io::ErrorKind::WouldBlock => {}
                            Err(error) => return Err(error.to_string()),
                        }
                    } else {
                        drop(guard);
                    }
                    if woke {
                        let mut drained = [0; 64];
                        while matches!(read(&woken, &mut drained), Ok(n) if n > 0) {}
                    }
                }
            })();
            // The compositor went away with the session; the service starts
            // the agent again with the next one.
            if let Err(error) = result {
                eprintln!("thufur-agent: the clipboard's connection ended: {error}");
            }
            std::process::exit(1);
        });
    spawned.is_ok()
}

pub(crate) fn send(command: Command) {
    if let Some(thread) = THREAD.get() {
        let sent = thread
            .commands
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .send(command);
        if sent.is_ok() {
            let _ = write(&thread.wake, &[1]);
        }
    }
}

pub(crate) fn read_selection(index: usize) -> Option<Vec<u8>> {
    let (offer, mime) = {
        let selection = SELECTION.lock().unwrap_or_else(|p| p.into_inner());
        let selection = selection.as_ref()?;
        let (_, mime) = selection.types.get(index)?;
        (selection.offer.clone(), mime.clone())
    };
    let (reader, writer) = pipe_with(PipeFlags::CLOEXEC).ok()?;
    offer.receive(mime, writer.as_fd());
    THREAD.get()?.connection.flush().ok()?;
    drop(writer);
    let deadline = Instant::now() + READ;
    let mut bytes = Vec::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec::try_from(left).ok()?;
        let mut fds = [PollFd::new(&reader, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return None,
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(_) => return None,
        }
        match read(&reader, &mut buffer) {
            Ok(0) => break,
            Ok(count) => bytes.extend_from_slice(&buffer[..count]),
            Err(Errno::INTR | Errno::AGAIN) => {}
            Err(_) => return None,
        }
        if bytes.len() > MAX_CLIPBOARD {
            return None;
        }
    }
    Some(bytes)
}

struct Client {
    manager: ExtDataControlManagerV1,
    device: ExtDataControlDeviceV1,
    source: Option<ExtDataControlSourceV1>,
}

struct Source {
    offer: u32,
    types: Vec<(&'static str, u16)>,
}

impl Client {
    fn command(&mut self, command: Command, handle: &QueueHandle<Self>) {
        match command {
            Command::Announce => announce(),
            Command::Take(offer) => self.take(&offer, handle),
        }
    }

    fn take(&mut self, offer: &Offer, handle: &QueueHandle<Self>) {
        let mut types = Vec::new();
        for (index, representation) in offer.representations.iter().enumerate() {
            if let Some((_, _, offered)) = TYPES
                .iter()
                .find(|(media, ..)| *media == representation.media_type)
            {
                types.extend(offered.iter().map(|mime| (*mime, index as u16)));
            }
        }
        if types.is_empty() {
            return;
        }
        let source = self.manager.create_data_source(
            handle,
            Source {
                offer: offer.id,
                types: types.clone(),
            },
        );
        for (mime, _) in &types {
            source.offer((*mime).into());
        }
        source.offer(MARKER.into());
        self.device.set_selection(Some(&source));
        if let Some(old) = self.source.replace(source) {
            old.destroy();
        }
    }

    fn selection(&mut self, offer: Option<ExtDataControlOfferV1>) {
        let previous = SELECTION.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(previous) = previous
            && Some(&previous.offer) != offer.as_ref()
        {
            previous.offer.destroy();
        }
        let Some(offer) = offer else {
            return;
        };
        let mimes = offer
            .data::<Mutex<Vec<String>>>()
            .map(|mimes| mimes.lock().unwrap_or_else(|p| p.into_inner()).clone())
            .unwrap_or_default();
        if mimes.iter().any(|mime| mime == MARKER) {
            offer.destroy();
            return;
        }
        let types = TYPES
            .iter()
            .filter_map(|(media, read, _)| {
                let mime = read.iter().find(|mime| mimes.iter().any(|m| m == *mime))?;
                Some((*media, (*mime).to_string()))
            })
            .collect();
        *SELECTION.lock().unwrap_or_else(|p| p.into_inner()) = Some(Selection { offer, types });
        announce();
    }
}

fn announce() {
    let Some((shared, guest)) = AGENT.get() else {
        return;
    };
    if !guest.state().clipboard {
        return;
    }
    let representations: Vec<Representation> = {
        let selection = SELECTION.lock().unwrap_or_else(|p| p.into_inner());
        let Some(selection) = selection.as_ref() else {
            return;
        };
        selection
            .types
            .iter()
            .map(|(media, _)| Representation {
                media_type: (*media).into(),
                size: None,
            })
            .collect()
    };
    if !representations.is_empty() {
        let _ = shared.with(|agent| agent.announce(representations));
    }
}

fn render(offer: u32, index: u16, fd: OwnedFd) {
    let Some((shared, guest)) = AGENT.get() else {
        return;
    };
    let sink = Bytes::new(MAX_CLIPBOARD);
    let deadline = Instant::now() + FETCH;
    let outcome = guest.waits().fetch(
        shared,
        offer,
        Item::Representation(index),
        Box::new(sink.clone()),
        || Instant::now() < deadline,
    );
    if outcome == Some(Outcome::Complete) {
        let _ = File::from(fd).write_all(&sink.take());
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Client {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for Client {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: <WlSeat as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlManagerV1, ()> for Client {
    fn event(
        _: &mut Self,
        _: &ExtDataControlManagerV1,
        _: <ExtDataControlManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for Client {
    fn event(
        client: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::Selection { id } => client.selection(id),
            ext_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                offer.destroy();
            }
            ext_data_control_device_v1::Event::Finished => {
                eprintln!("thufur-agent: the compositor ended data control");
                std::process::exit(1);
            }
            _ => {}
        }
    }

    event_created_child!(Client, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE =>
            (ExtDataControlOfferV1, Mutex::new(Vec::<String>::new())),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, Mutex<Vec<String>>> for Client {
    fn event(
        _: &mut Self,
        _: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        mimes: &Mutex<Vec<String>>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            mimes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(mime_type);
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, Source> for Client {
    fn event(
        client: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        data: &Source,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                let index = data
                    .types
                    .iter()
                    .find(|(mime, _)| *mime == mime_type)
                    .map(|(_, index)| *index);
                if let Some(index) = index {
                    let offer = data.offer;
                    thread::spawn(move || render(offer, index, fd));
                }
            }
            ext_data_control_source_v1::Event::Cancelled => {
                if client.source.as_ref() == Some(source) {
                    client.source = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
}
