use super::{Detail, Item, Library, Message};
use crate::{
    app::{identity, shared},
    console::Console,
    i18n::tr,
    icons::{self, PAUSE, POWER, SAVE, menu_item},
    model::{self, Operation},
    pick, shell,
};
use std::path::PathBuf;
use thufur_manager::{MachineView, Request, Resolution, draft::INSTALLERS, session::Status};
use uuid::Uuid;
use windows_reactor::*;

const VK_UP: u32 = 0x26;
const VK_DOWN: u32 = 0x28;

const CONNECT: &str = "connect";
const SNAPSHOTS: &str = "snapshots";
const SHOW: &str = "show";
const LOGS: &str = "logs";
const DUPLICATE: &str = "duplicate";
const MOVE: &str = "move-to";
const MOVE_TO_LIBRARY: &str = "move-to-library";
const REMOVE: &str = "remove";

impl Library {
    pub(super) fn open(&self, context: &ComponentContext<Self>) {
        let _ = context
            .run_window(|window| Message::Picked(pick::folder(window.as_raw(), tr("OpenTitle"))));
    }

    /// Opens the packages dropped on the window, or else sets up a machine
    /// from an image.
    pub(super) fn dropped(&mut self, paths: Vec<PathBuf>, context: &ComponentContext<Self>) {
        let is = |path: &PathBuf, kinds: &[&str]| {
            let kind = path.extension().and_then(|kind| kind.to_str());
            kind.is_some_and(|kind| kinds.iter().any(|k| k.eq_ignore_ascii_case(kind)))
        };
        let image = paths.iter().find(|path| is(path, INSTALLERS));
        if let Some(image) = image.filter(|_| !paths.iter().any(|p| is(p, &["thufur"]))) {
            self.show_item(Item::New, context);
            if self.selected == Some(Item::New) && !self.editors.contains_key(&Item::New) {
                let _ = context
                    .sender()
                    .send(Message::Installer(Some(image.clone())));
            }
            return;
        }
        for path in paths {
            open(path, None, context);
        }
    }

    pub(super) fn resolve(
        &mut self,
        result: ContentDialogResult,
        context: &ComponentContext<Self>,
    ) {
        let resolution = match result {
            ContentDialogResult::Primary => Some(Resolution::Replace),
            ContentDialogResult::Secondary => Some(Resolution::Copy),
            _ => None,
        };
        if let (Some(path), Some(_)) = (self.resolving.take(), resolution) {
            open(path, resolution, context);
        }
    }

    pub(super) fn choose_installer(&self, context: &ComponentContext<Self>) {
        let _ = context.run_window(|window| {
            let files = pick::files(
                window.as_raw(),
                tr("QuickSetup"),
                (tr("InstallationImages"), INSTALLERS),
                false,
            );
            Message::Installer(files.into_iter().next())
        });
    }

    pub(super) fn choose_destination(&self, context: &ComponentContext<Self>) {
        if let Some(view) = self.selected_machine() {
            let id = view.machine.config.id;
            let _ = context.run_window(move |window| {
                Message::MoveInto(id, pick::folder(window.as_raw(), tr("MoveTitle")))
            });
        }
    }

    pub(super) fn show(&self) {
        let path = (self
            .selected_machine()
            .map(|view| view.machine.path.clone()))
        .or_else(|| self.selected_package().map(|package| package.path.clone()));
        if let Some(path) = path {
            shell::show_in_explorer(&path);
        }
    }

    pub(super) fn reload(&self, remove: bool, context: &ComponentContext<Self>) {
        let request = if let Some(package) = self.selected_package() {
            match package.id {
                Some(id) if remove => Request::Unlink { id },
                _ => Request::Reload {
                    path: package.path.clone(),
                },
            }
        } else if let Some(view) = self.selected_machine().filter(|_| remove) {
            Request::Unlink {
                id: view.machine.config.id,
            }
        } else {
            return;
        };
        let _ = context
            .spawn_background(move |_| Message::Done(shared().manager.request(request).map(drop)));
    }

    pub(super) fn connect(&self, context: &ComponentContext<Self>) {
        if let Some(view) = self.selected_machine() {
            connect(view.machine.config.id, context);
        }
    }

    pub(super) fn perform(&mut self, operation: Operation, context: &ComponentContext<Self>) {
        let Some(view) = self.selected_machine() else {
            return;
        };
        let id = view.machine.config.id;
        if operation == Operation::Delete {
            self.deleting = Some(id);
        } else if operation == Operation::Duplicate {
            shared().duplicate(id);
        } else if operation == Operation::Move {
            shared().move_to(id, None);
        } else if model::confirmation(operation).is_some() {
            self.confirming = Some((id, operation));
        } else {
            let shows = view.machine.config.graphics.enabled;
            shared().perform(operation, id);
            if shows && matches!(operation, Operation::Start | Operation::Restore) {
                connect(id, context);
            }
        }
    }
}

pub(super) fn connect(id: Uuid, context: &ComponentContext<Library>) {
    shared().show_console(id, || {
        let _ = context.open_window::<Console>(id);
    });
}

pub(super) fn commands(view: &MachineView, context: &ViewContext<Library>) -> StackPanel {
    let status = view.state.status;
    let shows = view.machine.config.graphics.enabled;
    let can = |operation| shared().can(operation, view);
    let starting = Operation::starting(status);
    let mut buttons: Vec<View> = Vec::new();
    let primary = match starting {
        Some(Operation::Resume) => Some((Message::Perform(Operation::Resume), tr("CommandResume"))),
        Some(operation) => Some((Message::Perform(operation), tr("CommandStart"))),
        None if shows => Some((Message::Connect, tr("CommandConnect"))),
        None => None,
    };
    if let Some((message, label)) = primary {
        let enabled = starting.is_none_or(can);
        buttons.push(
            Button::new()
                .style(ButtonStyle::Accent)
                .content(label)
                .is_enabled(enabled)
                .margin(Thickness::new(0.0, 0.0, 8.0, 0.0))
                .on_click(context.message(message))
                .into(),
        );
    }
    let power: Vec<_> = [
        (Operation::ShutDown, tr("CommandShutDown")),
        (Operation::TurnOff, tr("CommandTurnOff")),
        (Operation::Reset, tr("CommandReset")),
    ]
    .into_iter()
    .filter(|(operation, _)| operation.allowed(status))
    .map(|(operation, label)| menu_item(operation.key(), label, can(operation)))
    .collect();
    if !power.is_empty() {
        buttons.push(
            icons::button(POWER, tr("Power"))
                .menu(Menu::new(power, context.callback(menu_command)))
                .tooltip(tr("Power")),
        );
    }
    for (operation, glyph, label) in [
        (Operation::Save, SAVE, tr("CommandSave")),
        (Operation::Pause, PAUSE, tr("CommandPause")),
    ] {
        if operation.allowed(status) {
            buttons.push(
                icons::button(glyph, label)
                    .is_enabled(can(operation))
                    .on_click(context.message(Message::Perform(operation)))
                    .tooltip(label),
            );
        }
    }
    if status == Status::Stopped {
        buttons.push(
            icons::button(icons::SETTINGS, tr("Settings"))
                .is_enabled(can(Operation::Delete))
                .on_click(context.message(Message::Edit))
                .tooltip(tr("Settings")),
        );
    }
    let mut more = Vec::new();
    if starting.is_some() && shows {
        more.push(MenuItem::item(CONNECT, tr("CommandConnect")));
    }
    if Operation::DeleteSavedState.allowed(status) {
        more.push(menu_item(
            Operation::DeleteSavedState.key(),
            tr("CommandDeleteSavedState"),
            can(Operation::DeleteSavedState),
        ));
    }
    more.push(MenuItem::item(SNAPSHOTS, tr("Snapshots")));
    more.push(MenuItem::item(SHOW, tr("CommandShowLocation")));
    more.push(MenuItem::item(LOGS, tr("CommandShowLogs")));
    if Operation::Delete.allowed(status) {
        let free = can(Operation::Delete);
        more.push(MenuItem::separator("copies"));
        more.push(menu_item(DUPLICATE, tr("CommandDuplicate"), free));
        more.push(menu_item(MOVE, tr("CommandMove"), free));
        if view.linked {
            more.push(menu_item(MOVE_TO_LIBRARY, tr("CommandMoveToLibrary"), free));
        }
        more.push(MenuItem::separator("removals"));
        if view.linked {
            more.push(menu_item(REMOVE, tr("CommandRemove"), free));
        }
        more.push(menu_item(
            Operation::Delete.key(),
            tr("CommandDelete"),
            free,
        ));
    }
    buttons.push(
        icons::button(icons::MORE, tr("MoreOptions"))
            .menu(Menu::new(more, context.callback(menu_command)))
            .tooltip(tr("MoreOptions")),
    );
    StackPanel::new()
        .orientation(Orientation::Horizontal)
        .spacing(4.0)
        .children(buttons)
}

fn menu_command(key: Key) -> Message {
    match key.as_str() {
        Some(CONNECT) => Message::Connect,
        Some(SNAPSHOTS) => Message::Detail(Detail::Snapshots),
        Some(SHOW) => Message::Show,
        Some(LOGS) => Message::Detail(Detail::Logs),
        Some(DUPLICATE) => Message::Perform(Operation::Duplicate),
        Some(MOVE) => Message::MoveTo,
        Some(MOVE_TO_LIBRARY) => Message::Perform(Operation::Move),
        Some(REMOVE) => Message::Remove,
        key => key
            .and_then(Operation::from_key)
            .map_or(Message::Nothing, Message::Perform),
    }
}

/// Opens the package at `path` where it is; one with the identity of a
/// machine that is not available asks how first.
pub(super) fn open(
    path: PathBuf,
    resolution: Option<Resolution>,
    context: &ComponentContext<Library>,
) {
    let _ = context.spawn_background(move |_| {
        let request = Request::Open {
            path: path.clone(),
            resolution,
        };
        match shared().manager.request(request) {
            Ok(answer) if answer.get("conflict").is_some() => Message::Conflict(path),
            Ok(answer) => Message::Opened(Ok(identity(&answer))),
            Err(error) => Message::Opened(Err(error)),
        }
    });
}

pub(super) fn shortcuts(sender: LocalSender<Message>) -> RoutedCallback<KeyEventInfo> {
    RoutedCallback::new(move |info: KeyEventInfo| {
        let held = |modifier| info.modifiers.contains(modifier);
        // Alt and Down alone opens a combo box.
        if held(InputModifiers::ALT) && held(InputModifiers::SHIFT) {
            return match info.key.0 {
                VK_UP => sender.send(Message::Move(-1)),
                VK_DOWN => sender.send(Message::Move(1)),
                _ => false,
            };
        }
        if info.modifiers != InputModifiers::CONTROL {
            return false;
        }
        let message = match u8::try_from(info.key.0) {
            Ok(b'N') => Message::New,
            Ok(b'O') => Message::Open,
            Ok(b'F') => Message::FocusSearch,
            _ => return false,
        };
        sender.send(message)
    })
}
