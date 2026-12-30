use crate::{icons, layout::secondary};
use windows::{Foundation::Uri, System::Launcher};
use windows_reactor::*;

pub fn list(cards: Vec<KeyedView>) -> StackPanel {
    StackPanel::new()
        .spacing(4.0)
        .children_transitions([ThemeTransition::Reposition])
        .keyed_children(cards)
}

pub fn section(title: &str, first: bool) -> View {
    let top = if first { 0.0 } else { 20.0 };
    TextBlock::new()
        .text(title)
        .text_wrapping(TextWrapping::Wrap)
        .font_weight(FontWeight::SEMI_BOLD)
        .margin(Thickness::new(1.0, top, 0.0, 4.0))
        .into()
}

/// Negative margin removes the gap WinUI reserves for the hidden On/Off label.
pub fn switch() -> ToggleSwitch {
    ToggleSwitch::new()
        .min_width(0.0)
        .margin(Thickness::new(0.0, 0.0, -12.0, 0.0))
        .on_content("")
        .off_content("")
}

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
            glyph(icon, 20.0)
                .margin(Thickness::new(0.0, 0.0, 16.0, 0.0))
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

pub fn link(icon: &str, title: &str, description: &str) -> Button {
    link_button(glyph(icon, 20.0), title, description, icons::CHEVRON_RIGHT)
}

pub fn app_link(title: &str, description: &str) -> Button {
    let logo = Image::new()
        .source_svg(icons::app())
        .width(20.0)
        .height(20.0);
    link_button(logo, title, description, icons::CHEVRON_RIGHT)
}

pub fn website(icon: &str, title: &str, description: &str, address: &'static str) -> Button {
    let icon = glyph(icon, 20.0);
    link_button(icon, title, description, icons::OPEN_IN_NEW_WINDOW)
        .automation_help_text(description)
        .on_click(move || {
            let _ = Uri::CreateUri(&address.into()).and_then(|uri| Launcher::LaunchUriAsync(&uri));
        })
}

fn glyph(icon: &str, size: f64) -> FontIcon {
    FontIcon::new()
        .glyph(icon)
        .font_size(size)
        .vertical_alignment(VerticalAlignment::Center)
}

fn link_button(icon: impl Into<View>, title: &str, description: &str, arrow: &str) -> Button {
    let content = Grid::new()
        .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
        .column_spacing(16.0)
        .children((
            icon.into(),
            caption(title, description),
            glyph(arrow, 12.0).grid_column(2),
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
    let title = TextBlock::new()
        .text(title)
        .text_wrapping(TextWrapping::Wrap);
    let mut text = vec![View::from(title)];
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
