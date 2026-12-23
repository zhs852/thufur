//! What can be done with a library item, as the actions its menus and
//! buttons name: `machine.NAME` for a machine, `package.NAME` for a package
//! that could not be read. A group reads the item's state when it is made,
//! and the operation checks it again when it runs.
use crate::{app::App, i18n::gettext, model::Operation, snapshots::Snapshots};
use gtk::{gio, prelude::*};
use std::{path::Path, rc::Rc};
use thufur_manager::{MachineView, UnavailableMachine, session::Status};

pub fn machine(app: &Rc<App>, view: &MachineView) -> gio::SimpleActionGroup {
    let id = view.machine.config.id;
    let status = view.state.status;
    let unavailable = app.unavailable(view);
    let can_pause = matches!(status, Status::Running | Status::Paused) && !unavailable;
    let stopped = !status.active() && !unavailable;
    let group = gio::SimpleActionGroup::new();
    let add = |name: &str, enabled: bool, run: Run| add(&group, app, name, enabled, run);
    let perform = |operation: Operation| -> Run { Box::new(move |app| app.perform(operation, id)) };
    let confirm =
        |operation: Operation| -> Run { Box::new(move |app| app.library.confirm(operation, id)) };
    add(
        "open",
        status.active(),
        Box::new(move |app| app.console(id)),
    );
    add(
        "start",
        status == Status::Stopped && !unavailable,
        perform(Operation::Start),
    );
    add(
        "restore",
        status == Status::Saved && !unavailable,
        perform(Operation::Restore),
    );
    add(
        "discard-state",
        status == Status::Saved && !unavailable,
        confirm(Operation::DiscardState),
    );
    add(
        "shut-down",
        status.active() && !matches!(status, Status::Saving | Status::Stopping) && !unavailable,
        perform(Operation::Stop),
    );
    add(
        "force-stop",
        app.can_force_stop(view),
        confirm(Operation::ForceStop),
    );
    add("reset", can_pause, confirm(Operation::Reset));
    add(
        "pause",
        status == Status::Running && !unavailable,
        perform(Operation::Pause),
    );
    add(
        "resume",
        status == Status::Paused && !unavailable,
        perform(Operation::Resume),
    );
    add("save-state", can_pause, perform(Operation::SaveState));
    add(
        "settings",
        status == Status::Stopped && !unavailable,
        Box::new(move |app| crate::editor::Editor::edit(app, id)),
    );
    let path = view.machine.path.clone();
    add(
        "show-in-files",
        true,
        Box::new(move |app| app.library.show_in_files(&path)),
    );
    add(
        "snapshots",
        true,
        Box::new(move |app| Snapshots::present(app, id, &app.library.parent())),
    );
    add("logs", true, Box::new(move |app| app.logs(Some(id))));
    add("duplicate", stopped, Box::new(move |app| app.duplicate(id)));
    add(
        "move-to",
        stopped,
        Box::new(move |app| app.library.choose_destination(id)),
    );
    add(
        "move-to-library",
        stopped && view.linked,
        Box::new(move |app| app.move_to(id, None)),
    );
    add(
        "remove-from-library",
        stopped && view.linked,
        Box::new(move |app| app.unlink(id)),
    );
    add("trash", stopped, confirm(Operation::Trash));
    add(
        "cancel",
        app.can_cancel(id),
        Box::new(move |app| app.cancel(id)),
    );
    add("dismiss", true, Box::new(move |app| app.dismiss(id)));
    group
}

pub fn package(app: &Rc<App>, package: &UnavailableMachine) -> gio::SimpleActionGroup {
    let group = gio::SimpleActionGroup::new();
    let add = |name: &str, enabled: bool, run: Run| add(&group, app, name, enabled, run);
    let path = package.path.clone();
    add(
        "show-in-files",
        exists(&path),
        Box::new(move |app| app.library.show_in_files(&path)),
    );
    let id = package.id;
    add(
        "remove-from-library",
        id.is_some(),
        Box::new(move |app| {
            if let Some(id) = id {
                app.unlink(id);
            }
        }),
    );
    let path = package.path.clone();
    add(
        "reload",
        true,
        Box::new(move |app| app.reload(path.clone())),
    );
    group
}

/// A machine's menu, in the sections GNOME's file managers use: running
/// it, finding it, copying and moving it, then taking it away, as the
/// list's context menu offers it. The machine's page leaves out what its
/// own buttons do and keeps the file actions to that context menu, as the
/// macOS app does.
pub fn machine_menu(view: &MachineView, page: bool) -> gio::Menu {
    let menu = gio::Menu::new();
    let status = view.state.status;
    let mut run = Vec::new();
    match status {
        Status::Stopped if !page => run.push((gettext("_Start"), "machine.start")),
        Status::Saved => {
            if !page {
                run.push((gettext("_Restore"), "machine.restore"));
            }
            run.push((gettext("_Discard Saved State…"), "machine.discard-state"));
        }
        Status::Stopped => {}
        _ => {
            if !page {
                run.push((gettext("_Open"), "machine.open"));
            }
            match status {
                Status::Running => run.push((gettext("_Pause"), "machine.pause")),
                Status::Paused if !page => run.push((gettext("Res_ume"), "machine.resume")),
                _ => {}
            }
            if matches!(status, Status::Running | Status::Paused) {
                run.push((gettext("_Save State"), "machine.save-state"));
            }
            run.push((gettext("Shut _Down"), "machine.shut-down"));
            run.push((gettext("_Force Shut Down…"), "machine.force-stop"));
            run.push((gettext("_Reset…"), "machine.reset"));
        }
    }
    if !run.is_empty() {
        menu.append_section(None, &items(&run));
    }
    if page {
        menu.append_section(
            None,
            &items(&[
                (gettext("Settin_gs"), "machine.settings"),
                (gettext("S_napshots"), "machine.snapshots"),
                (gettext("Show _Logs"), "machine.logs"),
            ]),
        );
        return menu;
    }
    menu.append_section(
        None,
        &items(&[
            (gettext("Settin_gs"), "machine.settings"),
            (gettext("S_napshots"), "machine.snapshots"),
            (gettext("Show in _Files"), "machine.show-in-files"),
            (gettext("Show _Logs"), "machine.logs"),
        ]),
    );
    let mut copies = vec![
        (gettext("Dupl_icate"), "machine.duplicate"),
        (gettext("_Move to…"), "machine.move-to"),
    ];
    let mut removals = vec![(gettext("Move to _Trash…"), "machine.trash")];
    if view.linked {
        copies.push((gettext("Move to _Library"), "machine.move-to-library"));
        removals.insert(
            0,
            (
                gettext("Remove from Li_brary"),
                "machine.remove-from-library",
            ),
        );
    }
    menu.append_section(None, &items(&copies));
    menu.append_section(None, &items(&removals));
    menu
}

/// A running machine's Power submenu in its console, ordered as the macOS
/// app's.
pub fn power_menu(view: &MachineView) -> gio::Menu {
    let menu = gio::Menu::new();
    let mut run = Vec::new();
    match view.state.status {
        Status::Running => run.push((gettext("_Pause"), "machine.pause")),
        Status::Paused => run.push((gettext("Res_ume"), "machine.resume")),
        _ => {}
    }
    run.push((gettext("_Save State"), "machine.save-state"));
    menu.append_section(None, &items(&run));
    menu.append_section(
        None,
        &items(&[
            (gettext("Shut _Down"), "machine.shut-down"),
            (gettext("_Force Shut Down…"), "machine.force-stop"),
        ]),
    );
    menu.append_section(None, &items(&[(gettext("_Reset…"), "machine.reset")]));
    menu
}

pub fn package_menu() -> gio::Menu {
    items(&[
        (gettext("Show in _Files"), "package.show-in-files"),
        (
            gettext("Remove from Li_brary"),
            "package.remove-from-library",
        ),
    ])
}

/// What an action does, with the app it runs on.
type Run = Box<dyn Fn(&Rc<App>)>;

fn add(group: &gio::SimpleActionGroup, app: &Rc<App>, name: &str, enabled: bool, run: Run) {
    let action = gio::SimpleAction::new(name, None);
    action.set_enabled(enabled);
    let app = Rc::downgrade(app);
    action.connect_activate(move |_, _| {
        if let Some(app) = app.upgrade() {
            run(&app);
        }
    });
    group.add_action(&action);
}

fn items(items: &[(&str, &str)]) -> gio::Menu {
    let menu = gio::Menu::new();
    for (label, action) in items {
        menu.append(Some(label), Some(action));
    }
    menu
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}
