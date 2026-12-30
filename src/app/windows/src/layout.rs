use crate::{i18n::tr, icons, window};
use std::{sync::LazyLock, time::Duration};
use windows_reactor::*;

pub fn title_bar<C: Component>(context: &mut ViewContext<C>, title: String) -> TitleBar {
    context.window_title(title.clone());
    TitleBar::new()
        .title(title)
        .icon(Icon::image_svg(icons::app()))
}

pub fn window_frame(title_bar: TitleBar, content: impl Into<View>) -> View {
    Grid::new()
        .rows([GridLength::Auto, GridLength::STAR])
        .children((title_bar, Border::new().grid_row(1).content(content)))
        .into()
}

const WIDTH: f64 = 1064.0;

pub fn page_header(narrow: bool, title: &str) -> TextBlock {
    TextBlock::new()
        .text(title)
        .font_size(if narrow { 20.0 } else { 28.0 })
        .font_weight(FontWeight::SEMI_BOLD)
        .text_trimming(TextTrimming::CharacterEllipsis)
}

pub fn notice(severity: InfoBarSeverity, message: impl AsRef<str>) -> InfoBar {
    InfoBar::new()
        .message(message)
        .severity(severity)
        .is_closable(false)
        .is_open(true)
}

pub fn failure((message, dismissible): (String, bool), dismiss: Callback<()>) -> InfoBar {
    let bar = notice(InfoBarSeverity::Error, &message)
        .automation_name(format!("{} {message}", tr("ErrorTitle")));
    if dismissible {
        bar.is_closable(true).on_closed(dismiss)
    } else {
        bar
    }
}

pub fn breadcrumb<const N: usize>(
    narrow: bool,
    parents: [(&str, Callback<()>); N],
    title: &str,
) -> View {
    let mut links = Vec::with_capacity(2 * N);
    for (name, back) in parents {
        let parent = Button::new()
            .style(ButtonStyle::Subtle)
            // Offset the button border so a title becoming a link stays put.
            .padding(Thickness::new(8.0, 0.0, 8.0, 0.0))
            .margin(Thickness::new(-9.0, -1.0, -1.0, -1.0))
            .min_height(0.0)
            .max_width(if narrow { 160.0 } else { 480.0 })
            .content(page_header(narrow, name).opacity(0.7))
            .automation_name(name)
            .on_click(back);
        let chevron = FontIcon::new()
            .glyph(icons::CHEVRON_RIGHT)
            .font_size(if narrow { 12.0 } else { 16.0 })
            .opacity(0.7)
            .margin(Thickness::new(4.0, 0.0, 12.0, 0.0))
            .vertical_alignment(VerticalAlignment::Center);
        links.extend([View::from(parent), chevron.into()]);
    }
    let path = StackPanel::new()
        .orientation(Orientation::Horizontal)
        .children(links);
    Grid::new()
        .columns([GridLength::Auto, GridLength::STAR])
        .children((path, page_header(narrow, title).grid_column(1)))
        .into()
}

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

pub fn page_side(narrow: bool) -> f64 {
    if narrow { 16.0 } else { 36.0 }
}

pub fn page(
    narrow: bool,
    header: impl Into<View>,
    children: impl IntoIterator<Item = KeyedView>,
) -> View {
    let side = page_side(narrow);
    let column = StackPanel::new()
        .spacing(12.0)
        .max_width(WIDTH)
        .margin(Thickness::new(side, 0.0, side, 36.0))
        .keyed_children(children);
    let body = ScrollView::new().content(Border::new().content(column));
    frame(narrow, header, body)
}

pub fn centered_page(narrow: bool, header: impl Into<View>, content: impl Into<View>) -> View {
    let side = page_side(narrow);
    let body = Border::new()
        .margin(Thickness::new(side, 0.0, side, 36.0))
        .content(centered(content));
    frame(narrow, header, body)
}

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
            Border::new().grid_row(1).content(sliding(body)),
        ))
        .into()
}

/// The key identifies a page. Its depth or tab index determines the slide direction.
pub fn enter(key: impl Into<Key>, position: usize, content: View) -> View {
    View::component::<Pages>(Page {
        key: key.into(),
        position,
        content,
    })
}

#[derive(Clone, PartialEq)]
struct Page {
    key: Key,
    position: usize,
    content: View,
}

const EXIT: Duration = Duration::from_millis(200);
const ENTER: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, PartialEq)]
enum Motion {
    Start(f64),
    Exit(f64),
    Rest,
}

static MOTION: LazyLock<Context<Motion>> = LazyLock::new(|| Context::new(Motion::Rest));

/// Only the page body moves. Breadcrumbs and command bars stay in place.
pub fn sliding(body: impl Into<View>) -> View {
    View::component::<Body>(body.into())
}

struct Body;

impl Component for Body {
    type Input = View;
    type Message = ();

    fn create(_: &View, _: &ComponentContext<Self>) -> Self {
        Self
    }

    fn view(&self, body: &View, context: &mut ViewContext<Self>) -> View {
        let layer = Border::new().content(body.clone());
        match context.use_context(&MOTION) {
            Motion::Start(x) => layer.translation(x, 0.0),
            Motion::Exit(x) => layer.translation_transition(EXIT).translation(x, 0.0),
            Motion::Rest => layer.translation_transition(ENTER).translation(0.0, 0.0),
        }
        .into()
    }
}

struct Pages {
    current: Page,
    previous: Option<Page>,
    moving: bool,
    timer: Option<ComponentTimer>,
}

#[derive(Clone)]
enum Step {
    Mounted,
    Slide,
    Reveal,
}

impl Component for Pages {
    type Input = Page;
    type Message = Step;

    fn create(input: &Page, _: &ComponentContext<Self>) -> Self {
        Self {
            current: input.clone(),
            previous: None,
            moving: false,
            timer: None,
        }
    }

    fn input_changed(&mut self, input: &Page, _: &ComponentContext<Self>) {
        let old = std::mem::replace(&mut self.current, input.clone());
        if old.key == input.key {
            return;
        }
        if self.previous.take().is_some() {
            self.timer = None;
        } else if window::animates() {
            self.previous = Some(old);
            self.moving = false;
        }
    }

    fn update(&mut self, step: Step, context: &ComponentContext<Self>) {
        if self.previous.is_none() {
            return;
        }
        self.timer = match step {
            // Give WinUI a frame to lay out the starting position after mounting both pages.
            Step::Mounted => Some(context.set_timeout(Duration::from_millis(16), Step::Slide)),
            Step::Slide => {
                self.moving = true;
                // Reveal the moving page before the outgoing slide comes to rest.
                Some(context.set_timeout(ENTER / 2, Step::Reveal))
            }
            Step::Reveal => {
                self.previous = None;
                None
            }
        };
    }

    fn view(&self, current: &Page, context: &mut ViewContext<Self>) -> View {
        let layer = |page: &Page, motion, opacity| {
            let content = provide(&MOTION, motion, page.content.clone());
            keyed(
                page.key.clone(),
                Border::new().opacity(opacity).content(content),
            )
        };
        let Some(previous) = &self.previous else {
            return Grid::new()
                .keyed_children([layer(current, Motion::Rest, 1.0)])
                .into();
        };
        let direction = if current.position > previous.position {
            1.0
        } else {
            -1.0
        };
        let (from, to) = if self.moving {
            (Motion::Exit(-150.0 * direction), Motion::Rest)
        } else {
            let mounted = context.message(Step::Mounted);
            context.use_effect("slide", (), move || {
                mounted.call(());
                None
            });
            (Motion::Rest, Motion::Start(200.0 * direction))
        };
        // At zero opacity WinUI can defer drawing long pages until the slide starts.
        Grid::new()
            .is_hit_test_visible(false)
            .keyed_children([layer(previous, from, 1.0), layer(current, to, 1.0 / 255.0)])
            .into()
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
