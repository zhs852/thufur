//! How a window and its pages are laid out.
use crate::{icons::CHEVRON_RIGHT, window};
use std::time::Duration;
use windows_reactor::*;

/// A title bar that shows Thufur's icon, as the WinUI Gallery's does.
pub fn title_bar<C: Component>(context: &mut ViewContext<C>, title: String) -> TitleBar {
    context.window_title(title.clone());
    let icon = ImageSource::svg(EncodedImage::new(
        &include_bytes!("../Assets/thufur.svg")[..],
    ));
    TitleBar::new().title(title).icon(Icon::image(icon))
}

pub fn window_frame(title_bar: TitleBar, content: impl Into<View>) -> View {
    Grid::new()
        .rows([GridLength::Auto, GridLength::STAR])
        .children((title_bar, Border::new().grid_row(1).content(content)))
        .into()
}

const WIDTH: f64 = 1064.0;

pub fn page_header(title: &str) -> TextBlock {
    TextBlock::new()
        .text(title)
        .font_size(28.0)
        .font_weight(FontWeight::SEMI_BOLD)
        .text_trimming(TextTrimming::CharacterEllipsis)
}

/// The header of a page within `parent`, whose name leads back, as in
/// Windows' settings. WinUI's own bar only shows small text here.
pub fn breadcrumb(narrow: bool, parent: &str, title: &str, back: Callback<()>) -> View {
    let parent = Button::new()
        .style(ButtonStyle::Subtle)
        .padding(Thickness::new(8.0, 0.0, 8.0, 4.0))
        .margin(Thickness::new(-8.0, 0.0, 0.0, 0.0))
        .max_width(if narrow { 160.0 } else { 480.0 })
        .content(page_header(parent).opacity(0.7))
        .automation_name(parent)
        .on_click(back);
    let chevron = FontIcon::new()
        .glyph(CHEVRON_RIGHT)
        .font_size(16.0)
        .opacity(0.7)
        .margin(Thickness::new(4.0, 4.0, 12.0, 0.0))
        .grid_column(1)
        .vertical_alignment(VerticalAlignment::Center);
    Grid::new()
        .columns([GridLength::Auto, GridLength::Auto, GridLength::STAR])
        .children((parent, chevron, page_header(title).grid_column(2)))
        .into()
}

/// A header with its commands at the end, or below it in a narrow window.
pub fn command_header(narrow: bool, title: impl Into<View>, commands: StackPanel) -> View {
    let (title, commands) = (
        title.into(),
        commands.vertical_alignment(VerticalAlignment::Center),
    );
    if narrow {
        Grid::new()
            .rows([GridLength::Auto, GridLength::Auto])
            .row_spacing(12.0)
            .children((title, commands.grid_row(1)))
    } else {
        Grid::new()
            .columns([GridLength::STAR, GridLength::Auto])
            .column_spacing(16.0)
            .children((title, commands.grid_column(1)))
    }
    .into()
}

/// The margin beside a page.
pub fn page_side(narrow: bool) -> f64 {
    if narrow { 16.0 } else { 36.0 }
}

/// The WinUI Gallery's page layout: the header stays above what scrolls.
pub fn page(narrow: bool, header: impl Into<View>, children: Vec<View>) -> View {
    let side = page_side(narrow);
    let column = StackPanel::new()
        .spacing(8.0)
        .max_width(WIDTH)
        .margin(Thickness::new(side, 0.0, side, 36.0))
        .children(children);
    // A scroll viewer misplaces content that is as wide as it may be.
    let body = ScrollViewer::new().content(Border::new().content(column));
    frame(narrow, header, body)
}

/// A page that shows only `content`, in its middle.
pub fn centered_page(narrow: bool, header: impl Into<View>, content: impl Into<View>) -> View {
    let side = page_side(narrow);
    let body = Border::new()
        .margin(Thickness::new(side, 0.0, side, 36.0))
        .content(centered(content));
    frame(narrow, header, body)
}

/// A page whose content fills it.
pub fn filled_page(narrow: bool, header: impl Into<View>, content: impl Into<View>) -> View {
    let side = page_side(narrow);
    let body = Border::new()
        .max_width(WIDTH)
        .margin(Thickness::new(side, 0.0, side, 24.0))
        .background(ThemeBrush::CardBackground)
        .border_brush(ThemeBrush::CardStroke)
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(CornerRadius::uniform(4.0))
        .content(content);
    frame(narrow, header, body)
}

fn frame(narrow: bool, header: impl Into<View>, body: impl Into<View>) -> View {
    let side = page_side(narrow);
    Grid::new()
        .rows([GridLength::Auto, GridLength::STAR])
        .children((
            Border::new()
                .max_width(WIDTH)
                .margin(Thickness::new(side, 24.0, side, 16.0))
                .content(header),
            Border::new().grid_row(1).content(body),
        ))
        .into()
}

/// Where what a page shows comes from.
#[derive(Clone, Copy, PartialEq)]
pub enum Entrance {
    Below,
    Left,
    Right,
}

/// Brings `content` in once, as Windows' settings do between pages.
pub fn enter(entrance: Option<Entrance>, content: View) -> View {
    View::component::<Entering>((entrance, content))
}

struct Entering {
    offset: f64,
    _arrival: Option<ComponentTimer>,
}

impl Component for Entering {
    type Input = (Option<Entrance>, View);
    type Message = ();

    fn create(&(entrance, _): &Self::Input, context: &ComponentContext<Self>) -> Self {
        let offset = match entrance {
            Some(Entrance::Left) if window::animates() => -120.0,
            Some(Entrance::Right) if window::animates() => 120.0,
            _ => 0.0,
        };
        // WinUI only animates a change to what already shows.
        let arrival = (offset != 0.0).then(|| context.set_timeout(Duration::from_millis(10), ()));
        Self {
            offset,
            _arrival: arrival,
        }
    }

    fn update(&mut self, _message: (), _context: &ComponentContext<Self>) {
        self.offset = 0.0;
    }

    fn view(&self, (entrance, content): &Self::Input, _context: &mut ViewContext<Self>) -> View {
        let border = Border::new()
            .translation(self.offset, 0.0)
            .opacity(if self.offset == 0.0 { 1.0 } else { 0.0 })
            .translation_transition(Duration::from_millis(250))
            .opacity_transition(Duration::from_millis(150))
            .content(content.clone());
        if *entrance == Some(Entrance::Below) {
            border.transitions([ThemeTransition::Entrance]).into()
        } else {
            border.into()
        }
    }
}

pub fn secondary(text: &str) -> TextBlock {
    TextBlock::new().text(text).font_size(12.0).opacity(0.7)
}

pub fn monospace(text: &str) -> TextBlock {
    TextBlock::new()
        .text(text)
        .font_family("Cascadia Mono, Consolas")
        .font_size(12.0)
}

pub fn centered(content: impl Into<View>) -> View {
    Border::new()
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Center)
        .content(content)
        .into()
}
