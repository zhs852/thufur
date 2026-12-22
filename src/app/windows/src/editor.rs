//! A machine's settings, or a new machine's, in a page of the library that
//! saves them together, since the manager applies them as one change.
mod dialogs;
mod general;
mod hardware;
mod integration;
mod network;
mod quick;
mod rows;
pub mod storage;

use crate::{
    app::{identity, shared},
    i18n::tr,
    layout::{Entrance, breadcrumb, enter, page, page_side},
    model, sharing,
};
use dialogs::Question;
use std::{
    cell::RefCell, path::PathBuf, rc::Rc, sync::Arc, sync::atomic::Ordering, time::Duration,
};
use thufur_manager::{
    Request,
    config::{Config, Guest},
    draft::{Account, Draft, Presets, Quick},
    storage::images::MediaSelection,
    transfer::CANCELLED,
};
use uuid::Uuid;
use windows_reactor::*;

const PROGRESS: Duration = Duration::from_millis(250);

#[derive(Clone, PartialEq)]
pub enum Subject {
    /// A new machine that installs from this image.
    Quick(PathBuf, MediaSelection),
    /// A new machine with every setting open.
    Custom,
    Machine(Uuid),
}

#[derive(Clone, PartialEq)]
pub struct Input {
    pub subject: Subject,
    pub narrow: bool,
    pub kept: Kept,
    pub on_close: Callback<()>,
}

/// What the editor holds while the library shows another page.
#[derive(Clone, Default)]
pub struct Kept(Rc<RefCell<Option<Box<Editing>>>>);

impl PartialEq for Kept {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

type Change = Arc<dyn Fn(&mut Editor) + Send + Sync>;

#[derive(Clone)]
pub enum Message {
    Loaded(Result<Presets, String>),
    Change(Change),
    Section(Option<Section>),
    Import,
    Importing(Vec<PathBuf>),
    Imported(Vec<PathBuf>, Result<MediaSelection, String>),
    Size(Option<usize>),
    Measured(usize, Result<(u64, u64), String>),
    Remove(usize),
    Port(Option<usize>),
    Share(sharing::Kind),
    Shared(Vec<PathBuf>),
    Answered(ContentDialogResult),
    Save,
    Progress,
    Saved(Result<Option<Uuid>, String>),
    Cancel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Section {
    General,
    Hardware,
    Storage,
    Network,
    Integration,
}

impl Section {
    const ALL: [Self; 5] = [
        Self::General,
        Self::Hardware,
        Self::Storage,
        Self::Network,
        Self::Integration,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::General => tr("General"),
            Self::Hardware => tr("Hardware"),
            Self::Storage => tr("Storage"),
            Self::Network => tr("FactNetwork"),
            Self::Integration => tr("Integration"),
        }
    }
}

struct Editing {
    section: Section,
    entrance: Option<Entrance>,
    presets: Presets,
    draft: Draft,
    /// Quick Setup's choices, which make the draft anew.
    quick: Option<Quick>,
}

pub struct Editor {
    input: Input,
    /// None until the presets have loaded.
    editing: Option<Box<Editing>>,
    question: Option<Question>,
    percent: Option<u64>,
    progress: Option<ComponentTimer>,
}

impl Editor {
    fn saving(&self) -> bool {
        shared().saving.load(Ordering::Acquire)
    }

    fn narrow(&self) -> bool {
        self.input.narrow
    }

    fn creating(&self) -> bool {
        !matches!(self.input.subject, Subject::Machine(_))
    }

    fn editing(&mut self) -> Option<&mut Editing> {
        self.editing.as_deref_mut()
    }

    fn draft(&mut self, change: impl FnOnce(&mut Draft)) {
        if let Some(editing) = self.editing() {
            change(&mut editing.draft);
        }
    }

    fn configure(&mut self, change: impl FnOnce(&mut Config)) {
        if let Some(editing) = self.editing() {
            editing.draft.configure(&editing.presets, change);
        }
    }

    /// Runs `change` on Quick Setup's choices, then makes the machine
    /// anew, keeping the name and account typed.
    fn choose(&mut self, change: impl FnOnce(&mut Quick)) {
        if let Some(editing) = self.editing()
            && let Some(quick) = &mut editing.quick
        {
            change(quick);
            let mut draft = quick.draft(&editing.presets);
            draft.config.name = std::mem::take(&mut editing.draft.config.name);
            draft.account = editing.draft.account.clone();
            editing.draft = draft;
        }
    }

    fn alert(&mut self, error: String) {
        self.question = Some(Question::Alert {
            title: if self.creating() {
                tr("CreateFailed")
            } else {
                tr("SaveFailed")
            },
            text: error,
        });
    }

    fn save(&mut self, context: &ComponentContext<Self>) {
        let request = match &self.editing {
            Some(editing) if !self.saving() && editing.can_save() => {
                let draft = &editing.draft;
                draft.request(model::guest(draft.config.guest.kind))
            }
            _ => return,
        };
        shared().saving.store(true, Ordering::Release);
        shared().notify(false);
        self.percent = None;
        self.progress = Some(context.set_timeout(PROGRESS, Message::Progress));
        let _ = context.spawn_background(move |_| {
            let answer = shared().manager.request(request);
            Message::Saved(answer.map(|answer| identity(&answer)))
        });
    }

    fn follow_progress(&mut self, context: &ComponentContext<Self>) {
        let id = self.editing().map(|editing| editing.draft.config.id);
        let mut transfers = shared().manager.library().transfers;
        self.percent = (id.and_then(|id| transfers.remove(&id)))
            .filter(|progress| progress.total > 0)
            .map(|progress| progress.done * 100 / progress.total);
        self.progress = Some(context.set_timeout(PROGRESS, Message::Progress));
    }

    fn saved(&mut self, answer: Result<Option<Uuid>, String>) {
        shared().saving.store(false, Ordering::Release);
        self.progress = None;
        shared().notify(false);
        match answer {
            Ok(id) => {
                if self.creating() {
                    shared().select(id);
                }
                self.input.on_close.call(());
            }
            Err(error) if error == CANCELLED => {}
            Err(error) => self.alert(error),
        }
    }

    /// Stops the copy while saving, or closes.
    fn cancel(&mut self) {
        if !self.saving() {
            self.input.on_close.call(());
        } else if let Some(id) = self.editing().map(|editing| editing.draft.config.id) {
            std::thread::spawn(move || shared().manager.request(Request::Cancel { id }));
        }
    }

    fn sections(&self, editing: &Editing, context: &ViewContext<Self>) -> View {
        let config = &editing.draft.config;
        let items = (Section::ALL.into_iter())
            .filter(|&section| {
                section != Section::Integration || config.guest.kind != Guest::BlackBerry10
            })
            .map(|section| {
                let item = SelectorBarItem::new()
                    .text(section.title())
                    .is_selected(section == editing.section);
                KeyedView::new(section.title(), item)
            });
        let bar = SelectorBar::new()
            .keyed_items(items)
            .margin(Thickness::new(-12.0, 4.0, -12.0, 0.0))
            .on_selected_text_changed(context.callback(|text: Option<Rc<str>>| {
                Message::Section(
                    (Section::ALL.into_iter())
                        .find(|section| Some(section.title()) == text.as_deref()),
                )
            }));
        let rows = match editing.section {
            Section::General => self.general(editing, context),
            Section::Hardware => self.hardware(editing, context),
            Section::Storage => self.storage(editing, context),
            Section::Network => self.network(editing, context),
            Section::Integration => self.integration(editing, context),
        };
        let header = if let Subject::Machine(id) = self.input.subject {
            let view = shared().view(id);
            let name = view.map_or_else(String::new, |view| view.machine.config.name);
            self.header(&name, tr("Settings"), context)
        } else {
            self.header(tr("NewVirtualMachine"), tr("CustomSetup"), context)
        };
        let rows = enter(editing.entrance, rows::list(rows));
        page(
            self.narrow(),
            StackPanel::new().children((header, bar)),
            vec![
                Grid::new()
                    .keyed_children([keyed(editing.section.title(), rows)])
                    .into(),
            ],
        )
    }

    fn header(&self, parent: &str, title: &str, context: &ViewContext<Self>) -> View {
        breadcrumb(
            self.narrow(),
            parent,
            title,
            context.message(Message::Cancel),
        )
    }

    /// The buttons that save or leave, with the copy's progress beside them.
    fn footer(&self, context: &ViewContext<Self>) -> View {
        let side = page_side(self.narrow());
        let creating = self.creating();
        let saving = self.saving();
        let mut children = Vec::new();
        if saving {
            let activity = if creating {
                tr("StatusCreating")
            } else {
                tr("StatusSaving")
            };
            let bar = ProgressBar::new()
                .is_indeterminate(self.percent.is_none())
                .value(self.percent.unwrap_or_default() as f64);
            children.push(
                StackPanel::new()
                    .spacing(6.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .children((TextBlock::new().text(activity), bar))
                    .into(),
            );
        }
        if let Some(editing) = &self.editing {
            children.push(
                Button::new()
                    .style(ButtonStyle::Accent)
                    .content(if creating { tr("Create") } else { tr("Save") })
                    .min_width(96.0)
                    .is_enabled(!saving && editing.can_save())
                    .grid_column(1)
                    .on_click(context.message(Message::Save))
                    .into(),
            );
        }
        children.push(
            Button::new()
                .content(tr("Cancel"))
                .min_width(96.0)
                .grid_column(2)
                .on_click(context.message(Message::Cancel))
                .into(),
        );
        Border::new()
            .grid_row(1)
            .border_brush(ThemeBrush::CardStroke)
            .border_thickness(Thickness::new(0.0, 1.0, 0.0, 0.0))
            .padding(Thickness::new(side, 16.0, side, 16.0))
            .content(
                Grid::new()
                    .columns([GridLength::STAR, GridLength::Auto, GridLength::Auto])
                    .column_spacing(8.0)
                    .children(children),
            )
            .into()
    }
}

impl Editing {
    fn can_save(&self) -> bool {
        let guest = self.draft.config.guest.kind;
        (self.quick.is_none() || guest != Guest::BlackBerry10)
            && self.draft.can_save(self.presets.get(guest))
    }
}

impl Component for Editor {
    type Input = Input;
    type Message = Message;

    fn create(input: &Input, context: &ComponentContext<Self>) -> Self {
        let editing = input.kept.0.take();
        if editing.is_none() {
            let _ = context.spawn_background(|_| Message::Loaded(Presets::load(&shared().manager)));
        }
        Self {
            input: input.clone(),
            editing,
            question: None,
            percent: None,
            progress: None,
        }
    }

    fn input_changed(&mut self, input: &Input, _context: &ComponentContext<Self>) {
        self.input = input.clone();
    }

    fn update(&mut self, message: Message, context: &ComponentContext<Self>) {
        match message {
            Message::Loaded(Ok(presets)) => {
                let (mut draft, quick) = match self.input.subject.clone() {
                    Subject::Quick(path, selection) => {
                        let quick = Quick::new(&presets, path, selection);
                        (quick.draft(&presets), Some(quick))
                    }
                    Subject::Custom => {
                        let size = presets.get(Guest::Windows).disk_default_mib;
                        let config = presets.config(Guest::Windows);
                        (Draft::new(config, true, size), None)
                    }
                    Subject::Machine(id) => match shared().view(id) {
                        Some(view) => (Draft::new(view.machine.config, false, None), None),
                        None => return self.input.on_close.call(()),
                    },
                };
                let user = std::env::var("USERNAME").unwrap_or_default();
                draft.account = Account::new(user);
                self.editing = Some(Box::new(Editing {
                    section: Section::General,
                    entrance: None,
                    presets,
                    draft,
                    quick,
                }));
            }
            Message::Loaded(Err(error))
            | Message::Imported(_, Err(error))
            | Message::Measured(_, Err(error)) => self.alert(error),
            Message::Change(change) => {
                if !self.saving() {
                    change(self);
                }
            }
            Message::Section(section) => {
                if let (Some(editing), Some(section)) = (self.editing(), section) {
                    let ahead = section as usize > editing.section as usize;
                    editing.entrance = Some(if ahead {
                        Entrance::Right
                    } else {
                        Entrance::Left
                    });
                    editing.section = section;
                }
            }
            Message::Import => self.import(context),
            Message::Importing(paths) => self.inspect(paths, context),
            Message::Imported(paths, Ok(selection)) => self.imported(paths, selection),
            Message::Size(index) => self.ask_size(index, context),
            Message::Measured(index, Ok((size, used))) => self.measured(index, size, used),
            Message::Port(index) => self.ask_port(index),
            Message::Remove(index) => self.remove(index),
            Message::Share(kind) => {
                let _ = context.run_window(move |window| Message::Shared(kind.pick(window)));
            }
            Message::Shared(items) => {
                self.configure(|config| sharing::share(&mut config.sharing.entries, items));
            }
            Message::Answered(result) => self.answered(result),
            Message::Save => self.save(context),
            Message::Progress => self.follow_progress(context),
            Message::Saved(answer) => self.saved(answer),
            Message::Cancel => self.cancel(),
        }
    }

    fn view(&self, _input: &Input, context: &mut ViewContext<Self>) -> View {
        let body = match &self.editing {
            None => Border::new().into(),
            Some(editing) if editing.quick.is_some() => self.quick_page(editing, context),
            Some(editing) => self.sections(editing, context),
        };
        Grid::new()
            .rows([GridLength::STAR, GridLength::Auto])
            .children((body, self.footer(context), self.dialog(context)))
            .into()
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        self.input.kept.0.replace(self.editing.take());
    }
}
