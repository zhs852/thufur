use super::{Detail, Library, Message};
use crate::{
    agents,
    app::shared,
    cards::{self, card, section, switch},
    i18n::{tr, tr_f},
    icons,
    layout::{page, page_header},
    shell,
};
use thufur_mcp::access::Access;
use windows_reactor::*;

/// The choices of Allow external agents, in the order they show.
pub(super) const ACCESS: [Access; 3] = [Access::Always, Access::WhileOpen, Access::Never];

impl Library {
    pub(super) fn settings_page(&self, context: &ViewContext<Self>) -> View {
        let settings = shared().settings.lock().unwrap();
        let (physical, access) = (settings.physical_resolution(), settings.agent_access());
        drop(settings);
        let mut cards = vec![
            section(tr("Display"), true),
            card(
                self.narrow(),
                icons::DISPLAY,
                tr("UsePhysicalResolution"),
                tr("UsePhysicalResolutionDescription"),
                switch()
                    .automation_name(tr("UsePhysicalResolution"))
                    .is_on(physical)
                    .on_toggled(context.callback(Message::PhysicalResolution)),
            ),
            section(tr("ModelContextProtocol"), false),
            card(
                self.narrow(),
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
            ),
        ];
        if access != Access::Never {
            cards.push(card(
                self.narrow(),
                icons::LINK,
                tr("ConnectAgent"),
                tr("ConnectAgentDescription"),
                Button::new()
                    .content(tr("Copy"))
                    .automation_name(tr("ConnectAgent"))
                    .on_click(context.message(Message::CopyPrompt)),
            ));
        }
        let connected = shared().agent_status().connected;
        if !connected.is_empty() {
            cards.push(section(tr("ConnectedAgents"), false));
        }
        for agent in connected {
            let machines: Vec<String> = (agent.machines.iter())
                .filter_map(|&id| self.machine(id))
                .map(|view| view.machine.config.name.clone())
                .collect();
            cards.push(card(
                self.narrow(),
                icons::AGENT,
                &agents::name(agent.name.as_deref()),
                &machines.join(", "),
                Button::new()
                    .content(tr("Disconnect"))
                    .on_click(context.message(Message::Disconnect(agent.id))),
            ));
        }
        cards.push(section(tr("About"), false));
        let version = tr_f("VersionValue", &[("version", env!("CARGO_PKG_VERSION"))]);
        for (icon, title, description, address) in [
            (
                icons::INFO,
                tr("AppName"),
                version.as_str(),
                "https://thufur.zhs.moe",
            ),
            (icons::PERSON, tr("Author"), "Akarin", "https://zhs.moe"),
        ] {
            let website = (HyperlinkButton::new().content(tr("Website")))
                .automation_name(format!("{title} {}", tr("Website")))
                .navigate_uri(address)
                .expect("the address is valid");
            cards.push(card(self.narrow(), icon, title, description, website));
        }
        for (icon, title, message) in [
            (
                icons::PRIVACY,
                tr("PrivacyPolicy"),
                Message::Detail(Detail::PrivacyPolicy),
            ),
            (icons::LICENSE, tr("Licenses"), Message::Licenses),
            (icons::LOGS, tr("Logs"), Message::Detail(Detail::Logs)),
        ] {
            cards.push(
                cards::link(icon, title, "")
                    .on_click(context.message(message))
                    .into(),
            );
        }
        page(
            self.narrow(),
            page_header(tr("Settings")),
            vec![StackPanel::new().spacing(4.0).children(cards).into()],
        )
    }
}

/// The text an agent is given to add the helper beside the app. In
/// English, since an agent reads it.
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
