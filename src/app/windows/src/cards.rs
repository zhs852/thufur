use crate::{icons::CHEVRON_RIGHT, layout::secondary};
use windows_reactor::*;

pub fn section(title: &str, first: bool) -> View {
    let top = if first { 0.0 } else { 30.0 };
    TextBlock::new()
        .text(title)
        .font_weight(FontWeight::SEMI_BOLD)
        .margin(Thickness::new(1.0, top, 0.0, 6.0))
        .into()
}

/// A switch without its On or Off, for a card. The margin takes back the
/// gap that WinUI keeps before them.
pub fn switch() -> ToggleSwitch {
    ToggleSwitch::new()
        .min_width(0.0)
        .margin(Thickness::new(0.0, 0.0, -12.0, 0.0))
        .on_content("")
        .off_content("")
}

/// A settings card: an icon unless `icon` is empty, a title over its
/// description, and the control at the end, or below them in a narrow window.
pub fn card(
    narrow: bool,
    icon: &str,
    title: &str,
    description: &str,
    control: impl Into<View>,
) -> View {
    let place = if narrow {
        Border::new()
            .grid_row(1)
            .grid_column(1)
            .grid_column_span(2)
            .horizontal_alignment(HorizontalAlignment::Left)
            .margin(Thickness::new(0.0, 12.0, 0.0, 0.0))
    } else {
        Border::new()
            .grid_column(2)
            .margin(Thickness::new(16.0, 0.0, 0.0, 0.0))
    };
    let place = place
        .vertical_alignment(VerticalAlignment::Center)
        .content(control);
    let mut children = vec![caption(title, description), place.into()];
    if !icon.is_empty() {
        children.push(
            FontIcon::new()
                .glyph(icon)
                .font_size(20.0)
                .margin(Thickness::new(0.0, 0.0, 16.0, 0.0))
                .vertical_alignment(VerticalAlignment::Center)
                .into(),
        );
    }
    card_border(
        Grid::new()
            .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
            .rows([GridLength::Auto, GridLength::Auto])
            .vertical_alignment(VerticalAlignment::Center)
            .children(children),
    )
    .into()
}

/// The surface of a card.
pub fn card_border(content: impl Into<View>) -> Border {
    Border::new()
        .background(ThemeBrush::CardBackground)
        .border_brush(ThemeBrush::CardStroke)
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(CornerRadius::uniform(4.0))
        .padding(Thickness::new(16.0, 12.0, 16.0, 12.0))
        .min_height(68.0)
        .content(content)
}

/// A card that leads to a page or a dialog.
pub fn link(icon: &str, title: &str, description: &str) -> Button {
    let glyph = |glyph: &str, size: f64| {
        FontIcon::new()
            .glyph(glyph)
            .font_size(size)
            .vertical_alignment(VerticalAlignment::Center)
    };
    let content = Grid::new()
        .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
        .column_spacing(16.0)
        .children((
            glyph(icon, 20.0),
            caption(title, description),
            glyph(CHEVRON_RIGHT, 12.0).grid_column(2),
        ));
    Button::new()
        .content(content)
        .min_height(68.0)
        .padding(Thickness::new(16.0, 12.0, 16.0, 12.0))
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .horizontal_content_alignment(HorizontalAlignment::Stretch)
        .automation_name(title)
}

fn caption(title: &str, description: &str) -> View {
    let mut text = vec![View::from(TextBlock::new().text(title))];
    if !description.is_empty() {
        text.push(
            secondary(description)
                .text_wrapping(TextWrapping::Wrap)
                .into(),
        );
    }
    StackPanel::new()
        .grid_column(1)
        .vertical_alignment(VerticalAlignment::Center)
        .children(text)
        .into()
}
