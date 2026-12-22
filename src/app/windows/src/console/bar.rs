//! The console's commands, and the panels under those at the end.
use super::{
    Console, Message, devices, folders,
    now_playing::{self, NowPlaying},
    ves,
};
use crate::{
    agents,
    app::shared,
    i18n::{tr, tr_f},
    icons,
    model::Operation,
};
use thufur_manager::{MachineView, desktop::now_playing::Playback, session::Status};
use windows_reactor::*;

impl Console {
    fn now_playing(&self) -> Option<View> {
        let state = &self.view.as_ref()?.state;
        let player = state.media.as_ref().filter(|player| {
            state.status == Status::Running
                && matches!(player.playback, Some(Playback::Playing | Playback::Paused))
        })?;
        let panel = View::component::<NowPlaying>(now_playing::Input {
            id: self.id,
            player: player.clone(),
            at: state.media_at?,
            artwork: self.artwork.1.clone(),
        });
        Some(
            icons::button(icons::MUSIC, tr("NowPlaying"))
                .flyout_with(flyout(panel))
                .tooltip(tr("NowPlaying")),
        )
    }

    pub(super) fn toolbar(
        &self,
        view: Option<&MachineView>,
        context: &ViewContext<Self>,
    ) -> StackPanel {
        let can = |operation| view.is_some_and(|view| shared().can(operation, view));
        let status = view.map(|view| view.state.status);
        let starting = status.and_then(Operation::starting);
        let button = |glyph: &str, label: &str, enabled: bool, message: Message| -> View {
            icons::button(glyph, label)
                .is_enabled(enabled)
                .on_click(context.message(message))
                .tooltip(label)
        };
        let operation = |glyph: &str, label: &str, operation: Operation| {
            button(glyph, label, can(operation), Message::Perform(operation))
        };
        let start = match starting {
            Some(Operation::Resume) => tr("CommandResume"),
            _ => tr("CommandStart"),
        };
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children(vec![
                button(
                    icons::KEYBOARD,
                    "Ctrl+Alt+Delete",
                    status == Some(Status::Running),
                    Message::SecureAttention,
                ),
                AppBarSeparator::new().into(),
                button(
                    icons::PLAY,
                    start,
                    starting.is_some_and(can),
                    starting.map_or(Message::Nothing, Message::Perform),
                ),
                operation(icons::STOP, tr("CommandTurnOff"), Operation::TurnOff),
                operation(icons::POWER, tr("CommandShutDown"), Operation::ShutDown),
                operation(icons::SAVE, tr("CommandSave"), Operation::Save),
                operation(icons::PAUSE, tr("CommandPause"), Operation::Pause),
                operation(icons::RESET, tr("CommandReset"), Operation::Reset),
            ])
    }

    /// The drives, the shared folders and Thufur Tools.
    fn more(&self, view: &MachineView, context: &ViewContext<Self>) -> Option<View> {
        let mut items = (self.drives.as_ref())
            .map(|drives| drives.menu(devices::changeable(view)))
            .unwrap_or_default();
        if view.machine.config.supports_guest_tools() {
            items.push(MenuItem::separator("before-folders"));
            items.push(icons::menu_item(
                "folders",
                tr("FileSharing"),
                folders::changeable(view),
            ));
            let insertable = view.state.status == Status::Running
                && shared().tools.is_some()
                && (self.drives.as_ref()).is_some_and(|drives| drives.optical().is_some());
            if insertable && view.state.tools.is_none() {
                items.push(MenuItem::item("install-tools", tr_f("InstallTools", &[])));
            } else if insertable && view.tools_need_update() {
                items.push(MenuItem::item("update-tools", tr_f("UpdateTools", &[])));
            }
        }
        if matches!(items.first(), Some(MenuItem::Separator { .. })) {
            items.remove(0);
        }
        let menu = Menu::new(
            items,
            context.callback(|key: Key| Message::Menu(key.as_str().unwrap_or_default().to_owned())),
        );
        (view.state.status.active()).then(|| {
            icons::button(icons::MORE, tr("MoreOptions"))
                .on_click(context.message(Message::Refresh))
                .menu(menu)
                .tooltip(tr("MoreOptions"))
        })
    }

    /// The commands at the end of the bar, each keyed so that its flyout
    /// stays open as others come and go.
    pub(super) fn end(&self, context: &ViewContext<Self>) -> StackPanel {
        let view = self.view.as_ref();
        let mut end: Vec<(&str, View)> = Vec::new();
        end.extend(agent(view, context).map(|view| ("agent", view)));
        end.extend(self.now_playing().map(|view| ("playing", view)));
        if let Some(view) = view.filter(|view| view.state.status.active()) {
            let with_panel = |glyph: &str, label: &str, panel: View| {
                icons::button(glyph, label)
                    .flyout_with(flyout(panel))
                    .tooltip(label)
            };
            if ves::reachable(view) {
                let panel = ves::panel(view, &self.sensors, context);
                end.push(("simulate", with_panel(icons::PHONE, tr("Simulate"), panel)));
            }
            let panel = devices::usb(view, self.usb_failures, context);
            end.push(("usb", with_panel(icons::USB, tr("UsbDevices"), panel)));
            if view.state.seamless || self.seamless.on() {
                let label = if self.seamless.on() {
                    tr("ExitSeamlessMode")
                } else {
                    tr("SeamlessMode")
                };
                let button = icons::button(icons::SEAMLESS, label)
                    .on_click(context.message(Message::Seamless))
                    .tooltip(label);
                end.push(("seamless", button));
            }
            let (glyph, label) = if self.full_screen {
                (icons::EXIT_FULL_SCREEN, tr("ExitFullScreen"))
            } else {
                (icons::FULL_SCREEN, tr("FullScreen"))
            };
            let button = icons::button(glyph, label)
                .is_enabled(!self.seamless.on())
                .on_click(context.message(Message::FullScreen))
                .tooltip(label);
            end.push(("full-screen", button));
            end.extend(self.more(view, context).map(|more| ("more", more)));
        }
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(2.0)
            .keyed_children(end.into_iter().map(|(key, view)| keyed(key, view)))
    }
}

fn agent(view: Option<&MachineView>, context: &ViewContext<Console>) -> Option<View> {
    let id = view?.machine.config.id;
    let agent = shared().agent(id)?;
    let label = agents::used_by(&agent);
    let panel = StackPanel::new().spacing(12.0).children((
        TextBlock::new()
            .text(&label)
            .text_wrapping(TextWrapping::Wrap)
            .max_width(260.0),
        Button::new()
            .content(tr("Disconnect"))
            .on_click(context.message(Message::Disconnect(agent.id))),
    ));
    Some(
        icons::button(icons::AGENT, &label)
            .flyout_with(flyout(panel))
            .tooltip(&label),
    )
}

/// A panel under its button, on desktop acrylic: the flyout's own cannot
/// sample the canvas below it and comes out plain.
fn flyout(panel: impl Into<View>) -> Flyout {
    let acrylic = SystemBackdropElement::new()
        .system_backdrop(SystemBackdrop::Acrylic)
        .corner_radius(7.0)
        // Over the flyout's padding.
        .margin(Thickness::new(-16.0, -15.0, -16.0, -17.0));
    Flyout::rich(Grid::new().children((acrylic, panel.into()))).placement(FlyoutPlacement::Bottom)
}
