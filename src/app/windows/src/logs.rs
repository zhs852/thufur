//! The logs page: the app's records, or one machine's, oldest first, with
//! the chosen record's whole text below them.
use crate::{
    app::shared,
    dialog::paragraph,
    i18n::{tr, tr_f},
    icons,
    layout::{breadcrumb, centered, command_header, filled_page, monospace, secondary},
    pick, shell,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::{path::PathBuf, rc::Rc, sync::Arc};
use thufur_manager::Request;
use uuid::Uuid;
use windows_reactor::*;

/// The machine whose logs show, or none for the app's.
type Machine = Option<Uuid>;

#[derive(Clone, PartialEq)]
pub struct Input {
    pub machine: Machine,
    /// The name of the page this one is within.
    pub parent: String,
    pub narrow: bool,
    pub search: ElementRef<AutoSuggestBox>,
    pub on_back: Callback<()>,
}

#[derive(Deserialize)]
struct Session {
    id: Uuid,
}

#[derive(Deserialize)]
struct Text {
    text: String,
}

pub struct Record {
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
        let message = field("message").and_then(Value::as_str).unwrap_or(line);
        let mut parts = vec![message.to_owned()];
        parts.extend(field("detail").and_then(Value::as_str).map(str::to_owned));
        for key in ["request", "state"] {
            if let Some(value) = field(key).and_then(|v| serde_json::to_string_pretty(v).ok()) {
                parts.push(format!("{key}: {value}"));
            }
        }
        let summary = message.lines().next().unwrap_or_default();
        Self {
            line: line.to_lowercase(),
            summary: summary.chars().take(512).collect(),
            detail: parts.join("\n\n"),
            time: field("first_timestamp")
                .or_else(|| field("timestamp"))
                .and_then(Value::as_f64),
            count: field("count").and_then(Value::as_u64).unwrap_or(1),
        }
    }
}

type Records = Arc<Vec<Record>>;

#[derive(Clone)]
pub enum Message {
    Loaded(Result<Records, String>),
    Search(String),
    Choose(usize),
    Export,
    ExportTo(Option<PathBuf>),
    Done(Result<(), String>),
    Clear,
    ClearClosed(ContentDialogResult),
    AlertClosed,
}

pub struct Logs {
    machine: Machine,
    records: Option<Records>,
    /// The records the search leaves, by their place in `records`.
    shown: Rc<Vec<usize>>,
    /// Changes with `shown`, as WinUI's list asks.
    revision: u64,
    search: String,
    chosen: Option<usize>,
    clearing: bool,
    alert: Option<String>,
}

impl Logs {
    fn load(&self, context: &ComponentContext<Self>) {
        let machine = self.machine;
        let _ = context.spawn_background(move |_| Message::Loaded(read(machine)));
    }

    fn filter(&mut self) {
        self.revision += 1;
        let query = self.search.to_lowercase();
        let records = self.records.iter().flat_map(|records| records.iter());
        self.shown = Rc::new(
            (records.enumerate())
                .filter(|(_, record)| record.line.contains(&query))
                .map(|(index, _)| index)
                .collect(),
        );
    }

    fn list(&self, records: &Records, context: &ViewContext<Self>) -> View {
        let (records, shown, chosen) = (Arc::clone(records), Rc::clone(&self.shown), self.chosen);
        let choose = context.callback(Message::Choose);
        let rows = VirtualSource::new(
            self.revision,
            self.shown.len(),
            {
                let shown = Rc::clone(&shown);
                move |row| Key::from(shown[row].to_string())
            },
            move |row| {
                let index = shown[row];
                let choose = choose.clone();
                let style = if chosen == Some(index) {
                    ButtonStyle::Default
                } else {
                    ButtonStyle::Subtle
                };
                Button::new()
                    .style(style)
                    .content(
                        monospace(&records[index].summary)
                            .text_trimming(TextTrimming::CharacterEllipsis),
                    )
                    .horizontal_alignment(HorizontalAlignment::Stretch)
                    .horizontal_content_alignment(HorizontalAlignment::Left)
                    .on_click(move || choose.call(index))
            },
        );
        ScrollViewer::new()
            .content(
                ItemsRepeater::new()
                    .margin(Thickness::uniform(4.0))
                    .virtual_source(rows),
            )
            .into()
    }

    fn detail(&self, records: &Records) -> View {
        let Some(record) = self.chosen.and_then(|index| records.get(index)) else {
            return centered(secondary(tr("NoSelection")));
        };
        let mut footer: Vec<String> = (record.time.and_then(shell::local_time))
            .into_iter()
            .collect();
        if record.count > 1 {
            footer.push(tr_f("RepeatCount", &[("count", &record.count.to_string())]));
        }
        ScrollViewer::new()
            .content(
                StackPanel::new()
                    .spacing(8.0)
                    .margin(Thickness::new(16.0, 12.0, 16.0, 12.0))
                    .children((
                        secondary(&footer.join("  ·  ")),
                        monospace(&record.detail)
                            .text_wrapping(TextWrapping::Wrap)
                            .is_text_selection_enabled(true),
                    )),
            )
            .into()
    }
}

fn ask<T: DeserializeOwned>(request: Request) -> Result<T, String> {
    let answer = shared().manager.request(request)?;
    serde_json::from_value(answer).map_err(|e| e.to_string())
}

fn read(id: Machine) -> Result<Records, String> {
    let mut records = Vec::new();
    // The manager lists the newest run first.
    for session in ask::<Vec<Session>>(Request::Logs { id })?.iter().rev() {
        let session = session.id;
        let log: Text = ask(Request::ReadLog { id, session })?;
        records.extend(log.text.lines().map(Record::parse));
    }
    Ok(Arc::new(records))
}

/// Saves every run's log, redacted as the manager shares it, in one file
/// of JSON lines.
fn export(id: Machine, path: PathBuf) -> Result<(), String> {
    let mut text = String::new();
    for session in ask::<Vec<Session>>(Request::Logs { id })?.iter().rev() {
        let session = session.id;
        text.push_str(&ask::<String>(Request::ExportLog { id, session })?);
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
    }
    std::fs::write(path, text).map_err(|e| e.to_string())
}

impl Component for Logs {
    type Input = Input;
    type Message = Message;

    fn create(input: &Input, context: &ComponentContext<Self>) -> Self {
        let logs = Self {
            machine: input.machine,
            records: None,
            shown: Rc::default(),
            revision: 0,
            search: String::new(),
            chosen: None,
            clearing: false,
            alert: None,
        };
        logs.load(context);
        logs
    }

    fn update(&mut self, message: Message, context: &ComponentContext<Self>) {
        match message {
            Message::Loaded(records) => {
                match records {
                    Ok(records) => self.records = Some(records),
                    Err(error) => {
                        self.records.get_or_insert_default();
                        self.alert = Some(error);
                    }
                }
                self.chosen = None;
                self.filter();
            }
            Message::Search(search) => {
                self.search = search;
                self.filter();
            }
            Message::Choose(index) => self.chosen = Some(index),
            Message::Export => {
                let _ = context.run_window(|window| {
                    Message::ExportTo(pick::save(
                        window.as_raw(),
                        tr("ExportLogs"),
                        ("JSON Lines", "jsonl"),
                    ))
                });
            }
            Message::ExportTo(path) => {
                if let Some(path) = path {
                    let machine = self.machine;
                    let _ = context.spawn_background(move |_| Message::Done(export(machine, path)));
                }
            }
            Message::Done(answer) => self.alert = answer.err(),
            Message::Clear => self.clearing = true,
            Message::ClearClosed(result) => {
                self.clearing = false;
                if result == ContentDialogResult::Primary {
                    let id = self.machine;
                    let _ = context.spawn_background(move |_| {
                        let cleared = shared().manager.request(Request::ClearLogs { id });
                        Message::Loaded(cleared.and_then(|_| read(id)))
                    });
                }
            }
            Message::AlertClosed => self.alert = None,
        }
    }

    fn view(&self, input: &Input, context: &mut ViewContext<Self>) -> View {
        let some = self
            .records
            .as_ref()
            .is_some_and(|records| !records.is_empty());
        let search = AutoSuggestBox::new()
            .placeholder_text(tr("SearchLogs"))
            .text(&self.search)
            .query_icon(Symbol::Find)
            .width(240.0)
            .element_ref(&input.search)
            .on_text_changed(context.callback(|text: Rc<str>| Message::Search(text.to_string())));
        let command = |glyph, label, message| {
            icons::button(glyph, label)
                .is_enabled(some)
                .on_click(context.message(message))
                .tooltip(label)
        };
        let commands = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(4.0)
            .children((
                search,
                command(icons::EXPORT, tr("Export"), Message::Export),
                command(icons::DELETE, tr("Clear"), Message::Clear),
            ));
        let body: View = match &self.records {
            None => centered(ProgressRing::new().is_active(true)),
            Some(_) if !some => centered(TextBlock::new().text(tr("NoLogs"))),
            Some(_) if self.shown.is_empty() => centered(TextBlock::new().text(tr("NoResults"))),
            Some(records) => Grid::new()
                .rows([GridLength::Star(7.0), GridLength::Star(3.0)])
                .children((
                    self.list(records, context),
                    Border::new()
                        .grid_row(1)
                        .border_brush(ThemeBrush::CardStroke)
                        .border_thickness(Thickness::new(0.0, 1.0, 0.0, 0.0))
                        .content(self.detail(records)),
                ))
                .into(),
        };
        let clear = ContentDialog::new()
            .title(tr("ClearLogsTitle"))
            .content(paragraph(tr("ClearLogsMessage")))
            .primary_button_text(tr("Clear"))
            .close_button_text(tr("Cancel"))
            .default_button(ContentDialogButton::Close)
            .is_open(self.clearing)
            .on_closed(context.callback(Message::ClearClosed));
        let alert = ContentDialog::new()
            .title(tr("ErrorTitle"))
            .content(paragraph(self.alert.as_deref().unwrap_or_default()))
            .close_button_text(tr("Ok"))
            .is_open(self.alert.is_some() && !self.clearing)
            .on_closed(context.callback(|_| Message::AlertClosed));
        let content = Grid::new().children((
            body,
            Border::new().content_dialog(clear),
            Border::new().content_dialog(alert),
        ));
        let title = breadcrumb(
            input.narrow,
            &input.parent,
            tr("Logs"),
            input.on_back.clone(),
        );
        let header = command_header(input.narrow, title, commands);
        filled_page(input.narrow, header, content)
    }
}
