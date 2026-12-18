//! Other hosts: a winit window, which copies the shown lease's picture into
//! a softbuffer surface, fitted and centered with black bars, and shows the
//! guest's pointer as a cursor of the host's.
use super::{Frames, Input};
use softbuffer::{Context, Surface};
use std::{
    num::NonZeroU32,
    rc::Rc,
    sync::{Arc, Mutex},
};
use thufur_vmm::host::display::{PointerImage, Shown as Picture};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
    keyboard::{KeyCode, PhysicalKey},
    window::{Cursor, CustomCursor, Window, WindowId},
};

struct GuestPointer {
    rgba: Vec<u8>,
    width: u16,
    height: u16,
    hot: (u16, u16),
}

enum Message {
    Show(Arc<Frames>),
    Pointer(Option<GuestPointer>),
    Stop,
}

static PROXY: Mutex<Option<EventLoopProxy<Message>>> = Mutex::new(None);

fn send(message: Message) {
    if let Some(proxy) = &*PROXY.lock().unwrap() {
        let _ = proxy.send_event(message);
    }
}

pub struct Events(EventLoop<Message>);

pub fn open() -> Result<Events, String> {
    let events = EventLoop::with_user_event()
        .build()
        .map_err(|e| format!("no window: {e}"))?;
    *PROXY.lock().unwrap() = Some(events.create_proxy());
    Ok(Events(events))
}

pub fn run(
    events: Events,
    title: &str,
    width: u32,
    height: u32,
    input: Arc<Input>,
) -> Result<(), String> {
    let mut app = App {
        title: title.into(),
        size: PhysicalSize::new(width, height),
        input,
        shown: None,
        error: None,
        picture: None,
        at: (0, 0),
        buttons: 0,
        wheel: (0.0, 0.0),
    };
    let result = events.0.run_app(&mut app);
    PROXY.lock().unwrap().take();
    result.map_err(|e| format!("the window failed: {e}"))?;
    app.error.map_or(Ok(()), Err)
}

pub(super) fn redraw(frames: Arc<Frames>) {
    send(Message::Show(frames));
}

/// Shows the guest's pointer as the host's over the picture, or none while
/// the guest hides it, from any thread.
pub fn pointer(image: Option<&PointerImage>) {
    let pointer = image.and_then(|image| {
        Some(GuestPointer {
            rgba: image
                .pixels
                .iter()
                .flat_map(|&argb| {
                    let [b, g, r, a] = argb.to_le_bytes();
                    [r, g, b, a]
                })
                .collect(),
            width: image.width.try_into().ok()?,
            height: image.height.try_into().ok()?,
            hot: (image.hot.0.try_into().ok()?, image.hot.1.try_into().ok()?),
        })
    });
    send(Message::Pointer(pointer));
}

/// The refresh the guest's display gets; winit tells a monitor's only once
/// its event loop runs, after the guest asked.
pub fn refresh() -> u32 {
    60_000
}

/// Ends [`run`] from any thread.
pub fn stop() {
    send(Message::Stop);
}

struct Shown {
    window: Rc<Window>,
    surface: Surface<Rc<Window>, Rc<Window>>,
}

struct App {
    title: String,
    size: PhysicalSize<u32>,
    input: Arc<Input>,
    shown: Option<Shown>,
    error: Option<String>,
    picture: Option<Picture>,
    /// The pointer's last position over the picture.
    at: (u16, u16),
    buttons: u8,
    /// Pixel scrolling not yet sent as detents.
    wheel: (f64, f64),
}

impl App {
    /// Where the picture lies in the window: its origin and size.
    fn fitted(image: &Picture, window: PhysicalSize<u32>) -> Option<(u32, u32, u32, u32)> {
        if image.width == 0 || image.height == 0 || window.width == 0 || window.height == 0 {
            return None;
        }
        let scale = (f64::from(window.width) / f64::from(image.width))
            .min(f64::from(window.height) / f64::from(image.height));
        let width = ((f64::from(image.width) * scale) as u32).clamp(1, window.width);
        let height = ((f64::from(image.height) * scale) as u32).clamp(1, window.height);
        Some((
            (window.width - width) / 2,
            (window.height - height) / 2,
            width,
            height,
        ))
    }

    fn draw(&mut self) {
        let Some(shown) = &mut self.shown else {
            return;
        };
        let size = shown.window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return;
        };
        if shown.surface.resize(width, height).is_err() {
            return;
        }
        let Ok(mut buffer) = shown.surface.buffer_mut() else {
            return;
        };
        if let Some(image) = &self.picture
            && let Some((x, y, w, h)) = Self::fitted(image, size)
        {
            if (w, h) != (size.width, size.height) {
                buffer.fill(0);
            }
            for row in 0..h {
                let from = (u64::from(row) * u64::from(image.height) / u64::from(h)) as usize;
                let source = image.row(from);
                let start = (y + row) as usize * size.width as usize + x as usize;
                let line = &mut buffer[start..start + w as usize];
                if w == image.width {
                    for (target, pixel) in line.iter_mut().zip(source) {
                        *target = u32::from_le_bytes(*pixel) & 0x00ff_ffff;
                    }
                } else {
                    for (column, target) in line.iter_mut().enumerate() {
                        let at = (column as u64 * u64::from(image.width) / u64::from(w)) as usize;
                        *target = u32::from_le_bytes(source[at]) & 0x00ff_ffff;
                    }
                }
            }
        } else {
            buffer.fill(0);
        }
        let _ = buffer.present();
    }

    /// Sends the pointer's position in 0...32767 on each axis, top-left
    /// first.
    fn moved(&mut self, x: f64, y: f64) {
        let (Some(shown), Some(image)) = (&self.shown, &self.picture) else {
            return;
        };
        let Some((left, top, width, height)) = Self::fitted(image, shown.window.inner_size())
        else {
            return;
        };
        let x = (x - f64::from(left)) / f64::from(width);
        let y = (y - f64::from(top)) / f64::from(height);
        // A held button keeps the drag going past the picture's edges.
        if self.buttons == 0 && !((0.0..1.0).contains(&x) && (0.0..1.0).contains(&y)) {
            return;
        }
        let axis = |value: f64| (value.clamp(0.0, 1.0) * 32767.0) as u16;
        self.at = (axis(x), axis(y));
        self.input.pointer(self.at.0, self.at.1, self.buttons);
    }
}

impl ApplicationHandler<Message> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.shown.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title(&self.title)
            .with_inner_size(self.size);
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Rc::new(window),
            Err(error) => {
                self.error = Some(format!("no window: {error}"));
                event_loop.exit();
                return;
            }
        };
        let surface = Context::new(Rc::clone(&window))
            .and_then(|context| Surface::new(&context, Rc::clone(&window)));
        match surface {
            Ok(surface) => self.shown = Some(Shown { window, surface }),
            Err(error) => {
                self.error = Some(format!("no window surface: {error}"));
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, message: Message) {
        match message {
            Message::Show(frames) => {
                self.picture = frames.take();
                if let Some(shown) = &self.shown {
                    shown.window.request_redraw();
                }
            }
            Message::Pointer(pointer) => {
                let Some(shown) = &self.shown else {
                    return;
                };
                let cursor = pointer.and_then(|p| {
                    CustomCursor::from_rgba(p.rgba, p.width, p.height, p.hot.0, p.hot.1).ok()
                });
                match cursor {
                    Some(cursor) => {
                        let cursor = event_loop.create_custom_cursor(cursor);
                        shown.window.set_cursor(Cursor::Custom(cursor));
                        shown.window.set_cursor_visible(true);
                    }
                    None => shown.window.set_cursor_visible(false),
                }
            }
            Message::Stop => event_loop.exit(),
        }
    }

    fn window_event(&mut self, _event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.input.close(),
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::Resized(_) => {
                if let Some(shown) = &self.shown {
                    shown.window.request_redraw();
                }
            }
            WindowEvent::Focused(focused) => self.input.focus(focused),
            WindowEvent::KeyboardInput { event, .. } if !event.repeat => {
                if let PhysicalKey::Code(code) = event.physical_key
                    && let Some(usage) = usage(code)
                {
                    self.input
                        .usage(usage, event.state == ElementState::Pressed);
                }
            }
            WindowEvent::CursorMoved { position, .. } => self.moved(position.x, position.y),
            WindowEvent::MouseInput { state, button, .. } => {
                let bit = match button {
                    MouseButton::Left => 1,
                    MouseButton::Right => 2,
                    MouseButton::Middle => 4,
                    _ => return,
                };
                match state {
                    ElementState::Pressed => self.buttons |= bit,
                    ElementState::Released => self.buttons &= !bit,
                }
                self.input.pointer(self.at.0, self.at.1, self.buttons);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (x, y) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (f64::from(x), f64::from(y)),
                    // Ten pixels of a touchpad's a detent.
                    MouseScrollDelta::PixelDelta(at) => (at.x / 10.0, at.y / 10.0),
                };
                let (mut sx, mut sy) = self.wheel;
                sx += x;
                sy += y;
                let vertical = sy.trunc().clamp(-127.0, 127.0) as i8;
                let horizontal = sx.trunc().clamp(-127.0, 127.0) as i8;
                self.wheel = (sx - f64::from(horizontal), sy - f64::from(vertical));
                if vertical != 0 || horizontal != 0 {
                    self.input.scroll(vertical, horizontal);
                }
            }
            _ => {}
        }
    }
}

/// The USB HID keyboard usage of a physical key.
fn usage(code: KeyCode) -> Option<u8> {
    use KeyCode::*;
    Some(match code {
        KeyA => 0x04,
        KeyB => 0x05,
        KeyC => 0x06,
        KeyD => 0x07,
        KeyE => 0x08,
        KeyF => 0x09,
        KeyG => 0x0a,
        KeyH => 0x0b,
        KeyI => 0x0c,
        KeyJ => 0x0d,
        KeyK => 0x0e,
        KeyL => 0x0f,
        KeyM => 0x10,
        KeyN => 0x11,
        KeyO => 0x12,
        KeyP => 0x13,
        KeyQ => 0x14,
        KeyR => 0x15,
        KeyS => 0x16,
        KeyT => 0x17,
        KeyU => 0x18,
        KeyV => 0x19,
        KeyW => 0x1a,
        KeyX => 0x1b,
        KeyY => 0x1c,
        KeyZ => 0x1d,
        Digit1 => 0x1e,
        Digit2 => 0x1f,
        Digit3 => 0x20,
        Digit4 => 0x21,
        Digit5 => 0x22,
        Digit6 => 0x23,
        Digit7 => 0x24,
        Digit8 => 0x25,
        Digit9 => 0x26,
        Digit0 => 0x27,
        Enter => 0x28,
        Escape => 0x29,
        Backspace => 0x2a,
        Tab => 0x2b,
        Space => 0x2c,
        Minus => 0x2d,
        Equal => 0x2e,
        BracketLeft => 0x2f,
        BracketRight => 0x30,
        Backslash => 0x31,
        Semicolon => 0x33,
        Quote => 0x34,
        Backquote => 0x35,
        Comma => 0x36,
        Period => 0x37,
        Slash => 0x38,
        CapsLock => 0x39,
        F1 => 0x3a,
        F2 => 0x3b,
        F3 => 0x3c,
        F4 => 0x3d,
        F5 => 0x3e,
        F6 => 0x3f,
        F7 => 0x40,
        F8 => 0x41,
        F9 => 0x42,
        F10 => 0x43,
        F11 => 0x44,
        F12 => 0x45,
        PrintScreen => 0x46,
        ScrollLock => 0x47,
        Pause => 0x48,
        Insert => 0x49,
        Home => 0x4a,
        PageUp => 0x4b,
        Delete => 0x4c,
        End => 0x4d,
        PageDown => 0x4e,
        ArrowRight => 0x4f,
        ArrowLeft => 0x50,
        ArrowDown => 0x51,
        ArrowUp => 0x52,
        NumLock => 0x53,
        NumpadDivide => 0x54,
        NumpadMultiply => 0x55,
        NumpadSubtract => 0x56,
        NumpadAdd => 0x57,
        NumpadEnter => 0x58,
        Numpad1 => 0x59,
        Numpad2 => 0x5a,
        Numpad3 => 0x5b,
        Numpad4 => 0x5c,
        Numpad5 => 0x5d,
        Numpad6 => 0x5e,
        Numpad7 => 0x5f,
        Numpad8 => 0x60,
        Numpad9 => 0x61,
        Numpad0 => 0x62,
        NumpadDecimal => 0x63,
        IntlBackslash => 0x64,
        ContextMenu => 0x65,
        NumpadEqual => 0x67,
        F13 => 0x68,
        F14 => 0x69,
        F15 => 0x6a,
        F16 => 0x6b,
        F17 => 0x6c,
        F18 => 0x6d,
        F19 => 0x6e,
        F20 => 0x6f,
        F21 => 0x70,
        F22 => 0x71,
        F23 => 0x72,
        F24 => 0x73,
        IntlRo => 0x87,
        KanaMode => 0x88,
        IntlYen => 0x89,
        Convert => 0x8a,
        NonConvert => 0x8b,
        Lang1 => 0x90,
        Lang2 => 0x91,
        ControlLeft => 0xe0,
        ShiftLeft => 0xe1,
        AltLeft => 0xe2,
        SuperLeft => 0xe3,
        ControlRight => 0xe4,
        ShiftRight => 0xe5,
        AltRight => 0xe6,
        SuperRight => 0xe7,
        _ => return None,
    })
}
