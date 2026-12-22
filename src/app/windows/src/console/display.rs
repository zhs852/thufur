//! The guest's displays: the sizes they are offered, and what the console
//! says over one that shows nothing.
use super::{Console, Message, send};
use crate::{app::shared, i18n::tr, monitor};
use std::time::Duration;
use thufur_manager::{MachineView, Request, config::Guest, display::Info, session::Status};
use windows_reactor::*;

/// In millihertz, for a display that does not tell its own.
pub(super) const REFRESH: u32 = 60_000;

/// How long a screen is dark before the console says so, longer than a
/// guest's change of mode or a reset leaves it.
const GRACE: Duration = Duration::from_secs(1);

/// What the guest's screen shows, which the console says once it has been
/// dark for a while.
#[derive(Clone, Default, PartialEq)]
pub(super) enum Signal {
    #[default]
    On,
    None,
    /// The guest turned these heads off.
    Off(Vec<u32>),
}

impl Console {
    pub(super) fn follow_signal(&mut self, context: &ComponentContext<Self>) {
        let Some(view) = &self.view else {
            return;
        };
        let (state, screen) = (&view.state, self.screen.borrow());
        let frames = screen.snapshot.as_ref().map(|s| &s.frames[..]);
        let signal = if !matches!(state.status, Status::Running | Status::Paused)
            || !view.machine.config.graphics.enabled
            || shared().operation(self.id).is_some()
        {
            Signal::On
        } else if let Some(frames @ [_, ..]) = frames.filter(|_| !state.asleep) {
            let off: Vec<_> = (frames.iter().filter(|frame| frame.off()))
                .map(|frame| frame.head())
                .collect();
            if off.is_empty() {
                Signal::On
            } else {
                Signal::Off(off)
            }
        } else {
            Signal::None
        };
        drop(screen);
        let signal = (signal, state.resets, state.asleep);
        if signal != self.signal {
            self.dark = signal.0 != Signal::On && state.asleep;
            self.grace = (signal.0 != Signal::On && !self.dark)
                .then(|| context.set_timeout(GRACE, Message::Dark));
            self.signal = signal;
        }
    }

    /// Tells the guest the size of its displays: the window's when it
    /// follows that, or else the monitor's, once, since a size told anew
    /// would replace the one chosen in the guest.
    pub(super) fn send_size(&mut self) {
        let on = self.ready && !self.seamless.on();
        let Some(view) = self.view.as_ref().filter(|_| on) else {
            return;
        };
        let config = &view.machine.config;
        let follows = config.graphics.resizes() && config.guest.kind != Guest::BlackBerry10;
        if !follows && self.sized {
            return;
        }
        let screen = self.screen.borrow();
        let metrics = screen.metrics;
        // Its first drawing sends the size.
        if metrics.width == 0.0 || metrics.height == 0.0 {
            return;
        }
        let monitor = monitor::of(self.window);
        let scale = f64::from(if self.physical { metrics.scale } else { 1.0 });
        let window = [metrics.width, metrics.height].map(|dips| f64::from(dips) * scale);
        let fixed = (monitor.as_ref()).map_or(window, |monitor| {
            monitor
                .size
                .map(|pixels| f64::from(pixels) * scale / f64::from(metrics.scale))
        });
        let desktop = (screen.snapshot.as_ref()).map(|s| [s.width as f64, s.height as f64]);
        let mut heads: Vec<_> = (screen.heads())
            .map(|(head, _, size)| {
                let share = |i: usize| desktop.map_or(1.0, |all| size[i] as f64 / all[i]);
                (head, [window[0] * share(0), window[1] * share(1)])
            })
            .collect();
        if heads.is_empty() {
            heads.push((0, window));
        }
        for (head, size) in heads {
            let [width, height] =
                (if follows { size } else { fixed }).map(|pixels| pixels.round() as u32);
            send(Request::DisplayInfo {
                id: self.id,
                info: Info {
                    head,
                    width,
                    height,
                    refresh: (monitor.as_ref())
                        .and_then(|monitor| monitor.refresh)
                        .unwrap_or(REFRESH),
                },
            });
        }
        self.sized = true;
    }

    /// Says over the screen what it lacks, which still takes input, as a key
    /// may wake the guest.
    pub(super) fn notices(&self, view: &MachineView) -> Vec<KeyedView> {
        let notice = |text: &str, detail: Option<&String>| {
            let line = |text: &str| {
                TextBlock::new()
                    .text(text)
                    .foreground(Color::rgb(255, 255, 255))
                    .horizontal_alignment(HorizontalAlignment::Center)
            };
            let mut lines = vec![View::from(line(text))];
            lines.extend(detail.map(|detail| line(detail).opacity(0.7).into()));
            Border::new().background(Color::rgb(0, 0, 0)).content(
                StackPanel::new()
                    .spacing(4.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .children(lines),
            )
        };
        if !view.machine.config.graphics.enabled {
            let notice = notice(tr("NoDisplay"), view.state.address());
            return vec![keyed("no-display", notice)];
        }
        match &self.signal.0 {
            Signal::None if self.dark => vec![keyed("no-signal", notice(tr("NoSignal"), None))],
            Signal::Off(heads) if self.dark => {
                let screen = self.screen.borrow();
                let frames = screen.snapshot.iter().flat_map(|s| &s.frames);
                (frames.filter(|frame| heads.contains(&frame.head())))
                    .filter_map(|frame| {
                        let [left, top, width, height] = screen.placed(frame)?;
                        let notice = notice(tr("DisplayOff"), None)
                            .width(width)
                            .height(height)
                            .margin(Thickness::new(left, top, 0.0, 0.0))
                            .horizontal_alignment(HorizontalAlignment::Left)
                            .vertical_alignment(VerticalAlignment::Top);
                        Some(keyed(format!("off:{}", frame.head()), notice))
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}
