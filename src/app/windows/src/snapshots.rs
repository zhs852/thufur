//! A machine's snapshots, on a page within the machine's: the list, a
//! snapshot of the machine as it is, and what to do with each.
use crate::{
    app::{Pending, Watch, shared},
    cards::card_border,
    dialog::{destructive, paragraph},
    i18n::{tr, tr_f},
    icons::{self, menu_item},
    layout::{breadcrumb, centered_page, command_header, page, secondary},
    model::Operation,
    shell,
};
use std::rc::Rc;
use thufur_manager::{Request, SnapshotView, session::Status};
use uuid::Uuid;
use windows_reactor::*;

const RENAME: &str = "rename";
const DELETE: &str = "delete";

#[derive(Clone, PartialEq)]
pub struct Input {
    pub machine: Uuid,
    /// The machine's name, the page this one is within.
    pub parent: String,
    pub narrow: bool,
    pub on_back: Callback<()>,
}

#[derive(Clone)]
pub struct Entry {
    id: Uuid,
    name: String,
    time: String,
    picture: Option<EncodedImage>,
}

#[derive(Clone)]
pub enum Question {
    /// The name of a new snapshot, or another one for `id`.
    Name {
        id: Option<Uuid>,
        name: String,
    },
    Restore {
        id: Uuid,
        name: String,
    },
    Delete {
        id: Uuid,
        name: String,
    },
}

#[derive(Clone)]
pub enum Message {
    State,
    Loaded(Result<Vec<Entry>, String>),
    Create,
    Ask(Question),
    Name(String),
    Answered(ContentDialogResult),
    Nothing,
}

pub struct Snapshots {
    machine: Uuid,
    /// None until they were read.
    entries: Option<Vec<Entry>>,
    question: Option<Question>,
    /// Whether a change was sent, after which the list is read again.
    changing: bool,
    pending: Pending,
    _watch: Watch,
}

fn read(id: Uuid) -> Result<Vec<Entry>, String> {
    let answer = shared().manager.request(Request::Snapshots { id })?;
    let views: Vec<SnapshotView> = serde_json::from_value(answer).map_err(|e| e.to_string())?;
    let entries = views.into_iter().map(|view| Entry {
        id: view.snapshot.id,
        name: view.snapshot.name,
        time: shell::local_time(view.snapshot.created as f64).unwrap_or_default(),
        picture: (view.preview)
            .and_then(|path| std::fs::read(path).ok())
            .map(EncodedImage::new),
    });
    Ok(entries.collect())
}

impl Snapshots {
    fn load(&self, context: &ComponentContext<Self>) {
        let id = self.machine;
        let _ = context.spawn_background(move |_| Message::Loaded(read(id)));
    }

    fn count(&self) -> usize {
        self.entries.as_ref().map_or(0, Vec::len)
    }

    fn answered(&mut self, result: ContentDialogResult) {
        let Some(question) = self.question.take() else {
            return;
        };
        if result != ContentDialogResult::Primary {
            return;
        }
        let id = self.machine;
        let request = match question {
            Question::Name { id: None, name } => Request::CreateSnapshot { id, name },
            Question::Name {
                id: Some(snapshot),
                name,
            } => Request::RenameSnapshot { id, snapshot, name },
            Question::Restore { id: snapshot, .. } => Request::RestoreSnapshot { id, snapshot },
            Question::Delete { id: snapshot, .. } => Request::DeleteSnapshot { id, snapshot },
        };
        self.changing = true;
        shared().run(Operation::Snapshots, id, request);
    }

    fn row(entry: &Entry, narrow: bool, can_change: bool, context: &ViewContext<Self>) -> View {
        let picture: View = match &entry.picture {
            Some(png) => Image::new()
                .source_data(png.clone())
                .stretch(Stretch::UniformToFill)
                .into(),
            None => FontIcon::new()
                .glyph(icons::POWER)
                .font_size(20.0)
                .opacity(0.7)
                .into(),
        };
        let picture = Border::new()
            .width(96.0)
            .height(60.0)
            .background(ThemeBrush::CardBackground)
            .content(picture);
        let caption = StackPanel::new()
            .grid_column(1)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                TextBlock::new()
                    .text(&entry.name)
                    .text_trimming(TextTrimming::CharacterEllipsis),
                secondary(&entry.time),
            ));
        let (id, name) = (entry.id, entry.name.clone());
        let restore = Button::new()
            .content(tr("Restore"))
            .is_enabled(can_change)
            .on_click(context.message(Message::Ask(Question::Restore {
                id,
                name: name.clone(),
            })));
        let menu = Menu::new(
            [
                menu_item(RENAME, tr("Rename"), can_change),
                menu_item(DELETE, tr("CommandDelete"), can_change),
            ],
            context.callback(move |key: Key| match key.as_str() {
                Some(RENAME) => Message::Ask(Question::Name {
                    id: Some(id),
                    name: name.clone(),
                }),
                Some(DELETE) => Message::Ask(Question::Delete {
                    id,
                    name: name.clone(),
                }),
                _ => Message::Nothing,
            }),
        );
        let commands = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(4.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                restore,
                icons::button(icons::MORE, tr("MoreOptions"))
                    .menu(menu)
                    .tooltip(tr("MoreOptions")),
            ));
        let commands = if narrow {
            commands
                .grid_row(1)
                .grid_column(1)
                .margin(Thickness::new(0.0, 12.0, 0.0, 0.0))
        } else {
            commands.grid_column(2)
        };
        card_border(
            Grid::new()
                .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
                .rows([GridLength::Auto, GridLength::Auto])
                .column_spacing(16.0)
                .children((picture, caption, commands)),
        )
        .into()
    }

    fn dialog(&self, context: &ViewContext<Self>) -> ContentDialog {
        let dialog = match &self.question {
            None => ContentDialog::new(),
            Some(Question::Name { id, name }) => {
                let running =
                    (shared().view(self.machine)).is_some_and(|view| view.state.status.active());
                let (title, action) = match id {
                    None => (tr("CreateSnapshot"), tr("Create")),
                    Some(_) => (tr("RenameSnapshot"), tr("Rename")),
                };
                let field = TextBox::new()
                    .header(tr("Name"))
                    .text(name)
                    .on_text_changed(
                        context.callback(|text: Rc<str>| Message::Name(text.to_string())),
                    );
                let mut content: Vec<View> = vec![field.into()];
                if id.is_none() && running {
                    content.push(paragraph(tr("SnapshotOfRunning")).into());
                }
                ContentDialog::new()
                    .title(title)
                    .content(StackPanel::new().spacing(12.0).children(content))
                    .primary_button_text(action)
                    .close_button_text(tr("Cancel"))
                    .is_primary_button_enabled(!name.trim().is_empty())
                    .default_button(ContentDialogButton::Primary)
            }
            Some(Question::Restore { name, .. }) => destructive(
                tr_f("ConfirmRestoreTitle", &[("name", name)]),
                tr("ConfirmRestore"),
                tr("Restore"),
            ),
            Some(Question::Delete { name, .. }) => destructive(
                tr_f("ConfirmDeleteTitle", &[("name", name)]),
                tr("ConfirmDeleteSnapshot"),
                tr("CommandDelete"),
            ),
        };
        dialog
            .is_open(self.question.is_some())
            .on_closed(context.callback(Message::Answered))
    }
}

impl Component for Snapshots {
    type Input = Input;
    type Message = Message;

    fn create(input: &Input, context: &ComponentContext<Self>) -> Self {
        let pending = Pending::default();
        let watch = shared().watch(pending.notify(&context.completion(), Message::State), None);
        let snapshots = Self {
            machine: input.machine,
            entries: None,
            question: None,
            changing: false,
            pending,
            _watch: watch,
        };
        snapshots.load(context);
        snapshots
    }

    fn update(&mut self, message: Message, context: &ComponentContext<Self>) {
        let status = shared().view(self.machine).map(|view| view.state.status);
        match message {
            Message::State => {
                self.pending.taken();
                if self.changing && shared().operation(self.machine).is_none() {
                    self.changing = false;
                    self.load(context);
                }
            }
            Message::Loaded(Ok(entries)) => self.entries = Some(entries),
            Message::Loaded(Err(error)) => {
                self.entries.get_or_insert_default();
                shared().alert(error);
            }
            Message::Create if status == Some(Status::Saved) => {
                shared().alert(tr("SnapshotNeedsNoState").into());
            }
            Message::Create => {
                let number = (self.count() + 1).to_string();
                self.question = Some(Question::Name {
                    id: None,
                    name: tr_f("SnapshotName", &[("number", &number)]),
                });
            }
            Message::Ask(Question::Restore { .. }) if status != Some(Status::Stopped) => {
                shared().alert(match status {
                    Some(Status::Saved) => tr("SnapshotNeedsNoState").into(),
                    _ => tr("SnapshotNeedsShutDown").into(),
                });
            }
            Message::Ask(question) => self.question = Some(question),
            Message::Name(text) => {
                if let Some(Question::Name { name, .. }) = &mut self.question {
                    *name = text;
                }
            }
            Message::Answered(result) => self.answered(result),
            Message::Nothing => {}
        }
    }

    fn view(&self, input: &Input, context: &mut ViewContext<Self>) -> View {
        let view = shared().view(self.machine);
        let can_change =
            (view.as_ref()).is_some_and(|view| shared().can(Operation::Snapshots, view));
        let can_create = can_change && view.is_some_and(|view| view.can_take_snapshot());
        let working = shared().operation(self.machine) == Some(Operation::Snapshots);
        let mut commands: Vec<View> = Vec::new();
        if working {
            commands.push(
                ProgressRing::new()
                    .is_active(true)
                    .width(20.0)
                    .height(20.0)
                    .into(),
            );
        }
        commands.push(
            Button::new()
                .style(ButtonStyle::Accent)
                .content(tr("Create"))
                .is_enabled(can_create)
                .on_click(context.message(Message::Create))
                .into(),
        );
        let commands = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(12.0)
            .children(commands);
        let title = breadcrumb(
            input.narrow,
            &input.parent,
            tr("Snapshots"),
            input.on_back.clone(),
        );
        let header = command_header(input.narrow, title, commands);
        let page = match self.entries.as_deref() {
            Some(entries @ [_, ..]) => {
                let rows: Vec<_> = (entries.iter())
                    .map(|entry| {
                        let row = Self::row(entry, input.narrow, can_change, context);
                        KeyedView::new(entry.id.to_string(), row)
                    })
                    .collect();
                let rows = StackPanel::new().spacing(4.0).keyed_children(rows);
                page(input.narrow, header, vec![rows.into()])
            }
            entries => {
                let content: View = if entries.is_none() {
                    ProgressRing::new().is_active(true).into()
                } else {
                    TextBlock::new().text(tr("NoSnapshots")).into()
                };
                centered_page(input.narrow, header, content)
            }
        };
        Grid::new()
            .children((page, Border::new().content_dialog(self.dialog(context))))
            .into()
    }
}
