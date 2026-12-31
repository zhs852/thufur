use super::{LOGIND, desktop::AGENT};
use std::{collections::VecDeque, num::NonZeroU32, thread};
use thufur_guest_protocol::message::Notification;
use zbus::{
    MatchRule, Message,
    blocking::{
        Connection, MessageIterator,
        fdo::{MonitoringProxy, PropertiesProxy},
    },
    message::Type,
};

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

fn monitor(rules: &[MatchRule<'_>]) -> zbus::Result<Connection> {
    let bus = Connection::session()?;
    MonitoringProxy::new(&bus)?.become_monitor(rules, 0)?;
    Ok(bus)
}

pub fn available() -> bool {
    // An empty probe would monitor the entire bus.
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .member("NameLost")
        .unwrap()
        .build();
    monitor(&[rule]).is_ok()
}

pub fn set(current: &mut Option<Connection>, enabled: bool) {
    if !enabled {
        if let Some(bus) = current.take() {
            let _ = bus.close();
        }
    } else if current.is_none() {
        *current = start().ok();
    }
}

fn start() -> zbus::Result<Connection> {
    let session = PropertiesProxy::builder(&Connection::system()?)
        .destination(LOGIND)?
        .path("/org/freedesktop/login1/session/auto")?
        .build()?;
    let bus = monitor(&[
        MatchRule::builder()
            .msg_type(Type::MethodCall)
            .path(PATH)?
            .interface(SERVICE)?
            .member("Notify")?
            .build(),
        MatchRule::builder()
            .msg_type(Type::MethodReturn)
            .sender(SERVICE)?
            .build(),
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(SERVICE)?
            .path(PATH)?
            .interface(SERVICE)?
            .member("NotificationClosed")?
            .build(),
    ])?;
    let events = MessageIterator::from(&bus);
    thread::spawn(move || listen(events, session));
    Ok(bus)
}

fn unlocked(session: &PropertiesProxy<'_>) -> zbus::Result<bool> {
    let props = session.get_all("org.freedesktop.login1.Session".try_into()?)?;
    let flag = |name: &str| props.get(name).and_then(|v| bool::try_from(v).ok());
    Ok(flag("Active") == Some(true) && flag("LockedHint") == Some(false))
}

type Pending = VecDeque<(String, NonZeroU32, Notification)>;

fn change(pending: &mut Pending, message: &Message) -> Option<(u32, Option<Notification>)> {
    let header = message.header();
    let body = message.body();
    match message.message_type() {
        Type::MethodCall if body.signature() == "susssasa{sv}i" => {
            // Skip hints, which can contain large images.
            let ((_, _, _, title, body), _) = body
                .data()
                .deserialize::<(&str, u32, &str, &str, &str)>()
                .ok()?;
            let note = Notification::new(title, body)?;
            if pending.len() == 64 {
                pending.pop_front();
            }
            let serial = message.primary_header().serial_num();
            pending.push_back((header.sender()?.to_string(), serial, note));
            None
        }
        Type::MethodReturn => {
            // Reply serials are unique only within a caller.
            let to = header.destination()?.as_str();
            let reply = header.reply_serial()?;
            let index = pending
                .iter()
                .position(|(from, serial, _)| from == to && *serial == reply)?;
            let (_, _, note) = pending.remove(index)?;
            Some((body.deserialize().ok()?, Some(note)))
        }
        Type::Signal if header.member()? == "NotificationClosed" => {
            let (id, _) = body.deserialize::<(u32, u32)>().ok()?;
            Some((id, None))
        }
        _ => None,
    }
}

fn listen(events: MessageIterator, session: PropertiesProxy<'_>) {
    let Some((shared, _)) = AGENT.get() else {
        return;
    };
    let bus = Connection::from(&events);
    let mut pending = Pending::new();
    for message in events.map_while(Result::ok) {
        let Some((id, content)) = change(&mut pending, &message) else {
            continue;
        };
        if content.is_some() && !unlocked(&session).unwrap_or(false) {
            continue;
        }
        shared.with(|agent| {
            if !bus.is_closed() {
                agent.notification(id, content);
            }
        });
    }
}
