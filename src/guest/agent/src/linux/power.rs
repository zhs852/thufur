use super::LOGIND;
use thufur_guest_protocol::message::Power;
use zbus::blocking::{Connection, Proxy};

const PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";

pub fn power(power: Power) {
    let method = match power {
        Power::Off => "PowerOff",
        Power::Restart => "Reboot",
    };
    let result = Connection::system().and_then(|connection| {
        // Interactive, so that polkit may ask the user.
        Proxy::new(&connection, LOGIND, PATH, MANAGER)?.call_method(method, &(true,))
    });
    if let Err(error) = result {
        eprintln!("thufur-agent: cannot ask logind to {method}: {error}");
    }
}
