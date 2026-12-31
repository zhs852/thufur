use std::{
    collections::HashMap,
    io::{self, Read, Write},
    sync::mpsc,
    thread,
};
use thufur_guest_protocol::message::{MAX_NOTIFICATION_BODY, Message, Notification};
use windows::{
    ApplicationModel::Background::{
        BackgroundExecutionManager, BackgroundTaskBuilder, BackgroundTaskCompletedEventHandler,
        BackgroundTaskRegistration, UserNotificationChangedTrigger,
    },
    UI::Notifications::{
        KnownNotificationBindings,
        Management::{
            UserNotificationListener as Listener, UserNotificationListenerAccessStatus as Access,
        },
        NotificationKinds, UserNotification,
    },
    Win32::System::{
        RemoteDesktop::{
            WTS_CURRENT_SESSION, WTS_SESSIONSTATE_UNLOCK, WTSActive, WTSFreeMemory, WTSINFOEXW,
            WTSQuerySessionInformationW, WTSSessionInfoEx,
        },
        WinRT::{RO_INIT_MULTITHREADED, RoInitialize},
    },
    core::{PWSTR, Result, h},
};

fn read(item: &UserNotification) -> Result<Option<Notification>> {
    let fields = item
        .Notification()?
        .Visual()?
        .GetBinding(&KnownNotificationBindings::ToastGeneric()?)?
        .GetTextElements()?;
    let title = fields.GetAt(0)?.Text()?.to_string_lossy();
    let mut body = String::new();
    for i in 1..fields.Size()? {
        let text = fields.GetAt(i)?.Text()?.to_string_lossy();
        if text.trim().is_empty() {
            continue;
        }
        if !body.is_empty() {
            body.push(' ');
        }
        body.push_str(&text);
        if body.len() >= MAX_NOTIFICATION_BODY {
            break;
        }
    }
    Ok(Notification::new(&title, &body))
}

fn send(id: u32, content: Option<Notification>) {
    let mut bytes = Vec::new();
    let message = Message::Notification { id, content };
    if message.encode(&mut bytes).is_ok() {
        let mut out = io::stdout().lock();
        let _ = out.write_all(&bytes).and_then(|_| out.flush());
    }
}

fn unlocked() -> bool {
    let mut buffer = PWSTR::null();
    let mut size = 0;
    // SAFETY: WTS owns the typed buffer until WTSFreeMemory. Level selects the union member.
    unsafe {
        if WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut size,
        )
        .is_err()
        {
            return false;
        }
        let unlocked = size as usize >= size_of::<WTSINFOEXW>() && {
            let info = &*buffer.0.cast::<WTSINFOEXW>();
            info.Level == 1
                && info.Data.WTSInfoExLevel1.SessionState == WTSActive
                && info.Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32
        };
        WTSFreeMemory(buffer.0.cast());
        unlocked
    }
}

fn refresh(
    listener: &Listener,
    known: &mut HashMap<u32, Option<Notification>>,
    baseline: bool,
) -> Result<()> {
    let items = listener
        .GetNotificationsAsync(NotificationKinds::Toast)?
        .join()?;
    // Remember IDs so unlocking cannot replay hidden notifications.
    let forward = !baseline && unlocked();
    let mut current = HashMap::new();
    for item in items {
        let id = item.Id()?;
        let previous = known.get(&id);
        if !forward || matches!(previous, Some(None)) {
            current.insert(id, previous.cloned().flatten());
        } else if let Ok(Some(note)) = read(&item) {
            if previous.and_then(Option::as_ref) != Some(&note) {
                send(id, Some(note.clone()));
            }
            current.insert(id, Some(note));
        }
    }
    for (id, note) in known.iter() {
        if note.is_some() && !current.contains_key(id) {
            send(*id, None);
        }
    }
    *known = current;
    Ok(())
}

pub fn run() -> Result<()> {
    // SAFETY: This process uses one multithreaded WinRT apartment.
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
    let listener = Listener::Current()?;
    let mut access = listener.GetAccessStatus()?;
    if access == Access::Unspecified {
        access = listener.RequestAccessAsync()?.join()?;
    }
    if access != Access::Allowed {
        return Ok(());
    }
    BackgroundExecutionManager::RequestAccessAsync()?.join()?;
    let name = h!("Thufur.Tools.Notifications.Task");
    for pair in BackgroundTaskRegistration::AllTasks()? {
        let task = pair.Value()?;
        if task.Name()? == *name {
            task.Unregister(true)?;
        }
    }
    let builder = BackgroundTaskBuilder::new()?;
    builder.SetName(name)?;
    builder.SetTaskEntryPoint(name)?;
    builder.SetTrigger(&UserNotificationChangedTrigger::Create(
        NotificationKinds::Toast,
    )?)?;
    let registration = builder.Register()?;
    let (sender, events) = mpsc::sync_channel(1);
    let stop = sender.clone();
    thread::spawn(move || {
        let _ = io::stdin().read(&mut [0]);
        let _ = stop.send(false);
    });
    let result = (|| {
        registration.Completed(&BackgroundTaskCompletedEventHandler::new(move |_, args| {
            args.ok()?.CheckResult()?;
            let _ = sender.try_send(true);
            Ok(())
        }))?;
        let mut known = HashMap::new();
        refresh(&listener, &mut known, true)?;
        while let Ok(true) = events.recv() {
            let _ = refresh(&listener, &mut known, false);
        }
        Ok(())
    })();
    registration.Unregister(true)?;
    result
}
