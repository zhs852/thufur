//! The guest's player in the header bar: a button with its artwork, and the
//! track, transport and timeline below it.
use crate::i18n::gettext;
use adw::prelude::*;
use gtk::{gdk, glib, graphene, gsk};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};
use thufur_manager::{
    MachineView, Manager, Request,
    desktop::now_playing::{MediaCommand, Playback, Player, commands, position_us},
    session::Status,
};
use uuid::Uuid;

const ARTWORK: i32 = 112;
const BUTTON_ARTWORK: i32 = 22;
/// How often an open panel moves its timeline on.
const TICK: Duration = Duration::from_millis(250);
/// How long the slider rests before the guest's player seeks to it.
const SETTLE: Duration = Duration::from_millis(200);

pub struct NowPlaying {
    pub button: gtk::MenuButton,
    icon: gtk::Image,
    picture: gtk::Image,
    title: gtk::Label,
    subtitle: gtk::Label,
    previous: gtk::Button,
    toggle: gtk::Button,
    toggle_icon: gtk::Image,
    next: gtk::Button,
    timeline: gtk::Box,
    slider: gtk::Scale,
    elapsed: gtk::Label,
    duration: gtk::Label,
    send: Rc<dyn Fn(Request)>,
    id: Uuid,
    player: RefCell<Player>,
    /// When the player's position was true.
    at: Cell<Instant>,
    /// The report shown, by when it came.
    reported: Cell<Option<Instant>>,
    /// The number of the artwork shown.
    artwork: Cell<u64>,
    /// Where the user has the slider, in seconds, until the player seeks.
    dragged: Cell<Option<f64>>,
}

impl NowPlaying {
    pub fn new(send: Rc<dyn Fn(Request)>, id: Uuid) -> Rc<Self> {
        let image = |size| {
            gtk::Image::builder()
                .width_request(size)
                .height_request(size)
                // The round corners are the box's, which must not be taller.
                .valign(gtk::Align::Center)
                .overflow(gtk::Overflow::Hidden)
                .css_classes(["artwork"])
                .build()
        };
        let line = |class| {
            gtk::Label::builder()
                .xalign(0.0)
                .hexpand(true)
                .max_width_chars(1)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes([class])
                .build()
        };
        let time = || {
            gtk::Label::builder()
                .css_classes(["caption", "numeric", "dim-label"])
                .build()
        };
        let button = |icon: &gtk::Image| {
            gtk::Button::builder()
                .child(icon)
                .valign(gtk::Align::Center)
                .css_classes(["flat", "circular", "image-button"])
                .build()
        };
        let skip = |icon, label: &str| {
            let button = button(&gtk::Image::from_icon_name(icon));
            button.set_tooltip_text(Some(label));
            button
        };

        let (title, subtitle) = (line("heading"), line("dim-label"));
        let toggle_icon = gtk::Image::builder().pixel_size(24).build();
        let toggle = button(&toggle_icon);
        let previous = skip("media-skip-backward-symbolic", gettext("Previous Track"));
        let next = skip("media-skip-forward-symbolic", gettext("Next Track"));
        let transport = gtk::Box::builder()
            .spacing(18)
            .halign(gtk::Align::Center)
            .vexpand(true)
            .build();
        for button in [&previous, &toggle, &next] {
            transport.append(button);
        }

        let slider = gtk::Scale::builder()
            .adjustment(&gtk::Adjustment::new(0.0, 0.0, 1.0, 5.0, 15.0, 0.0))
            .build();
        let (elapsed, duration) = (time(), time());
        let times = gtk::CenterBox::new();
        times.set_start_widget(Some(&elapsed));
        times.set_end_widget(Some(&duration));
        let timeline = gtk::Box::new(gtk::Orientation::Vertical, 0);
        timeline.append(&slider);
        timeline.append(&times);

        let track = gtk::Box::new(gtk::Orientation::Vertical, 2);
        for part in [title.upcast_ref::<gtk::Widget>(), subtitle.upcast_ref()] {
            track.append(part);
        }
        track.append(&transport);
        track.append(&timeline);
        let picture = image(ARTWORK);
        let panel = gtk::Box::builder()
            .spacing(14)
            .width_request(340)
            .css_classes(["now-playing"])
            .build();
        panel.append(&picture);
        panel.append(&track);
        let popover = gtk::Popover::builder().child(&panel).build();

        let icon = image(BUTTON_ARTWORK);
        let button = gtk::MenuButton::builder()
            .child(&icon)
            .popover(&popover)
            .tooltip_text(gettext("Now Playing"))
            .has_frame(false)
            .css_classes(["now-playing"])
            .visible(false)
            .build();
        let this = Rc::new(Self {
            button,
            icon,
            picture,
            title,
            subtitle,
            previous,
            toggle,
            toggle_icon,
            next,
            timeline,
            slider,
            elapsed,
            duration,
            send,
            id,
            player: RefCell::default(),
            at: Cell::new(Instant::now()),
            reported: Cell::default(),
            artwork: Cell::default(),
            dragged: Cell::default(),
        });
        this.show_artwork(None);
        this.connect(&popover);
        this
    }

    fn connect(self: &Rc<Self>, popover: &gtk::Popover) {
        let weak = Rc::downgrade(self);
        let command = |button: &gtk::Button, command: fn(&Player) -> MediaCommand| {
            let weak = weak.clone();
            button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    let command = command(&this.player.borrow());
                    this.command(command);
                }
            });
        };
        command(&self.previous, |_| MediaCommand::Previous);
        command(&self.toggle, |player| toggle(player).0);
        command(&self.next, |_| MediaCommand::Next);
        self.slider.connect_change_value({
            let weak = weak.clone();
            move |_, _, to| {
                if let Some(this) = weak.upgrade() {
                    this.drag(to);
                }
                glib::Propagation::Stop
            }
        });
        popover.connect_map(move |popover| {
            let (weak, popover) = (weak.clone(), popover.downgrade());
            let move_on = move || {
                let popover = popover.upgrade().filter(|popover| popover.is_mapped());
                let (Some(this), Some(_)) = (weak.upgrade(), popover) else {
                    return glib::ControlFlow::Break;
                };
                this.move_on();
                glib::ControlFlow::Continue
            };
            move_on();
            glib::timeout_add_local(TICK, move_on);
        });
    }

    pub fn follow(&self, manager: &Manager, view: &MachineView) {
        let state = &view.state;
        let player = (state.media.as_ref())
            .filter(|_| state.status == Status::Running)
            .filter(|player| matches!(player.playback, Some(Playback::Playing | Playback::Paused)));
        let Some(player) = player else {
            self.button.popdown();
            self.button.set_visible(false);
            return;
        };
        if self.artwork.replace(state.artwork) != state.artwork {
            self.show_artwork(manager.artwork(self.id));
        }
        if self.reported.replace(state.media_at) != state.media_at {
            self.at.set(state.media_at.unwrap_or_else(Instant::now));
            self.player.replace(player.clone());
            self.show();
        }
        self.button.set_visible(true);
    }

    fn show(&self) {
        let player = self.player.borrow();
        let can = |bit| player.commands & bit != 0;
        self.title.set_label(&player.title);
        let parts = [player.artist.as_str(), &player.album];
        let parts: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();
        self.subtitle.set_label(&parts.join(" – "));
        self.previous.set_sensitive(can(commands::PREVIOUS));
        self.next.set_sensitive(can(commands::NEXT));
        self.toggle.set_sensitive(toggle(&player).1);
        let (icon, label) = if player.playback == Some(Playback::Playing) {
            ("media-playback-pause-symbolic", gettext("Pause"))
        } else {
            ("media-playback-start-symbolic", gettext("Play"))
        };
        self.toggle_icon.set_icon_name(Some(icon));
        self.toggle.set_tooltip_text(Some(label));
        self.timeline.set_visible(player.duration_us.is_some());
        if let Some(duration) = player.duration_us {
            let duration = duration as f64 / 1e6;
            self.slider.adjustment().set_upper(duration.max(1.0));
            self.duration.set_label(&time(Some(duration)));
        }
        let seeks = can(commands::SEEK);
        self.slider.set_can_target(seeks);
        self.slider.set_can_focus(seeks);
        if seeks {
            self.slider.remove_css_class("fixed");
        } else {
            self.slider.add_css_class("fixed");
        }
        drop(player);
        self.move_on();
    }

    /// Moves the timeline on from the last report.
    fn move_on(&self) {
        let position = position_us(&self.player.borrow(), self.at.get().elapsed());
        let elapsed = (self.dragged.get()).or(position.map(|position| position / 1e6));
        self.slider.set_value(elapsed.unwrap_or_default());
        self.elapsed.set_label(&time(elapsed));
    }

    /// Shows `to` on the timeline, and once the slider rests seeks there and
    /// moves on from it until the guest reports its player again.
    fn drag(self: &Rc<Self>, to: f64) {
        let to = to.clamp(0.0, self.slider.adjustment().upper());
        self.dragged.set(Some(to));
        self.move_on();
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(SETTLE, move || {
            if let Some(this) = weak.upgrade().filter(|this| this.dragged.get() == Some(to)) {
                let to = (to * 1e6) as u64;
                this.dragged.take();
                this.player.borrow_mut().position_us = Some((to, 0));
                this.at.set(Instant::now());
                this.command(MediaCommand::Seek(to));
            }
        });
    }

    fn command(&self, command: MediaCommand) {
        (self.send)(Request::Media {
            id: self.id,
            command,
        });
    }

    fn show_artwork(&self, artwork: Option<Vec<u8>>) {
        let texture = artwork
            .and_then(|image| gdk::Texture::from_bytes(&glib::Bytes::from_owned(image)).ok());
        let images = [
            (&self.icon, BUTTON_ARTWORK, 16),
            (&self.picture, ARTWORK, 32),
        ];
        for (image, size, symbol) in images {
            if let Some(square) = texture.as_ref().and_then(|texture| square(texture, size)) {
                image.set_paintable(Some(&square));
                image.set_pixel_size(size);
            } else {
                image.set_icon_name(Some("audio-x-generic-symbolic"));
                image.set_pixel_size(symbol);
            }
        }
    }
}

/// What the play button asks of the player, and whether the player takes it.
fn toggle(player: &Player) -> (MediaCommand, bool) {
    let can = |bit| player.commands & bit != 0;
    match player.playback {
        Some(Playback::Playing) if can(commands::PAUSE) => (MediaCommand::Pause, true),
        Some(Playback::Paused) if can(commands::PLAY) => (MediaCommand::Play, true),
        _ => (MediaCommand::Toggle, can(commands::TOGGLE)),
    }
}

/// The middle of `texture` as a square. A guest's artwork is often many times
/// the size shown, which only a filter with mipmaps keeps smooth.
fn square(texture: &gdk::Texture, side: i32) -> Option<gdk::Paintable> {
    let side = side as f32;
    let (width, height) = (texture.width() as f32, texture.height() as f32);
    let scale = side / width.min(height);
    let (width, height) = (width * scale, height * scale);
    let place = graphene::Rect::new((side - width) / 2.0, (side - height) / 2.0, width, height);
    let snapshot = gtk::Snapshot::new();
    snapshot.push_clip(&graphene::Rect::new(0.0, 0.0, side, side));
    snapshot.append_scaled_texture(texture, gsk::ScalingFilter::Trilinear, &place);
    snapshot.pop();
    snapshot.to_paintable(Some(&graphene::Size::new(side, side)))
}

fn time(seconds: Option<f64>) -> String {
    seconds.map_or_else(
        || "--:--".into(),
        |seconds| format!("{}:{:02}", seconds as u64 / 60, seconds as u64 % 60),
    )
}
