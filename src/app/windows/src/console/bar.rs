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

pub fn power_button(view: &MachineView, perform: Callback<Operation>) -> Option<View> {
    let mut items = Vec::new();
    for (op, label) in [
        (Operation::ShutDown, tr("CommandShutDown")),
        (Operation::TurnOff, tr("CommandTurnOff")),
        (Operation::Reset, tr("CommandReset")),
    ] {
        if !op.allowed(view.state.status) {
            continue;
        }
        if op == Operation::Reset {
            items.push(MenuItem::separator("before-reset"));
        }
        items.push(icons::menu_item(op.key(), label, shared().can(op, view)));
    }
    if items.is_empty() {
        return None;
    }
    let menu = Menu::new(
        items,
        Callback::new(move |key: Key| {
            if let Some(operation) = key.as_str().and_then(Operation::from_key) {
                perform.call(operation);
            }
        }),
    );
    Some(
        icons::button(icons::POWER, tr("Power"))
            .menu(menu)
            .tooltip(tr("Power")),
    )
}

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

    pub(super) fn toolbar(&self, context: &ViewContext<Self>) -> StackPanel {
        let bar = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center);
        let Some(view) = &self.view else { return bar };
        let mut buttons = Vec::new();
        buttons.extend(power_button(view, context.callback(Message::Perform)));
        let mut add = |operation, glyph: &str, label: &str| {
            buttons.push(
                icons::button(glyph, label)
                    .is_enabled(shared().can(operation, view))
                    .on_click(context.message(Message::Perform(operation)))
                    .tooltip(label),
            );
        };
        let status = view.state.status;
        if let Some((operation, label)) = Operation::starting(status) {
            add(operation, icons::PLAY, label);
        } else if Operation::Pause.allowed(status) {
            add(Operation::Pause, icons::PAUSE, tr("CommandPause"));
        }
        if Operation::Save.allowed(status) {
            add(Operation::Save, icons::SAVE, tr("CommandSave"));
        }
        bar.children(buttons)
    }

    fn more(&self, view: &MachineView, context: &ViewContext<Self>) -> View {
        let mut items = (self.drives.as_ref())
            .map(|drives| drives.menu(devices::changeable(view)))
            .unwrap_or_default();
        if view.machine.config.supports_guest_tools() {
            if !items.is_empty() {
                items.push(MenuItem::separator("before-folders"));
            }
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
        if view.state.status == Status::Running {
            if !items.is_empty() {
                items.push(MenuItem::separator("before-keys"));
            }
            items.push(MenuItem::item(
                "secure-attention",
                tr("CommandSendCtrlAltDelete"),
            ));
        }
        let enabled = !items.is_empty();
        let menu = Menu::new(
            items,
            context.callback(|key: Key| Message::Menu(key.as_str().unwrap_or_default().to_owned())),
        );
        icons::button(icons::MORE, tr("MoreOptions"))
            .is_enabled(enabled)
            .on_click(context.message(Message::Refresh))
            .menu(menu)
            .tooltip(tr("MoreOptions"))
    }

    /// Keyed so an open flyout stays open when neighboring buttons appear or disappear.
    pub(super) fn end(&self, context: &ViewContext<Self>) -> StackPanel {
        let view = self.view.as_ref();
        let mut end: Vec<(&str, View)> = Vec::new();
        end.extend(agent(view, context).map(|view| ("agent", view)));
        end.extend(self.now_playing().map(|view| ("playing", view)));
        if let Some(view) = view.filter(|_| self.active()) {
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
                let button = icons::button(icons::OPEN_IN_NEW_WINDOW, label)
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
            end.push(("more", self.more(view, context)));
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

/// Uses desktop acrylic because a flyout's own backdrop cannot sample the canvas below it.
fn flyout(panel: impl Into<View>) -> Flyout {
    let acrylic = SystemBackdropElement::new()
        .system_backdrop(SystemBackdrop::Acrylic)
        .corner_radius(7.0)
        // Over the flyout's padding.
        .margin(Thickness::new(-16.0, -15.0, -16.0, -17.0));
    Flyout::rich(Grid::new().children((acrylic, panel.into()))).placement(FlyoutPlacement::Bottom)
}
