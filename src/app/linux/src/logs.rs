//! The logs window: the app's records, or one machine's, oldest first, with
//! the chosen record's whole text below them.
use crate::{app::App, i18n::gettext, i18n::gettext_f, shortcuts};
use adw::prelude::*;
use gtk::{gio, glib, pango};
use serde::Deserialize;
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};
use thufur_manager::Request;
use uuid::Uuid;

#[derive(Deserialize)]
struct Session {
    id: Uuid,
}

#[derive(Deserialize)]
struct Text {
    text: String,
}

struct Record {
    line: String,
    summary: String,
    detail: String,
    /// Milliseconds since the epoch, of the first time if it repeated.
    time: Option<f64>,
    count: u64,
}

impl Record {
    fn parse(line: &str) -> Self {
        let object = serde_json::from_str::<Value>(line).ok();
        let field = |key: &str| object.as_ref().and_then(|object| object.get(key));
        let message = field("message")
            .and_then(Value::as_str)
            .unwrap_or(line)
            .to_owned();
        let mut parts = vec![message.clone()];
        parts.extend(field("detail").and_then(Value::as_str).map(str::to_owned));
        for key in ["request", "state"] {
            if let Some(value) = field(key).and_then(|v| serde_json::to_string_pretty(v).ok()) {
                parts.push(format!("{key}: {value}"));
            }
        }
        Self {
            line: line.to_owned(),
            summary: message
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(512)
                .collect(),
            detail: parts.join("\n\n"),
            time: field("first_timestamp")
                .or_else(|| field("timestamp"))
                .and_then(Value::as_f64),
            count: field("count").and_then(Value::as_u64).unwrap_or(1),
        }
    }
}

pub struct Logs {
    app: Weak<App>,
    id: Option<Uuid>,
    pub window: adw::Window,
    stack: gtk::Stack,
    banner: adw::Banner,
    search: gtk::SearchEntry,
    rows: gtk::StringList,
    selection: gtk::MultiSelection,
    contents: gtk::Stack,
    detail: gtk::TextView,
    footer: gtk::Box,
    time: gtk::Label,
    count: gtk::Label,
    menu: gio::SimpleActionGroup,
    records: RefCell<Vec<Record>>,
    /// The records the search leaves, by their place in `records`.
    shown: RefCell<Vec<usize>>,
    /// The row whose text shows: the one the user chose last.
    last: Cell<Option<u32>>,
    loading: Cell<bool>,
}

impl Logs {
    /// The app's logs with no `id`, or a machine's.
    pub fn new(app: &Rc<App>, id: Option<Uuid>, subtitle: &str) -> Rc<Self> {
        let search = gtk::SearchEntry::builder()
            .placeholder_text(gettext("Search logs…"))
            .hexpand(true)
            .build();
        let search_bar = gtk::SearchBar::builder()
            .child(&adw::Clamp::builder().child(&search).build())
            .build();
        search_bar.connect_entry(&search);
        let searching = gtk::ToggleButton::builder()
            .icon_name("system-search-symbolic")
            .tooltip_text(gettext("Search"))
            .build();
        searching
            .bind_property("active", &search_bar, "search-mode-enabled")
            .bidirectional()
            .build();
        let menu = gio::Menu::new();
        menu.append(Some(gettext("_Export…")), Some("logs.export"));
        menu.append(Some(gettext("_Clear…")), Some("logs.clear"));
        let more = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(gettext("More"))
            .menu_model(&menu)
            .build();
        let header = adw::HeaderBar::builder()
            .title_widget(&adw::WindowTitle::new(gettext("Logs"), subtitle))
            .build();
        header.pack_start(&searching);
        header.pack_end(&more);

        let rows = gtk::StringList::new(&[]);
        let selection = gtk::MultiSelection::new(Some(rows.clone()));
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            let label = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .css_classes(["monospace"])
                .margin_start(6)
                .margin_end(6)
                .margin_top(3)
                .margin_bottom(3)
                .build();
            item.downcast_ref::<gtk::ListItem>()
                .expect("a list item")
                .set_child(Some(&label));
        });
        factory.connect_bind(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
            let text = (item.item())
                .and_downcast::<gtk::StringObject>()
                .map(|text| text.string());
            if let (Some(label), Some(text)) = (item.child().and_downcast::<gtk::Label>(), text) {
                label.set_label(&text);
            }
        });
        let list = gtk::ListView::builder()
            .model(&selection)
            .factory(&factory)
            .build();
        let detail = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .top_margin(8)
            .bottom_margin(8)
            .left_margin(12)
            .right_margin(12)
            .build();
        let nothing = adw::StatusPage::builder()
            .title(gettext("No Selection"))
            .css_classes(["compact"])
            .build();
        let contents = gtk::Stack::new();
        contents.add_named(&nothing, Some("none"));
        contents.add_named(
            &gtk::ScrolledWindow::builder().child(&detail).build(),
            Some("detail"),
        );
        let time = gtk::Label::builder().xalign(0.0).hexpand(true).build();
        let count = gtk::Label::new(None);
        let footer = gtk::Box::builder()
            .spacing(12)
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(6)
            .css_classes(["caption", "dim-label"])
            .visible(false)
            .build();
        footer.append(&time);
        footer.append(&count);
        let lower = gtk::Box::new(gtk::Orientation::Vertical, 0);
        contents.set_vexpand(true);
        lower.append(&contents);
        lower.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        lower.append(&footer);
        let panes = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .start_child(
                &gtk::ScrolledWindow::builder()
                    .child(&list)
                    .vexpand(true)
                    .build(),
            )
            .end_child(&lower)
            .resize_start_child(true)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .position(320)
            .build();

        let stack = gtk::Stack::new();
        stack.add_named(
            &gtk::Spinner::builder()
                .spinning(true)
                .width_request(32)
                .height_request(32)
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Center)
                .build(),
            Some("loading"),
        );
        stack.add_named(
            &adw::StatusPage::builder()
                .icon_name("document-open-recent-symbolic")
                .title(gettext("No Logs"))
                .build(),
            Some("empty"),
        );
        stack.add_named(&panes, Some("records"));
        let banner = adw::Banner::new("");
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&banner);
        stack.set_vexpand(true);
        content.append(&stack);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.add_top_bar(&search_bar);
        view.set_content(Some(&content));
        let window = adw::Window::builder()
            .application(&app.application)
            .title(gettext("Logs"))
            .default_width(760)
            .default_height(560)
            .width_request(360)
            .height_request(300)
            .content(&view)
            .build();
        search_bar.set_key_capture_widget(Some(&window));
        shortcuts::add(&window, "<Control>f", {
            let searching = searching.clone();
            move || searching.set_active(true)
        });
        shortcuts::add(&window, "<Control>w", {
            let window = window.downgrade();
            move || {
                if let Some(window) = window.upgrade() {
                    window.close();
                }
            }
        });

        let logs = Rc::new(Self {
            app: Rc::downgrade(app),
            id,
            window,
            stack,
            banner,
            search,
            rows,
            selection,
            contents,
            detail,
            footer,
            time,
            count,
            menu: gio::SimpleActionGroup::new(),
            records: RefCell::default(),
            shown: RefCell::default(),
            last: Cell::new(None),
            loading: Cell::new(false),
        });
        logs.connect(&list);
        logs.load();
        logs
    }

    fn connect(self: &Rc<Self>, list: &gtk::ListView) {
        let this = Rc::downgrade(self);
        self.search.connect_search_changed(move |_| {
            if let Some(this) = this.upgrade() {
                this.filter();
            }
        });
        let this = Rc::downgrade(self);
        self.selection
            .connect_selection_changed(move |selection, position, count| {
                let Some(this) = this.upgrade() else {
                    return;
                };
                let chosen = (position..position + count)
                    .rev()
                    .find(|&row| selection.is_selected(row));
                let last = this.last.get().filter(|&row| selection.is_selected(row));
                let last = chosen.or(last).or_else(|| {
                    let selected = selection.selection();
                    (!selected.is_empty()).then(|| selected.maximum())
                });
                this.choose(last);
            });
        let copy = gtk::ShortcutController::new();
        let this = Rc::downgrade(self);
        copy.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>c"),
            Some(gtk::CallbackAction::new(move |widget, _| {
                if let Some(this) = this.upgrade() {
                    widget.clipboard().set_text(&this.selected_text());
                }
                glib::Propagation::Stop
            })),
        ));
        list.add_controller(copy);

        let this = Rc::downgrade(self);
        let export = gio::SimpleAction::new("export", None);
        export.connect_activate(move |_, _| {
            if let Some(this) = this.upgrade() {
                this.export();
            }
        });
        let this = Rc::downgrade(self);
        let clear = gio::SimpleAction::new("clear", None);
        clear.connect_activate(move |_, _| {
            if let Some(this) = this.upgrade() {
                this.confirm_clear();
            }
        });
        self.menu.add_action(&export);
        self.menu.add_action(&clear);
        self.window.insert_action_group("logs", Some(&self.menu));
    }

    /// Reads the logs again, as they may have grown since they were shown.
    pub fn load(self: &Rc<Self>) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        if self.loading.replace(true) {
            return;
        }
        if self.records.borrow().is_empty() {
            self.stack.set_visible_child_name("loading");
        }
        self.enable(false);
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            let read = this.read(&app).await;
            this.loading.set(false);
            match read {
                Ok(records) => {
                    this.banner.set_revealed(false);
                    *this.records.borrow_mut() = records;
                }
                Err(error) => {
                    this.banner.set_title(&error);
                    this.banner.set_revealed(true);
                }
            }
            this.filter();
        });
    }

    async fn read(&self, app: &App) -> Result<Vec<Record>, String> {
        let id = self.id;
        let sessions: Vec<Session> = parse(app.ask(Request::Logs { id }).await?)?;
        let mut records = Vec::new();
        // The manager lists the newest run first.
        for session in sessions.iter().rev() {
            let request = Request::ReadLog {
                id,
                session: session.id,
            };
            let log: Text = parse(app.ask(request).await?)?;
            records.extend(log.text.lines().map(Record::parse));
        }
        Ok(records)
    }

    fn filter(&self) {
        let query = self.search.text().to_lowercase();
        let records = self.records.borrow();
        let shown: Vec<usize> = (records.iter().enumerate())
            .filter(|(_, record)| query.is_empty() || record.line.to_lowercase().contains(&query))
            .map(|(index, _)| index)
            .collect();
        let summaries: Vec<&str> = shown.iter().map(|&i| records[i].summary.as_str()).collect();
        *self.shown.borrow_mut() = shown;
        self.last.set(None);
        self.rows
            .splice(0, self.rows.n_items(), summaries.as_slice());
        self.choose(None);
        let page = match (self.loading.get(), records.is_empty()) {
            (true, true) => "loading",
            (false, true) => "empty",
            _ => "records",
        };
        self.stack.set_visible_child_name(page);
        self.enable(!records.is_empty() && !self.loading.get());
    }

    fn enable(&self, enabled: bool) {
        for name in ["export", "clear"] {
            if let Some(action) = self.menu.lookup_action(name) {
                action
                    .downcast::<gio::SimpleAction>()
                    .expect("log actions are simple")
                    .set_enabled(enabled);
            }
        }
    }

    fn record<T>(&self, row: u32, read: impl FnOnce(&Record) -> T) -> Option<T> {
        let index = *self.shown.borrow().get(row as usize)?;
        self.records.borrow().get(index).map(read)
    }

    fn choose(&self, row: Option<u32>) {
        self.last.set(row);
        let shown = row.and_then(|row| {
            self.record(row, |record| {
                (record.detail.clone(), record.time, record.count)
            })
        });
        let Some((detail, time, count)) = shown else {
            self.footer.set_visible(false);
            self.contents.set_visible_child_name("none");
            return;
        };
        self.detail.buffer().set_text(&detail);
        self.contents.set_visible_child_name("detail");
        let time = time
            .and_then(|time| glib::DateTime::from_unix_local((time / 1000.0) as i64).ok())
            .and_then(|time| time.format("%x %X").ok());
        self.time.set_label(time.as_deref().unwrap_or(""));
        let repeated = count > 1;
        self.count.set_visible(repeated);
        if repeated {
            let count = count.to_string();
            self.count
                .set_label(&gettext_f("{count} times", &[("count", &count)]));
        }
        self.footer.set_visible(true);
    }

    fn selected_text(&self) -> String {
        let selected = self.selection.selection();
        let mut texts = Vec::new();
        if let Some((iter, first)) = gtk::BitsetIter::init_first(&selected) {
            texts.extend(self.record(first, |record| record.detail.clone()));
            for row in iter {
                texts.extend(self.record(row, |record| record.detail.clone()));
            }
        }
        texts.join("\n")
    }

    /// Saves every run's log, redacted as the manager shares it, in one
    /// file of JSON lines.
    fn export(self: &Rc<Self>) {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some(gettext("JSON Lines")));
        filter.add_suffix("jsonl");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let dialog = gtk::FileDialog::builder()
            .title(gettext("Export Logs"))
            .accept_label(gettext("_Export"))
            .initial_name("thufur.jsonl")
            .filters(&filters)
            .modal(true)
            .build();
        let this = Rc::clone(self);
        dialog.save(Some(&self.window), gio::Cancellable::NONE, move |chosen| {
            let Some(path) = chosen.ok().and_then(|file| file.path()) else {
                return;
            };
            let Some(app) = this.app.upgrade() else {
                return;
            };
            let this = Rc::clone(&this);
            glib::spawn_future_local(async move {
                let written = async {
                    let id = this.id;
                    let sessions: Vec<Session> = parse(app.ask(Request::Logs { id }).await?)?;
                    let mut text = String::new();
                    for session in sessions.iter().rev() {
                        let request = Request::ExportLog {
                            id,
                            session: session.id,
                        };
                        let log = app.ask(request).await?;
                        let log = log.as_str().ok_or("The log is not text.")?;
                        text.push_str(log);
                        if !text.is_empty() && !text.ends_with('\n') {
                            text.push('\n');
                        }
                    }
                    std::fs::write(&path, text).map_err(|e| e.to_string())
                };
                if let Err(error) = written.await {
                    app.library.alert_over(&this.window, &error);
                }
            });
        });
    }

    fn confirm_clear(self: &Rc<Self>) {
        let alert = adw::AlertDialog::new(
            Some(gettext("Clear Logs?")),
            Some(gettext("The records can’t be recovered.")),
        );
        alert.add_response("cancel", gettext("_Cancel"));
        alert.add_response("clear", gettext("_Clear"));
        alert.set_response_appearance("clear", adw::ResponseAppearance::Destructive);
        alert.set_default_response(Some("cancel"));
        let this = Rc::clone(self);
        alert.connect_response(Some("clear"), move |_, _| {
            let Some(app) = this.app.upgrade() else {
                return;
            };
            let this = Rc::clone(&this);
            glib::spawn_future_local(async move {
                if let Err(error) = app.ask(Request::ClearLogs { id: this.id }).await {
                    app.library.alert_over(&this.window, &error);
                }
                this.records.borrow_mut().clear();
                this.load();
            });
        });
        alert.present(Some(&self.window));
    }
}

fn parse<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|e| e.to_string())
}
