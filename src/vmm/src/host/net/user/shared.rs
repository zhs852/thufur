use super::*;
use crate::host::net::stream::Socket;
use thufur_platform::LocalStream;

type Join = dyn Fn(Option<u8>) -> io::Result<(LocalStream, u8)> + Send + Sync;
type Port = (Arc<Socket>, u8);

pub(super) struct Shared {
    pub mac: [u8; 6],
    pub socket: Arc<Socket>,
    pub host: u8,
    join: Arc<Join>,
    renew: Arc<dyn Fn() + Send + Sync>,
    joining: Option<JoinHandle<io::Result<Port>>>,
    retry: Option<std::time::Instant>,
}

fn open(join: &Join, previous: Option<u8>) -> io::Result<Port> {
    let (stream, host) = join(previous)?;
    if !SHARED_HOSTS.contains(&host) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((Socket::attach(stream)?, host))
}

impl Config {
    pub fn join(
        &mut self,
        mac: [u8; 6],
        join: impl Fn(Option<u8>) -> io::Result<(LocalStream, u8)> + Send + Sync + 'static,
        renew: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<()> {
        let (socket, host) = open(&join, None)?;
        self.guest = self.address(host);
        self.shared = Some(Arc::new(Mutex::new(Shared {
            mac,
            socket,
            host,
            join: Arc::new(join),
            renew: Arc::new(renew),
            joining: None,
            retry: None,
        })));
        Ok(())
    }
}

impl Stack {
    pub(super) fn reconnect(&mut self, now: std::time::Instant) {
        let Some(shared) = &self.config.shared else {
            return;
        };
        let mut link = shared.lock().unwrap();
        if !link.socket.disconnected() || link.retry.is_some_and(|retry| now < retry) {
            return;
        }
        if let Some(task) = link.joining.take_if(|task| task.is_finished()) {
            let Ok(Ok((socket, host))) = task.join() else {
                link.retry = Some(now + Duration::from_secs(3));
                return;
            };
            link.retry = None;
            socket.connect(self.adapter.clone());
            link.socket = socket;
            if host != link.host {
                link.host = host;
                self.config.guest = self.config.address(host);
                let renew = link.renew.clone();
                drop(link);
                renew();
            }
        } else if link.joining.is_none() {
            // Starting the switch must not block NAT or port forwarding.
            let join = link.join.clone();
            let host = link.host;
            link.joining = Some(thread::spawn(move || open(&*join, Some(host))));
        }
    }
}
