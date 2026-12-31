use super::{Agent, Fault, HOST, Session, send};
use crate::{Desktop, Drag, image};
use std::io::{Cursor, Read};
use thufur_guest_protocol::{
    MAJOR, MAX_STREAMS, Side, StreamId,
    frame::Frame,
    message::{
        Capability, Feature, Fetch, FileResult, FolderAnswer, FolderRead, FolderWrite, Hello,
        Message, Outcome, Power, Purpose,
    },
    offers::Source,
};
impl<D: Desktop> Session<D> {
    pub(super) fn allows(&self, feature: Feature) -> bool {
        self.allowed()
            .any(|capability| capability.feature == feature)
    }

    fn allowed(&self) -> impl Iterator<Item = Capability> {
        self.agent
            .iter()
            .flat_map(|agent| &agent.capabilities)
            .filter(|capability| self.policy.allows(capability.feature))
            .copied()
    }

    pub(super) fn send_allowed(&mut self) {
        send(Message::Allowed(self.allowed().collect()), &mut self.output);
    }

    pub(super) fn frame(&mut self, frame: Frame) -> Result<(), Fault> {
        let Some(message) = self
            .transfers
            .frame(frame, &mut self.output, Fault::Violation)?
        else {
            return Ok(());
        };
        let connected = self.agent.is_some();
        match message {
            Message::Hello(hello) if !connected => {
                self.hello(hello);
                Ok(())
            }
            Message::Hello(_) => Err(Fault::Successor),
            _ if !connected => Err(Fault::Violation("a message before Hello")),
            Message::Allowed(_)
            | Message::DragQuery(_)
            | Message::Share(_)
            | Message::Changed(_)
            | Message::FolderAnswer { .. }
            | Message::MediaCommand(_)
            | Message::Seamless(_)
            | Message::WindowControl { .. }
            | Message::Launch(_)
            | Message::TrayClick { .. }
            | Message::TrayDismiss
            | Message::Power(_)
            | Message::Query { .. }
            | Message::Run { .. }
            | Message::Kill(_)
            | Message::PutFile { .. }
            | Message::GetFile { .. } => Err(Fault::Violation("a host's message from the agent")),
            Message::Filed { id, result } => {
                if let Some(place) = self.puts.iter().position(|put| put.0 == id) {
                    let (_, done) = self.puts.swap_remove(place);
                    let _ = done.send(match result {
                        FileResult::Done(size) => Ok(size),
                        FileResult::Failed(reason) => Err(reason),
                    });
                } else if let Some(getting) = self.gets.iter_mut().find(|g| g.id == id) {
                    getting.result = Some(result);
                    self.finish_gets();
                }
                Ok(())
            }
            Message::Exited { id, exit } => {
                // A program of another client's epoch has no waiter.
                if let Some(running) = self.runs.iter_mut().find(|running| running.id == id) {
                    running.exit = Some(exit);
                    self.finish_runs();
                }
                Ok(())
            }
            Message::Answer { id, answer } => {
                // A client that stopped waiting has gone from the receiver.
                if let Some(place) = self.queries.iter().position(|query| query.0 == id) {
                    let _ = self.queries.swap_remove(place).1.send(answer);
                }
                Ok(())
            }
            Message::Applications(applications) => {
                if self.allows(Feature::APPLICATIONS) {
                    self.desktop.guest_applications(&applications);
                }
                Ok(())
            }
            Message::ApplicationIcon { id, png } => {
                if self.allows(Feature::APPLICATIONS) && image::fits(&png, image::ICON_SIDE) {
                    self.desktop.guest_application_icon(id, &png);
                }
                Ok(())
            }
            Message::WindowIcon { id, png } => {
                if self.allows(Feature::APPLICATIONS) && image::fits(&png, image::ICON_SIDE) {
                    self.desktop.guest_window_icon(id, &png);
                }
                Ok(())
            }
            Message::TrayIcons(icons) => {
                if self.seamless && self.allows(Feature::TRAY) {
                    self.desktop.guest_tray(&icons);
                }
                Ok(())
            }
            Message::TrayImage { id, png } => {
                if self.seamless
                    && self.allows(Feature::TRAY)
                    && image::fits(&png, image::ICON_SIDE)
                {
                    self.desktop.guest_tray_image(id, &png);
                }
                Ok(())
            }
            Message::Windows(windows) => {
                if self.seamless && self.allows(Feature::WINDOW_LIST) {
                    self.desktop.guest_windows(windows.as_deref());
                }
                Ok(())
            }
            Message::Pointer(shape) => {
                if self.seamless && self.allows(Feature::WINDOW_LIST) {
                    self.desktop.guest_pointer(shape);
                }
                Ok(())
            }
            Message::PointerHeld(held) => {
                if self.allows(Feature::POINTER_HOLD) {
                    self.desktop.guest_pointer_held(held);
                }
                Ok(())
            }
            Message::PointerPosition(position) => {
                if self.allows(Feature::POINTER_HOLD) {
                    self.desktop.guest_pointer_position(position);
                }
                Ok(())
            }
            Message::Notification { id, content } => {
                if self.allows(Feature::NOTIFICATIONS) {
                    self.desktop.guest_notification(id, content);
                }
                Ok(())
            }
            Message::Media(player) => {
                if self.allows(Feature::MEDIA) {
                    self.desktop.guest_media(player.as_ref());
                }
                Ok(())
            }
            Message::Network(network) => {
                self.desktop.guest_network(&network);
                Ok(())
            }
            Message::FirmwareRestart(setting) => {
                // The guest shuts down as for the user's Shut Down, and the
                // front end restarts the machine once it is off.
                if self.allows(Feature::FIRMWARE) && self.allows(Feature::POWER) {
                    self.desktop.guest_firmware_restart(setting);
                    send(Message::Power(Power::Off), &mut self.output);
                }
                Ok(())
            }
            Message::FolderRead(read) => self.folder_read(read),
            Message::FolderWrite(write) => self.folder_write(write),
            Message::FolderChange { id, change } => {
                let answer = match (&self.folders, self.allows(Feature::FOLDERS)) {
                    (Some(server), true) => server.change(&change),
                    _ => FolderAnswer::ReadOnly,
                };
                send(Message::FolderAnswer { id, answer }, &mut self.output);
                Ok(())
            }
            Message::Unsupported(_) => Ok(()),
            Message::ProtocolError(reason) => Err(Fault::Agent(reason)),
            Message::Credit { stream, bytes } => {
                self.opened_by_agent(stream)?;
                self.transfers
                    .credit(stream, bytes)
                    .map_err(Fault::Violation)
            }
            Message::Cancel(stream) => {
                self.opened_by_agent(stream)?;
                self.transfers.cancel(stream, &mut self.output);
                Ok(())
            }
            Message::Close { stream, outcome } => {
                let outcome = self
                    .transfers
                    .close(stream, outcome)
                    .map_err(Fault::Violation)?;
                match self.writes.iter().position(|write| write.0 == stream) {
                    Some(place) => {
                        // A refused write was answered as it arrived.
                        let (_, id, pending) = self.writes.swap_remove(place);
                        if let Some(pending) = pending {
                            let answer = match &self.folders {
                                Some(server) => {
                                    server.finish(pending, outcome == Outcome::Complete)
                                }
                                None => FolderAnswer::Failed,
                            };
                            send(Message::FolderAnswer { id, answer }, &mut self.output);
                        }
                    }
                    None => self.ended(stream, outcome),
                }
                Ok(())
            }
            Message::Offer(offer) => {
                let crosses = self.crosses_to_host(offer.purpose);
                self.guest_offers
                    .retain(|(purpose, _)| *purpose != offer.purpose);
                if offer.purpose == Purpose::Clipboard {
                    let types = offer.representations.iter();
                    let types = types.map(|r| r.media_type.clone()).collect();
                    self.guest_clipboard = Some((offer.id, types));
                }
                if crosses {
                    self.guest_offers.push((offer.purpose, offer.id));
                    self.desktop.guest_offer(&offer);
                }
                Ok(())
            }
            Message::Fetch(fetch) => self.serve(fetch),
            Message::DragEnter(drag) => {
                let current = self
                    .guest_offers
                    .iter()
                    .any(|(purpose, id)| *purpose == Purpose::Drag && *id == drag.offer);
                if current {
                    self.desktop.guest_drag(Drag::Enter(drag));
                }
                Ok(())
            }
            Message::DragMove(position) => {
                self.guest_drag(Drag::Move(position));
                Ok(())
            }
            Message::DragDrop => {
                self.guest_drag(Drag::Drop);
                Ok(())
            }
            Message::DragLeave => {
                self.guest_drag(Drag::Leave);
                Ok(())
            }
        }
    }

    fn hello(&mut self, hello: Hello) {
        let capabilities = match hello.major == MAJOR {
            true => HOST
                .iter()
                .filter_map(|host| {
                    let theirs = hello
                        .capabilities
                        .iter()
                        .find(|agent| agent.feature == host.feature)?;
                    let version = host.version.min(theirs.version);
                    (version > 0).then_some(Capability {
                        feature: host.feature,
                        version,
                    })
                })
                .collect(),
            false => Vec::new(),
        };
        let agent = Agent {
            major: hello.major,
            name: hello.name,
            version: hello.version,
            capabilities,
        };
        self.desktop.connected(&agent);
        self.agent = Some(agent);
        self.send_allowed();
        self.send_share();
        if self.seamless {
            self.send_seamless();
        }
    }

    fn open_by_agent(&mut self, stream: StreamId, outgoing: bool) -> Result<(), Fault> {
        if stream.opener() != Some(Side::Agent) || stream.0 <= self.agent_stream {
            return Err(Fault::Violation("a stream the agent cannot open"));
        }
        let open = match outgoing {
            true => self.transfers.outgoing(),
            false => self.transfers.incoming(),
        };
        if open >= MAX_STREAMS {
            return Err(Fault::Violation("more open streams than the limit"));
        }
        self.agent_stream = stream.0;
        Ok(())
    }

    fn folder_read(&mut self, read: FolderRead) -> Result<(), Fault> {
        self.open_by_agent(read.stream, true)?;
        let server = self
            .folders
            .as_ref()
            .filter(|_| self.allows(Feature::FOLDERS));
        let source: Option<Box<dyn Read + Send>> = match (server, read.range) {
            (Some(server), None) => server
                .list(&read.path)
                .map(|listing| Box::new(Cursor::new(listing)) as _),
            (Some(server), Some((offset, length))) => server.read(&read.path, offset, length),
            (None, _) => None,
        };
        self.send_source(read.stream, source);
        Ok(())
    }

    fn folder_write(&mut self, write: FolderWrite) -> Result<(), Fault> {
        self.open_by_agent(write.stream, false)?;
        let server = self
            .folders
            .as_ref()
            .filter(|_| self.allows(Feature::FOLDERS));
        let started = match server {
            Some(server) => server.write(&write.path, write.modified, write.base),
            None => Err(FolderAnswer::ReadOnly),
        };
        match started {
            Ok((sink, pending)) => {
                self.transfers.receive_into(write.stream, sink);
                self.writes.push((write.stream, write.id, Some(pending)));
            }
            Err(answer) => {
                // The bytes already on their way are dropped as they come.
                self.transfers
                    .receive_into(write.stream, Box::new(std::io::sink()));
                self.transfers
                    .abandon(write.stream, Outcome::Cancelled, &mut self.output);
                self.writes.push((write.stream, write.id, None));
                let id = write.id;
                send(Message::FolderAnswer { id, answer }, &mut self.output);
            }
        }
        Ok(())
    }

    fn guest_drag(&mut self, event: Drag) {
        if self.allows(Feature::DRAG) {
            self.desktop.guest_drag(event);
        }
    }

    /// Checks that `stream` is one opened before, by the agent or, for a
    /// file the host writes, by the host, so that a Credit or Cancel racing
    /// with its Close is harmless but one for no stream is not.
    fn opened_by_agent(&self, stream: StreamId) -> Result<(), Fault> {
        let opened = match stream.opener() {
            Some(Side::Agent) => stream.0 <= self.agent_stream,
            Some(Side::Host) => stream.0 < self.next_stream,
            None => false,
        };
        match opened {
            true => Ok(()),
            false => Err(Fault::Violation("a stream the agent never opened")),
        }
    }

    fn serve(&mut self, fetch: Fetch) -> Result<(), Fault> {
        let stream = fetch.stream;
        self.open_by_agent(stream, true)?;
        let held = self
            .host_offers
            .source(fetch.offer, fetch.item, |purpose, written| {
                self.serves(purpose, written.is_some())
            });
        let source: Option<Box<dyn Read + Send>> = match held {
            Some(Source::Representation(Some(text))) => Some(Box::new(Cursor::new(text.clone()))),
            Some(Source::Representation(None) | Source::File) => {
                self.desktop.open(fetch.offer, fetch.item)
            }
            Some(Source::Listing(listing)) => Some(Box::new(Cursor::new(listing.to_vec()))),
            None => None,
        };
        self.send_source(stream, source);
        Ok(())
    }

    fn send_source(&mut self, stream: StreamId, source: Option<Box<dyn Read + Send>>) {
        match source {
            Some(source) => self.transfers.send(stream, source),
            None => send(
                Message::Close {
                    stream,
                    outcome: Outcome::Unavailable,
                },
                &mut self.output,
            ),
        }
    }
}
