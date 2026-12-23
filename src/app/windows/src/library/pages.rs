use super::{Detail, Item, Library, Message, NEW, SETTINGS, commands::commands};
use crate::{
    app::shared,
    cards,
    editor::{self, Editor},
    i18n::{tr, tr_f},
    icons::{self, COMPUTER, WARNING},
    layout::{breadcrumb, command_header, enter, monospace, page, page_header, secondary},
    logs::{self, Logs},
    model::{self, Operation},
    snapshots::{self, Snapshots},
};
use std::{path::Path, rc::Rc};
use thufur_manager::{
    MachineView, UnavailableMachine,
    config::{Guest, Medium, Protocol},
    session::Status,
};
use thufur_platform::plain_path;
use uuid::Uuid;
use windows_reactor::*;

impl Library {
    pub(super) fn navigation(&self, context: &ViewContext<Self>) -> NavigationView {
        let settings = NavigationViewItem::new()
            .tag(SETTINGS)
            .icon(Icon::symbol(Symbol::Setting))
            .content(tr("Settings"))
            .is_selected(self.selected == Some(Item::Settings))
            .selects_on_invoked(true);
        let new = NavigationViewItem::new()
            .tag(NEW)
            .icon(Icon::symbol(Symbol::Add))
            .content(tr("CommandNew"))
            .is_selected(self.selected == Some(Item::New))
            .selects_on_invoked(true)
            .tooltip(format!("{} (Ctrl+N)", tr("CommandNew")));
        let mut key = self.selected.as_ref().map_or_else(String::new, tag);
        if self.is_within() {
            key.push_str(":within");
        }
        let navigation = NavigationView::new()
            .pane_display_mode(NavigationViewPaneDisplayMode::Auto)
            .is_pane_toggle_button_visible(false)
            .is_back_button_visible(NavigationViewBackButtonVisible::Collapsed)
            .is_settings_visible(false)
            .always_show_header(false)
            .open_pane_length(280.0)
            .on_is_pane_open_changed(context.callback(Message::PaneOpen))
            .on_display_mode_changed(context.callback(Message::DisplayMode))
            .keyed_menu_items(self.navigation_items(context))
            .footer_menu_items((new, settings))
            .on_selected_tag_changed(
                context.callback(|tag: Option<Rc<str>>| {
                    Message::Select(tag.map(|tag| tag.to_string()))
                }),
            )
            .content(
                Grid::new()
                    .keyed_children([keyed(key, enter(Some(self.entrance), self.page(context)))]),
            );
        if self.pane_toggled {
            navigation.is_pane_open(self.pane_open)
        } else {
            navigation
        }
    }

    fn navigation_items(&self, context: &ViewContext<Self>) -> Vec<KeyedView> {
        let selected = self.selected.as_ref().map(tag);
        self.items()
            .into_iter()
            .enumerate()
            .map(|(place, item)| {
                let key = tag(&item);
                let entry = NavigationViewItem::new()
                    .tag(&key)
                    .is_selected(selected.as_ref() == Some(&key))
                    .selects_on_invoked(true);
                let entry: View = match &item {
                    Item::Machine(id) => match self.machine(*id) {
                        Some(view) => {
                            let entry = entry.automation_name(&view.machine.config.name);
                            let mut content = vec![View::from(
                                TextBlock::new()
                                    .text(&view.machine.config.name)
                                    .text_trimming(TextTrimming::CharacterEllipsis),
                            )];
                            content.extend(status_dot(view).map(|dot| {
                                View::from(
                                    dot.grid_column(1)
                                        .margin(Thickness::new(0.0, 0.0, 4.0, 0.0)),
                                )
                            }));
                            entry
                                .icon(Icon::font(guest_icon(view)))
                                .content(grip(*id, content, context))
                                .tooltip(model::state(view))
                        }
                        None => entry.icon(Icon::font(COMPUTER)).into(),
                    },
                    Item::Package(_) => entry
                        .icon(Icon::font(WARNING))
                        .content(self.name(&item).unwrap_or_default())
                        .into(),
                    Item::New | Item::Settings => entry.into(),
                };
                // WinUI drops the mark and the focus of an item that moves, so
                // each place keeps its item and only what it shows changes.
                KeyedView::new(place.to_string(), entry)
            })
            .collect()
    }

    pub fn page(&self, context: &ViewContext<Self>) -> View {
        if let Some(detail) = &self.detail {
            return self.detail_page(detail, context);
        }
        if self.selected == Some(Item::Settings) {
            return self.settings_page(context);
        }
        if let Some((item, (subject, kept))) = self.open_editor() {
            return View::component::<Editor>(editor::Input {
                subject: subject.clone(),
                narrow: self.narrow(),
                kept: kept.clone(),
                on_close: context.message(Message::Closed(item.clone())),
            });
        }
        if let Some(view) = self.selected_machine() {
            return self.machine_page(view, context);
        }
        if let Some(package) = self.selected_package() {
            let mut buttons = vec![
                Button::new()
                    .style(ButtonStyle::Accent)
                    .content(tr("CommandTryAgain"))
                    .on_click(context.message(Message::TryAgain))
                    .into(),
            ];
            if package.id.is_some() {
                buttons.push(
                    Button::new()
                        .content(tr("CommandRemove"))
                        .on_click(context.message(Message::Remove))
                        .into(),
                );
            }
            buttons.push(
                Button::new()
                    .content(tr("CommandShowLocation"))
                    .on_click(context.message(Message::Show))
                    .into(),
            );
            return page(
                self.narrow(),
                page_header(&package_name(package)),
                vec![
                    InfoBar::new()
                        .title(tr("Unavailable"))
                        .message(&package.error)
                        .severity(InfoBarSeverity::Warning)
                        .is_closable(false)
                        .is_open(true)
                        .into(),
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(8.0)
                        .children(buttons)
                        .into(),
                ],
            );
        }
        self.new_page(context)
    }

    fn detail_page(&self, detail: &Detail, context: &ViewContext<Self>) -> View {
        let narrow = self.narrow();
        let back = context.message(Message::Back);
        let (title, text) = match detail {
            Detail::Snapshots => {
                let Some(view) = self.selected_machine() else {
                    return Border::new().into();
                };
                let config = &view.machine.config;
                return View::component::<Snapshots>(snapshots::Input {
                    machine: config.id,
                    parent: config.name.clone(),
                    narrow,
                    on_back: back,
                });
            }
            Detail::Logs => {
                let config = self.selected_machine().map(|view| &view.machine.config);
                return View::component::<Logs>(logs::Input {
                    machine: config.map(|config| config.id),
                    parent: config.map_or(tr("Settings"), |config| &config.name).into(),
                    narrow,
                    search: self.logs_search.clone(),
                    on_back: back,
                });
            }
            Detail::Licenses(text) => (tr("Licenses"), monospace(text)),
            Detail::PrivacyPolicy => {
                let text = include_str!("../../../PrivacyPolicy.txt");
                (tr("PrivacyPolicy"), TextBlock::new().text(text))
            }
        };
        let text = (text.text_wrapping(TextWrapping::Wrap)).is_text_selection_enabled(true);
        let header = breadcrumb(narrow, tr("Settings"), title, back);
        page(narrow, header, vec![text.into()])
    }

    /// The ways to add a machine.
    fn new_page(&self, context: &ViewContext<Self>) -> View {
        let links = (
            cards::link(
                icons::DISC,
                tr("QuickSetup"),
                &tr_f("QuickSetupDescription", &[]),
            )
            .on_click(context.message(Message::Quick)),
            cards::link(
                icons::SETTINGS,
                tr("CustomSetup"),
                tr("CustomSetupDescription"),
            )
            .on_click(context.message(Message::Custom)),
            cards::section(tr("ExistingVirtualMachine"), false),
            cards::link(icons::OPEN, tr("OpenTitle"), tr("OpenDescription"))
                .on_click(context.message(Message::Open))
                .tooltip(format!("{} (Ctrl+O)", tr("OpenTitle"))),
        );
        let mut children = usb_left(context);
        children.push(StackPanel::new().spacing(4.0).children(links).into());
        page(
            self.narrow(),
            page_header(tr("NewVirtualMachine")),
            children,
        )
    }

    fn machine_page(&self, view: &MachineView, context: &ViewContext<Self>) -> View {
        let config = &view.machine.config;
        let id = config.id;
        let failure = shared().failure(view);
        let title = StackPanel::new().children((
            page_header(&config.name),
            secondary(&model::state(view)).font_size(14.0),
        ));
        let header = command_header(self.narrow(), title, commands(view, context));
        let mut children = vec![
            InfoBar::new()
                .title(tr("ErrorTitle"))
                .message(failure.as_deref().unwrap_or_default())
                .severity(InfoBarSeverity::Error)
                .is_open(failure.is_some())
                .on_closed(context.message(Message::Dismiss(id)))
                .into(),
            InfoBar::new()
                .title(tr("ObstacleTitle"))
                .message(view.obstacle.map_or_else(String::new, model::obstacle))
                .severity(InfoBarSeverity::Warning)
                .is_closable(false)
                .is_open(view.obstacle.is_some())
                .into(),
        ];
        children.extend(usb_left(context));
        children.extend(self.copy_view(view, context));
        children.extend(self.still_view(view.state.status));
        children.push(StackPanel::new().spacing(4.0).children(groups(view)).into());
        page(self.narrow(), header, children)
    }

    /// A copy's progress, which a button stops.
    fn copy_view(&self, view: &MachineView, context: &ViewContext<Self>) -> Option<View> {
        let id = view.machine.config.id;
        let activity = (shared().operation(id))
            .filter(|operation| operation.transfers())
            .and_then(Operation::activity)?;
        let progress = (self.listing.transfers.get(&id)).filter(|progress| progress.total > 0);
        let bar = ProgressBar::new()
            .is_indeterminate(progress.is_none())
            .value(progress.map_or(0.0, |p| p.done as f64 * 100.0 / p.total as f64));
        let text = StackPanel::new()
            .spacing(8.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((TextBlock::new().text(activity), bar));
        let cancel = Button::new()
            .content(tr("Cancel"))
            .is_enabled(shared().can_cancel(id))
            .on_click(context.message(Message::CancelCopy(id)))
            .grid_column(1);
        Some(
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .column_spacing(16.0)
                .margin(Thickness::new(0.0, 0.0, 0.0, 8.0))
                .children((text, cancel))
                .into(),
        )
    }
}

/// The devices that no machine gave back to this PC.
fn usb_left(context: &ViewContext<Library>) -> Vec<View> {
    let left = shared().usb_left.lock().unwrap();
    let views = left.iter().flat_map(|device| {
        [
            InfoBar::new()
                .title(tr_f("UsbLeft", &[("name", &device.name)]))
                .message(tr("UsbLeftDescription"))
                .severity(InfoBarSeverity::Warning)
                .is_closable(false)
                .is_open(true)
                .into(),
            Button::new()
                .content(tr("UsbRestore"))
                .on_click(context.message(Message::RestoreUsb(device.clone())))
                .into(),
        ]
    });
    views.collect()
}

fn guest_icon(view: &MachineView) -> &'static str {
    match view.machine.config.guest.kind {
        Guest::BlackBerry10 => icons::PHONE,
        _ => COMPUTER,
    }
}

pub(super) fn tag(item: &Item) -> String {
    match item {
        Item::Machine(id) => id.to_string(),
        Item::Package(path) => format!("package:{}", path.display()),
        Item::New => NEW.into(),
        Item::Settings => SETTINGS.into(),
    }
}

/// An item's content, which reaches under its icon so that the pointer takes
/// the item anywhere.
fn grip(id: Uuid, content: Vec<View>, context: &ViewContext<Library>) -> Border {
    const ICON: f64 = 44.0;
    Border::new()
        .background(Color::transparent())
        .margin(Thickness::new(-ICON, 0.0, 0.0, 0.0))
        .padding(Thickness::new(ICON, 8.0, 0.0, 8.0))
        .on_pointer_pressed(context.callback(move |info: PointerEventInfo| Message::Grab(id, info)))
        .content(
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .column_spacing(8.0)
                .children(content),
        )
}

/// Fixed tones that read on both themes, since windows-reactor 0.101 exposes
/// no system status brushes.
fn status_dot(view: &MachineView) -> Option<Ellipse> {
    let color = match view.state.status {
        Status::Paused | Status::Saved => Color::rgb(0xc1, 0x9c, 0x00),
        _ if shared().agent(view.machine.config.id).is_some() => Color::rgb(0x00, 0x78, 0xd4),
        Status::Running => Color::rgb(0x13, 0xa1, 0x0e),
        Status::Starting | Status::Saving | Status::Stopping => Color::rgb(0x8a, 0x8a, 0x8a),
        Status::Stopped if shared().failure(view).is_some() => Color::rgb(0xd1, 0x34, 0x38),
        Status::Stopped => return None,
    };
    Some(
        Ellipse::new()
            .width(8.0)
            .height(8.0)
            .vertical_alignment(VerticalAlignment::Center)
            .fill(color),
    )
}

fn groups(view: &MachineView) -> Vec<View> {
    let config = &view.machine.config;
    let state = &view.state;
    let mut groups = Vec::new();
    let (thufur, vmware) = (state.tools.as_ref(), state.vmware_tools.as_ref());
    if thufur.is_some() || vmware.is_some() {
        let tools = thufur
            .map(|tools| format!("Thufur Tools {}", tools.version))
            .or(vmware.and_then(|tools| tools.description.clone()));
        groups.extend(group(
            icons::SESSION,
            tr("Session"),
            [
                (
                    tr("FactOperatingSystem"),
                    (thufur.map(|tools| tools.system.clone()))
                        .or(vmware.and_then(|tools| tools.system.clone())),
                ),
                (
                    tr("FactComputerName"),
                    (thufur.and_then(|tools| tools.host_name.clone()))
                        .or(vmware.and_then(|tools| tools.host_name.clone())),
                ),
                (tr("FactIpAddress"), view.state.address().cloned()),
                (tr("FactTools"), tools),
            ],
        ));
    }
    let hardware = &config.hardware;
    groups.extend(group(
        icons::PROCESSOR,
        tr("Hardware"),
        [
            (
                tr("FactOperatingSystem"),
                Some(model::guest(config.guest.kind).to_owned()),
            ),
            (
                tr("FactProcessors"),
                Some(tr_f(
                    "FactProcessorsValue",
                    &[
                        ("count", &hardware.cpus.to_string()),
                        ("architecture", model::architecture(hardware.architecture)),
                    ],
                )),
            ),
            (tr("FactMemory"), Some(model::memory(hardware.memory))),
            (
                tr("FactNetwork"),
                (config.network.enabled).then(|| model::network(config.network.mode).to_owned()),
            ),
        ],
    ));
    let location = plain_path(&view.machine.path).display().to_string();
    let media = config.storage.media().map(|medium| {
        let title = match medium {
            Medium::Disk(_) => tr("FactDisk"),
            Medium::Optical(_) => tr("FactDvdDrive"),
            Medium::Floppy(_) => tr("FactFloppyDrive"),
        };
        (title, Some(medium.name().to_owned()))
    });
    groups.extend(group(
        icons::STORAGE,
        tr("Storage"),
        std::iter::once((tr("FactLocation"), Some(location))).chain(media),
    ));
    groups.extend(group(
        icons::USB,
        tr("UsbDevices"),
        (state.usb.iter()).map(|device| (device.name.as_str(), Some(String::new()))),
    ));
    groups.extend(group(
        icons::NETWORK,
        tr("Ports"),
        state.ports.iter().map(|port| {
            let protocol = match port.protocol {
                Protocol::Tcp => "TCP",
                Protocol::Udp => "UDP",
            };
            let port_value = tr_f("PortValue", &[("port", &port.guest_port.to_string())]);
            (
                format!("{protocol} 127.0.0.1:{}", port.host_port),
                Some(port_value),
            )
        }),
    ));
    groups
}

fn group<S: AsRef<str>>(
    icon: &str,
    title: &str,
    rows: impl IntoIterator<Item = (S, Option<String>)>,
) -> Option<View> {
    let rows: Vec<_> = (rows.into_iter())
        .filter_map(|(label, value)| Some((label, value?)))
        .collect();
    if rows.is_empty() {
        return None;
    }
    let count = rows.len();
    let cells = rows.into_iter().enumerate().map(|(index, (label, value))| {
        let row = index as i32;
        if value.is_empty() {
            return vec![View::from(
                TextBlock::new()
                    .text(label.as_ref())
                    .grid_row(row)
                    .grid_column_span(2),
            )];
        }
        vec![
            TextBlock::new()
                .text(label.as_ref())
                .opacity(0.7)
                .grid_row(row)
                .into(),
            TextBlock::new()
                .text(value)
                .text_wrapping(TextWrapping::Wrap)
                .is_text_selection_enabled(true)
                .grid_row(row)
                .grid_column(1)
                .into(),
        ]
    });
    let grid = Grid::new()
        .columns([GridLength::Auto, GridLength::STAR])
        .rows(std::iter::repeat_n(GridLength::Auto, count))
        .column_spacing(24.0)
        .row_spacing(8.0)
        .children(cells.flatten().collect::<Vec<_>>());
    let header = Grid::new()
        .columns([GridLength::Auto, GridLength::STAR])
        .column_spacing(16.0)
        .margin(Thickness::new(0.0, 12.0, 0.0, 12.0))
        .children((
            FontIcon::new()
                .glyph(icon)
                .font_size(20.0)
                .vertical_alignment(VerticalAlignment::Center),
            TextBlock::new()
                .text(title)
                .grid_column(1)
                .vertical_alignment(VerticalAlignment::Center),
        ));
    Some(
        Expander::new()
            .is_expanded(true)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .horizontal_content_alignment(HorizontalAlignment::Stretch)
            .header(header)
            .content(grid)
            .into(),
    )
}

pub(super) fn package_name(package: &UnavailableMachine) -> String {
    let name = package.path.file_stem().unwrap_or(package.path.as_os_str());
    Path::new(name).display().to_string()
}
