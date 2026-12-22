use super::Bridged;
use std::{
    io,
    path::Path,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};
use thufur_platform::{
    Closing, LocalListener, LocalStream, SocketFile, disconnect, listen, packet,
};
use uuid::Uuid;

pub fn interfaces() -> Vec<String> {
    // A standard user's list can be empty even when the helper can see switches.
    thufur_helper::interfaces().unwrap_or_default()
}

#[derive(Default)]
struct Link {
    down: bool,
    report: Option<Box<dyn Fn(bool) + Send>>,
    worker: Option<Arc<LocalStream>>,
}

struct Session {
    helper: LocalStream,
    closing: Closing,
    link: Mutex<Link>,
}

pub struct Bridge {
    mac: [u8; 6],
    session: Arc<Session>,
    thread: Option<JoinHandle<()>>,
}

impl Bridged for Bridge {
    fn start(
        interface: Option<&str>,
        id: &Uuid,
        local: &Path,
        peer: &Path,
    ) -> Result<Self, String> {
        Self::open(interface, id, local, peer)
            .map_err(|e| format!("Starting the network bridge: {e}"))
    }

    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn on_link(&self, report: impl Fn(bool) + Send + 'static) {
        let mut link = self.session.link.lock().unwrap();
        if link.down {
            drop(link);
            report(false);
        } else {
            link.report = Some(Box::new(report));
        }
    }
}

impl Bridge {
    fn open(interface: Option<&str>, id: &Uuid, local: &Path, peer: &Path) -> io::Result<Self> {
        let listener = listen(local)?;
        let file = SocketFile::bound(local);
        // The VMM connects to `local` and binds nothing, which leaves `peer`
        // for the helper.
        let helper = thufur_helper::connect(peer, id, interface)?;
        let session = Session::new(helper)?;
        let relay = session.clone();
        let thread = thread::Builder::new()
            .name("bridge".into())
            .spawn(move || {
                let _file = file;
                relay.run(listener);
            })?;
        Ok(Self {
            mac: thufur_platform::guest_mac(id.as_bytes()),
            session,
            thread: Some(thread),
        })
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.session.link.lock().unwrap().report = None;
        self.session.closing.close();
        self.session.link_down();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Session {
    fn new(helper: LocalStream) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            helper,
            closing: Closing::new()?,
            link: Mutex::default(),
        }))
    }

    fn run(&self, listener: LocalListener) {
        thread::scope(|scope| {
            scope.spawn(|| {
                self.receive();
                self.link_down();
            });
            self.transmit(listener);
            self.link_down();
        });
    }

    fn receive(&self) {
        let mut buffer = [0; packet::MAX_FRAME];
        while let Ok(frame) = packet::receive(&self.helper, &mut buffer) {
            let worker = self.link.lock().unwrap().worker.clone();
            if let Some(worker) = worker
                && packet::send(&worker, frame).is_err()
            {
                disconnect(&worker);
            }
        }
    }

    fn transmit(&self, listener: LocalListener) {
        // A reset replaces the adapter. It must still be able to connect
        // with the cable out, even if the helper has exited.
        let mut buffer = [0; packet::MAX_FRAME];
        while matches!(self.closing.wait(&listener), Ok(true))
            && let Ok((worker, _)) = listener.accept()
        {
            if thufur_helper::worker(&worker).is_err() {
                continue;
            }
            let worker = Arc::new(worker);
            {
                let mut link = self.link.lock().unwrap();
                if link.down {
                    continue;
                }
                link.worker = Some(worker.clone());
            }
            while let Ok(frame) = packet::receive(&worker, &mut buffer) {
                if packet::send(&self.helper, frame).is_err() {
                    self.link_down();
                    break;
                }
            }
            self.link.lock().unwrap().worker = None;
            disconnect(&worker);
        }
    }

    fn link_down(&self) {
        let (worker, report) = {
            let mut link = self.link.lock().unwrap();
            if link.down {
                return;
            }
            link.down = true;
            (link.worker.take(), link.report.take())
        };
        disconnect(&self.helper);
        if let Some(worker) = worker {
            disconnect(&worker);
        }
        if let Some(report) = report {
            report(false);
        }
    }
}

#[test]
fn a_reset_can_reconnect_with_or_without_the_port() {
    use std::{io::Write, time::Duration};

    let timeout = Some(Duration::from_secs(5));
    let path =
        thufur_platform::socket_path(&format!("thufur-net-{}.sock", std::process::id())).unwrap();
    let listener = listen(&path).unwrap();
    let _file = SocketFile::bound(&path);
    let (port, helper) = LocalStream::pair().unwrap();
    port.set_read_timeout(timeout).unwrap();
    let session = Session::new(helper).unwrap();
    let relay = session.clone();
    let task = thread::spawn(move || relay.run(listener));
    let mut buffer = [0; packet::MAX_FRAME];
    let mut first = LocalStream::connect(&path).unwrap();
    packet::send(&first, &[1; 60]).unwrap();
    assert_eq!(packet::receive(&port, &mut buffer).unwrap(), &[1; 60]);
    first.write_all(&[60, 0, 1]).unwrap();
    drop(first);
    let second = LocalStream::connect(&path).unwrap();
    second.set_read_timeout(timeout).unwrap();
    let frame = [2; packet::MAX_FRAME];
    packet::send(&second, &frame).unwrap();
    assert_eq!(packet::receive(&port, &mut buffer).unwrap(), &frame);
    packet::send(&port, &frame).unwrap();
    assert_eq!(packet::receive(&second, &mut buffer).unwrap(), &frame);
    drop(port);
    assert!(packet::receive(&second, &mut buffer).is_err());
    LocalStream::connect(&path).unwrap();
    session.closing.close();
    task.join().unwrap();
}
