use crate::{library::Message, shell};
use uuid::Uuid;
use windows::{
    Data::Xml::Dom::XmlDocument,
    Foundation::TypedEventHandler,
    UI::Notifications::{ToastNotification, ToastNotificationManager},
    core::{HSTRING, Result, h},
};
use windows_reactor::ComponentCompletion;

const GROUP: &HSTRING = h!("Thufur");

fn app_id() -> HSTRING {
    HSTRING::from(shell::app_id().unwrap_or_default())
}

pub fn withdraw(tag: &str) -> Result<()> {
    ToastNotificationManager::History()?.RemoveGroupedTagWithId(
        &HSTRING::from(tag),
        GROUP,
        &app_id(),
    )
}

pub fn show(
    tag: &str,
    machine: Uuid,
    title: &str,
    body: &str,
    attribution: Option<&str>,
    target: ComponentCompletion<Message>,
) -> Result<()> {
    let content = XmlDocument::new()?;
    content.LoadXml(h!(
        r#"<toast><visual><binding template="ToastGeneric"><text/><text/><text placement="attribution"/></binding></visual></toast>"#
    ))?;
    let lines = content.GetElementsByTagName(h!("text"))?;
    for (index, text) in [title, body].into_iter().chain(attribution).enumerate() {
        let text = content.CreateTextNode(&HSTRING::from(text))?;
        lines.Item(index as u32)?.AppendChild(&text)?;
    }
    let toast = ToastNotification::CreateToastNotification(&content)?;
    toast.SetGroup(GROUP)?;
    toast.SetTag(&HSTRING::from(tag))?;
    toast.Activated(&TypedEventHandler::new(move |_, _| {
        let _ = target.clone().complete(Message::OpenConsole(machine));
        Ok(())
    }))?;
    ToastNotificationManager::CreateToastNotifierWithId(&app_id())?.Show(&toast)
}
