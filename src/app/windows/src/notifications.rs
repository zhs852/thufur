use crate::{
    agents::{self, Start},
    app::shared,
    i18n::tr_f,
    shell,
};
use thufur_manager::MachineView;
use windows::{
    Data::Xml::Dom::XmlDocument,
    Foundation::TypedEventHandler,
    UI::Notifications::{ToastNotification, ToastNotificationManager},
    core::{HSTRING, Result},
};

/// Tells the user an agent started `view` without showing it; selecting
/// the notification shows the machine in the library. Windows shows none
/// for an app that is not packaged.
pub fn started(view: &MachineView, start: &Start) -> Result<()> {
    let agent = agents::name(start.name.as_deref());
    let body = tr_f("StartedInBackground", &[("agent", &agent)]);
    let content = XmlDocument::new()?;
    content.LoadXml(&HSTRING::from(
        "<toast><visual><binding template=\"ToastGeneric\"><text/><text/></binding></visual></toast>",
    ))?;
    let lines = content.GetElementsByTagName(&HSTRING::from("text"))?;
    for (index, text) in [&view.machine.config.name, &body].into_iter().enumerate() {
        let text = content.CreateTextNode(&HSTRING::from(text))?;
        lines.Item(index as u32)?.AppendChild(&text)?;
    }
    let toast = ToastNotification::CreateToastNotification(&content)?;
    toast.SetTag(&HSTRING::from(start.pid.to_string()))?;
    let machine = start.machine;
    toast.Activated(&TypedEventHandler::new(move |_, _| {
        shared().select(Some(machine));
        shared().present();
        Ok(())
    }))?;
    let id = HSTRING::from(shell::app_id().unwrap_or_default());
    ToastNotificationManager::CreateToastNotifierWithId(&id)?.Show(&toast)
}
