use super::{Detail, Library, Message};
use crate::{
    agents,
    app::shared,
    cards::{self, card, section, switch},
    i18n::{tr, tr_f},
    icons,
    layout::{breadcrumb, page, page_header},
    shell,
};
use thufur_mcp::access::Access;
use windows_reactor::*;

pub(super) const ACCESS: [Access; 3] = [Access::Always, Access::WhileOpen, Access::Never];

impl Library {
    pub(super) fn settings_page(&self, context: &ViewContext<Self>) -> View {
        let settings = shared().settings.lock().unwrap();
        let (physical, access) = (settings.physical_resolution(), settings.agent_access());
        let location = settings.default_location();
        drop(settings);
        let narrow = self.narrow();
        let mut cards = Vec::new();
        let recovery = shared().recovery.lock().unwrap();
        if !recovery.left.is_empty() {
            cards.push(keyed("usb-left", section(tr("UsbLeft"), true)));
        }
        for device in &recovery.left {
            let restore = Button::new()
                .content(tr("UsbRestore"))
                .automation_name(format!("{} {}", tr("UsbRestore"), device.name))
                .is_enabled(!recovery.restoring.contains(&device.id))
                .on_click(context.message(Message::RestoreUsb(device.id)));
            let row = card(narrow, icons::USB, &device.name, "", restore);
            cards.push(keyed(format!("usb:{}", device.id), row));
        }
        drop(recovery);
        cards.push(keyed("display", section(tr("Display"), cards.is_empty())));
        let resolution = card(
            narrow,
            icons::DISPLAY,
            tr("UsePhysicalResolution"),
            tr("UsePhysicalResolutionDescription"),
            switch()
                .automation_name(tr("UsePhysicalResolution"))
                .is_on(physical)
                .on_toggled(context.callback(Message::PhysicalResolution)),
        );
        cards.push(keyed("physical-resolution", resolution));
        cards.push(keyed("storage", section(tr("Storage"), false)));
        let path =
            thufur_platform::plain_path(location.as_deref().unwrap_or(shared().manager.root()));
        let folder = card(
            narrow,
            icons::STORAGE,
            tr("MachineLocation"),
            &format!("{}\n{}", path.display(), tr("LocationHint")),
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(4.0)
                .children((
                    Button::new()
                        .content(tr("ChangeLocation"))
                        .on_click(context.message(Message::ChooseLocation)),
                    Button::new()
                        .content(tr("RestoreDefault"))
                        .is_enabled(location.is_some())
                        .on_click(context.message(Message::SetLocation(None))),
                )),
        );
        cards.push(keyed("location", folder));
        cards.push(keyed("mcp", section(tr("ModelContextProtocol"), false)));
        let agents = card(
            narrow,
            icons::AGENT,
            tr("AllowExternalAgents"),
            &tr_f("AllowExternalAgentsDescription", &[]),
            ComboBox::new()
                .automation_name(tr("AllowExternalAgents"))
                .items_source([
                    tr("AccessAlways").to_owned(),
                    tr_f("AccessWhileOpen", &[]),
                    tr("AccessNever").to_owned(),
                ])
                .selected_index(ACCESS.iter().position(|choice| *choice == access))
                .on_selection_changed(context.callback(Message::AgentAccess)),
        );
        cards.push(keyed("agent-access", agents));
        if access != Access::Never {
            let connect = card(
                narrow,
                icons::LINK,
                tr("ConnectAgent"),
                tr("ConnectAgentDescription"),
                Button::new()
                    .content(tr("Copy"))
                    .automation_name(tr("ConnectAgent"))
                    .on_click(context.message(Message::CopyPrompt)),
            );
            cards.push(keyed("connect-agent", connect));
        }
        let connected = shared().agent_status().connected;
        if !connected.is_empty() {
            cards.push(keyed(
                "connected-agents",
                section(tr("ConnectedAgents"), false),
            ));
        }
        for agent in connected {
            let machines: Vec<String> = (agent.machines.iter())
                .filter_map(|&id| self.listing.machine(id))
                .map(|view| view.machine.config.name.clone())
                .collect();
            let row = card(
                narrow,
                icons::AGENT,
                &agents::name(agent.name.as_deref()),
                &machines.join(", "),
                Button::new()
                    .content(tr("Disconnect"))
                    .on_click(context.message(Message::Disconnect(agent.id))),
            );
            cards.push(keyed(format!("agent:{}", agent.id), row));
        }
        cards.push(keyed("about", section(tr("About"), false)));
        let version = tr_f("VersionValue", &[("version", env!("CARGO_PKG_VERSION"))]);
        let about = cards::app_link(tr("AppName"), &version)
            .on_click(context.message(Message::Navigate(Some(Detail::About))));
        cards.push(keyed("about-app", about));
        let logs = cards::link(icons::LOGS, tr("Logs"), "")
            .on_click(context.message(Message::Navigate(Some(Detail::Logs))));
        cards.push(keyed("logs", logs));
        page(
            narrow,
            page_header(narrow, tr("Settings")),
            [keyed("settings", cards::list(cards))],
        )
    }

    pub(super) fn about_page(&self, context: &ViewContext<Self>) -> View {
        let narrow = self.narrow();
        let header = breadcrumb(
            narrow,
            [(tr("Settings"), context.message(Message::Navigate(None)))],
            tr("AppName"),
        );
        let cards = StackPanel::new().spacing(4.0).children((
            cards::website(icons::PERSON, tr("Author"), "Akarin", "https://zhs.moe"),
            cards::website(icons::LINK, tr("Website"), "", "https://thufur.zhs.moe"),
            cards::link(icons::PRIVACY, tr("PrivacyPolicy"), "")
                .on_click(context.message(Message::Navigate(Some(Detail::PrivacyPolicy)))),
            cards::link(icons::LICENSE, tr("Licenses"), "")
                .on_click(context.message(Message::Licenses)),
        ));
        page(narrow, header, [keyed("about", cards)])
    }
}

/// Keep the setup prompt in English for the agent.
pub(super) fn setup_prompt() -> String {
    const HELPER: &str = "thufur-mcp.exe";
    let helper = shell::execution_alias(HELPER)
        .or_else(|| Some(std::env::current_exe().ok()?.with_file_name(HELPER)))
        .map_or(HELPER.into(), |path| path.display().to_string());
    format!(
        "Add Thufur as a local stdio MCP server named thufur, with the command `{helper}`. \
         Then reconnect or start a new session so its tools load."
    )
}
