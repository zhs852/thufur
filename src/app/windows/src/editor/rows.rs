//! Keyed so controls preserve state when rows above appear or disappear.
use super::{Editor, Message};
use crate::{cards, i18n::tr, layout};
use std::{rc::Rc, sync::Arc};
use windows_reactor::*;

pub type Row = (String, View);

const FIELD: f64 = 220.0;

pub fn list(rows: Vec<Row>) -> View {
    StackPanel::new()
        .spacing(4.0)
        .keyed_children(rows.into_iter().map(|(key, row)| keyed(key, row)))
        .into()
}

pub fn notice(severity: InfoBarSeverity, message: impl AsRef<str>) -> Row {
    let bar = layout::notice(severity, message).margin(Thickness::new(0.0, 0.0, 0.0, 8.0));
    ("notice".to_owned(), bar.into())
}

pub fn hook<T: Clone + Send + Sync + 'static>(
    context: &ViewContext<Editor>,
    change: impl Fn(&mut Editor, T) + Send + Sync + 'static,
) -> Callback<T> {
    let change = Arc::new(change);
    context.callback(move |value: T| {
        let change = Arc::clone(&change);
        Message::Change(Arc::new(move |editor| change(editor, value.clone())))
    })
}

fn text_hook(
    context: &ViewContext<Editor>,
    change: impl Fn(&mut Editor, String) + Send + Sync + 'static,
) -> Callback<Rc<str>> {
    let change = Arc::new(change);
    context.callback(move |text: Rc<str>| {
        let (change, text) = (Arc::clone(&change), text.to_string());
        Message::Change(Arc::new(move |editor| change(editor, text.clone())))
    })
}

impl Editor {
    pub fn section(&self, title: &str, first: bool) -> Row {
        (format!("section:{title}"), cards::section(title, first))
    }

    pub fn row(&self, title: &str, description: &str, control: impl Into<View>) -> Row {
        let card = cards::card(self.narrow(), "", title, description, control);
        (title.to_owned(), card)
    }

    pub fn toggle(
        &self,
        context: &ViewContext<Self>,
        (title, description): (&str, &str),
        on: bool,
        enabled: bool,
        change: impl Fn(&mut Self, bool) + Send + Sync + 'static,
    ) -> Row {
        let switch = cards::switch()
            .is_on(on)
            .is_enabled(enabled)
            .automation_name(title)
            .on_toggled(hook(context, change));
        self.row(title, description, switch)
    }

    pub fn choice<T: Clone + PartialEq + Send + Sync + 'static>(
        &self,
        context: &ViewContext<Self>,
        (title, description): (&str, &str),
        choices: Vec<T>,
        label: impl Fn(T) -> String,
        chosen: T,
        change: impl Fn(&mut Self, T) + Send + Sync + 'static,
    ) -> Row {
        let labels: Vec<String> = choices.iter().cloned().map(label).collect();
        let selected = choices.iter().position(|choice| *choice == chosen);
        let control = ComboBox::new()
            .items_source(labels)
            .selected_index(selected)
            .min_width(FIELD)
            .automation_name(title)
            .on_selection_changed(hook(context, move |editor, index: Option<usize>| {
                if let Some(choice) = index.and_then(|index| choices.get(index))
                    && *choice != chosen
                {
                    change(editor, choice.clone());
                }
            }));
        self.row(title, description, control)
    }

    pub fn number(
        &self,
        context: &ViewContext<Self>,
        title: &str,
        value: u32,
        range: std::ops::RangeInclusive<u32>,
        step: u32,
        change: impl Fn(&mut Self, u32) + Send + Sync + 'static,
    ) -> Row {
        let control = number(value, range, step)
            .automation_name(title)
            .on_value_changed(hook(context, move |editor, value: Option<f64>| {
                if let Some(value) = value {
                    change(editor, value.round() as u32);
                }
            }));
        self.row(title, "", control)
    }

    pub fn text(
        &self,
        context: &ViewContext<Self>,
        title: &str,
        text: &str,
        invalid: Option<&str>,
        change: impl Fn(&mut Self, String) + Send + Sync + 'static,
    ) -> Row {
        let field = TextBox::new()
            .text(text)
            .width(FIELD)
            .automation_name(title)
            .on_text_changed(text_hook(context, change));
        let field = match invalid {
            Some(_) => field.border_brush(ThemeBrush::SystemCritical),
            None => field,
        };
        self.row(title, invalid.unwrap_or_default(), field)
    }

    pub fn password(
        &self,
        context: &ViewContext<Self>,
        password: &str,
        change: impl Fn(&mut Self, String) + Send + Sync + 'static,
    ) -> Row {
        let field = PasswordBox::new()
            .password(password)
            .width(FIELD)
            .automation_name(tr("Password"))
            .on_password_changed(text_hook(context, change));
        self.row(tr("Password"), "", field)
    }
}

pub fn number(value: u32, range: std::ops::RangeInclusive<u32>, step: u32) -> NumberBox {
    NumberBox::new()
        .minimum(f64::from(*range.start()))
        .maximum(f64::from(*range.end().max(range.start())))
        .small_change(f64::from(step))
        .value(f64::from(value))
        .spin_button_placement_mode(NumberBoxSpinButtonPlacementMode::Inline)
        .min_width(FIELD)
}
