//! The guest's player under the console's button: artwork, track, transport
//! and timeline.
use super::send;
use crate::{i18n::tr, icons};
use std::time::{Duration, Instant};
use thufur_manager::{
    Request,
    desktop::now_playing::{MediaCommand, Playback, Player, commands, position_us},
};
use uuid::Uuid;
use windows_reactor::*;

const ARTWORK: f64 = 96.0;
const TICK: Duration = Duration::from_millis(500);
/// How long the slider rests before the guest's player seeks to it.
const SETTLE: Duration = Duration::from_millis(200);

#[derive(Clone, PartialEq)]
pub struct Input {
    pub id: Uuid,
    pub player: Player,
    /// When the guest reported the player.
    pub at: Instant,
    pub artwork: Option<EncodedImage>,
}

pub struct NowPlaying {
    id: Uuid,
    /// Where the user moved the slider, in seconds, which holds until the
    /// guest reports its player again.
    dragged: Option<(f64, Instant)>,
    settle: Option<ComponentTimer>,
    tick: ComponentTimer,
}

#[derive(Clone)]
pub enum Message {
    Tick,
    Command(MediaCommand),
    Drag(f64, Instant),
    Seek,
}

impl Component for NowPlaying {
    type Input = Input;
    type Message = Message;

    fn create(input: &Input, context: &ComponentContext<Self>) -> Self {
        Self {
            id: input.id,
            dragged: None,
            settle: None,
            tick: context.set_timeout(TICK, Message::Tick),
        }
    }

    fn update(&mut self, message: Message, context: &ComponentContext<Self>) {
        let command = match message {
            Message::Tick => {
                self.tick = context.set_timeout(TICK, Message::Tick);
                return;
            }
            Message::Drag(to, at) => {
                self.dragged = Some((to, at));
                self.settle = Some(context.set_timeout(SETTLE, Message::Seek));
                return;
            }
            Message::Seek => match self.dragged {
                Some((to, _)) => MediaCommand::Seek((to * 1e6) as u64),
                None => return,
            },
            Message::Command(command) => command,
        };
        send(Request::Media {
            id: self.id,
            command,
        });
    }

    fn view(&self, input: &Input, context: &mut ViewContext<Self>) -> View {
        let player = &input.player;
        let can = |command| player.commands & command != 0;
        let button = |glyph, label, enabled, command| {
            icons::button(glyph, label)
                .is_enabled(enabled)
                .on_click(context.message(Message::Command(command)))
                .tooltip(label)
        };
        let (glyph, label, alone, command) = if player.playback == Some(Playback::Playing) {
            let label = tr("CommandPause");
            (icons::PAUSE, label, commands::PAUSE, MediaCommand::Pause)
        } else {
            (icons::PLAY, tr("Play"), commands::PLAY, MediaCommand::Play)
        };
        let command = if can(alone) {
            command
        } else {
            MediaCommand::Toggle
        };
        let transport = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .horizontal_alignment(HorizontalAlignment::Center)
            .children((
                button(
                    icons::PREVIOUS,
                    tr("PreviousTrack"),
                    can(commands::PREVIOUS),
                    MediaCommand::Previous,
                ),
                button(glyph, label, can(alone) || can(commands::TOGGLE), command),
                button(
                    icons::NEXT,
                    tr("NextTrack"),
                    can(commands::NEXT),
                    MediaCommand::Next,
                ),
            ));
        let line = |text: &str| {
            TextBlock::new()
                .text(text)
                .text_trimming(TextTrimming::CharacterEllipsis)
        };
        let track = StackPanel::new()
            .width(220.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                line(&player.title).font_weight(FontWeight::SEMI_BOLD),
                line(&player.artist).opacity(0.7),
                transport.margin(Thickness::new(0.0, 8.0, 0.0, 0.0)),
            ));
        let artwork = input.artwork.as_ref().map(|artwork| {
            let image = Image::new()
                .source_data(artwork.clone())
                .stretch(Stretch::UniformToFill);
            let square = Border::new()
                .corner_radius(4.0)
                .width(ARTWORK)
                .height(ARTWORK)
                .content(image);
            keyed("artwork", square)
        });
        let player = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(16.0)
            .keyed_children(artwork.into_iter().chain([keyed("track", track)]));
        let timeline = (input.player.duration_us).map(|duration| {
            keyed(
                "timeline",
                self.timeline(input, duration as f64 / 1e6, context),
            )
        });
        StackPanel::new()
            .spacing(8.0)
            .keyed_children([keyed("player", player)].into_iter().chain(timeline))
            .into()
    }
}

impl NowPlaying {
    /// The track's position, moved on from the last report.
    fn timeline(&self, input: &Input, duration: f64, context: &ViewContext<Self>) -> Grid {
        let (player, at) = (&input.player, input.at);
        let dragged = self.dragged.filter(|(_, report)| *report == at);
        let elapsed = dragged
            .map(|(to, _)| to)
            .or_else(|| Some(position_us(player, at.elapsed())? / 1e6));
        let time = |seconds: Option<f64>| {
            let text = seconds.map_or_else(
                || "--:--".into(),
                |seconds| format!("{}:{:02}", seconds as u64 / 60, seconds as u64 % 60),
            );
            TextBlock::new()
                .text(text)
                .vertical_alignment(VerticalAlignment::Center)
        };
        Grid::new()
            .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
            .column_spacing(12.0)
            .children((
                time(elapsed),
                Slider::new()
                    .maximum(duration.max(1.0))
                    .value(elapsed.unwrap_or_default())
                    .is_enabled(player.commands & commands::SEEK != 0)
                    .on_value_changed(context.callback(move |to| Message::Drag(to, at)))
                    .grid_column(1),
                time(Some(duration)).grid_column(2),
            ))
    }
}
