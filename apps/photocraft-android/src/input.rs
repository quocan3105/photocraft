//! Input winit 0.30 does not forward on Android: the mouse and touchpad, the S Pen in the air with its button, tilt and
//! eraser, and text from an input method. `MainActivity` writes each event as a line into a named pipe, before it passes
//! the touch events themselves on through GameActivity, so what a frame reads here is never behind its touches.
//!
//! Modifier keys do arrive through winit, but only as keys: [`Input`] keeps the held ones and gives them to the events.

use egui::{Event, Key, Modifiers, MouseWheelSource, MouseWheelUnit, PointerButton, Pos2, RawInput, TouchPhase, pos2, vec2};

/// The pen in contact with the screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Pen {
    pub(crate) pressure: f32,
    /// Degrees from upright to the right and towards the user, as in W3C Pointer Events.
    pub(crate) tilt: [f32; 2],
    pub(crate) eraser: bool,
}

/// One line of the pipe. Positions and distances are in the window's pixels.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Message {
    /// `m x y buttons`: the mouse moved, or its buttons (Android's bits) changed.
    Mouse { at: [f32; 2], buttons: u32 },
    /// `w x y right up`: wheel steps.
    Wheel { by: [f32; 2] },
    /// `s x y dx dy`: two fingers moved on a touchpad.
    Swipe { by: [f32; 2] },
    /// `z factor`: a pinch on a touchpad.
    Pinch(f32),
    /// `h x y`: the pen moved above the screen.
    Hover { at: [f32; 2] },
    /// `x`: the mouse or the hovering pen left.
    Gone,
    /// `b 1` or `b 0`: the pen's side button.
    Barrel(bool),
    /// `p pressure tiltX tiltY eraser`: one reading of the pen's contact.
    Pen(Pen),
    /// `u`: the pen lifted.
    PenUp,
    /// `f`: an answer waits in `Inbox/` (`bridge`).
    Files,
    /// `t hex`: text from an input method, UTF-8.
    Text(String),
    /// `d count`: characters an input method took back.
    Delete(usize),
    /// `c level`: Android `PowerManager.THERMAL_STATUS_*` level.
    Thermal(u8),
    /// `r`: Android `onTrimMemory` asked the app to shed caches and flush state.
    Trim,
}

impl Message {
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split_ascii_whitespace();
        let kind = fields.next()?;
        let mut number = || fields.next()?.parse::<f32>().ok().filter(|n| n.is_finite());
        Some(match kind {
            "m" => Self::Mouse { at: [number()?, number()?], buttons: number()? as u32 },
            "w" => {
                let _at = [number()?, number()?];
                Self::Wheel { by: [number()?, number()?] }
            }
            "s" => {
                let _at = [number()?, number()?];
                Self::Swipe { by: [number()?, number()?] }
            }
            "z" => Self::Pinch(number().filter(|factor| *factor > 0.0)?),
            "h" => Self::Hover { at: [number()?, number()?] },
            "x" => Self::Gone,
            "b" => Self::Barrel(number()? != 0.0),
            "p" => Self::Pen(Pen { pressure: number()?.clamp(0.0, 1.0), tilt: [number()?, number()?], eraser: number()? != 0.0 }),
            "u" => Self::PenUp,
            "f" => Self::Files,
            "t" => Self::Text(from_hex(fields.next()?)?),
            "d" => Self::Delete(fields.next()?.parse().ok()?),
            "c" => Self::Thermal(fields.next()?.parse().ok()?),
            "r" => Self::Trim,
            _ => return None,
        })
    }
}

fn from_hex(hex: &str) -> Option<String> {
    let bytes = hex.as_bytes().chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok());
    String::from_utf8(bytes.collect::<Option<Vec<u8>>>()?).ok()
}

/// The whole lines at the start of `bytes`, which keeps the rest.
fn take_messages(bytes: &mut Vec<u8>) -> Vec<Message> {
    let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else { return Vec::new() };
    let lines: Vec<u8> = bytes.drain(..=end).collect();
    String::from_utf8_lossy(&lines).lines().filter_map(Message::parse).collect()
}

/// The reading end of the pipe.
#[cfg(target_os = "android")]
pub(crate) struct Pipe {
    file: std::fs::File,
    partial: Vec<u8>,
    /// Tells the waiting thread that a frame has read the pipe.
    drained: std::sync::mpsc::SyncSender<()>,
}

#[cfg(target_os = "android")]
impl Pipe {
    /// Opens the pipe at `path`. `wake` runs on a thread of its own whenever something is in it.
    pub(crate) fn open(path: &std::path::Path, wake: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        use rustix::event::{PollFd, PollFlags, poll};
        use rustix::fs::{Mode, OFlags};
        use std::sync::mpsc::RecvTimeoutError;

        let file = std::fs::File::from(rustix::fs::open(path, OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty())?);
        let watched = file.try_clone()?;
        let (drained, read) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new().name("tablet-input".into()).spawn(move || {
            loop {
                match poll(&mut [PollFd::new(&watched, PollFlags::IN)], None) {
                    Ok(_) => {}
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(error) => {
                        log::error!("tablet input stopped: {error}");
                        return;
                    }
                }
                wake();
                // The pipe stays readable until the frame has run: wait for that instead of spinning. No frame runs
                // while the app is in the background.
                if read.recv_timeout(std::time::Duration::from_millis(100)) == Err(RecvTimeoutError::Disconnected) {
                    return;
                }
            }
        })?;
        Ok(Self { file, partial: Vec::new(), drained })
    }

    /// Everything written since the last call.
    pub(crate) fn read(&mut self) -> Vec<Message> {
        use std::io::Read as _;
        let mut buffer = [0; 16 * 1024];
        loop {
            match self.file.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => self.partial.extend_from_slice(buffer.get(..count).unwrap_or_default()),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                // Empty (`WouldBlock`), or broken: the touches still come through winit.
                Err(_) => break,
            }
        }
        let _ = self.drained.try_send(());
        take_messages(&mut self.partial)
    }
}

/// What a frame's messages hold beside egui events.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Tablet {
    /// The pen's readings in order; `None` where it lifted.
    pub(crate) pen: Vec<Option<Pen>>,
    /// The pen's side button changed; the last state.
    pub(crate) barrel: Option<bool>,
    /// The side button went down, though it may be up again.
    pub(crate) barrel_pressed: bool,
    /// An answer waits in `Inbox/`.
    pub(crate) files: bool,
    /// Latest Android thermal status (`PowerManager.THERMAL_STATUS_*`), if reported this frame.
    pub(crate) thermal: Option<u8>,
    /// Android `onTrimMemory` fired.
    pub(crate) trim: bool,
}

/// The input state held from frame to frame.
#[derive(Debug, Default)]
pub(crate) struct Input {
    /// Modifier keys held, left and right apart.
    held: Vec<Key>,
    /// Mouse buttons held, as Android's bits.
    buttons: u32,
}

/// Android's `MotionEvent.BUTTON_*` bits.
const BUTTONS: [(u32, PointerButton); 5] =
    [(1, PointerButton::Primary), (2, PointerButton::Secondary), (4, PointerButton::Middle), (8, PointerButton::Extra1), (16, PointerButton::Extra2)];

impl Input {
    fn modifiers(&self) -> Modifiers {
        let held = |left, right| self.held.contains(&left) || self.held.contains(&right);
        let ctrl = held(Key::ControlLeft, Key::ControlRight);
        Modifiers { alt: held(Key::AltLeft, Key::AltRight), ctrl, shift: held(Key::ShiftLeft, Key::ShiftRight), mac_cmd: false, command: ctrl }
    }

    /// Completes the frame's input: gives winit's events the modifiers held, then adds `messages`. `pixels` is the
    /// window's pixels per point.
    pub(crate) fn apply(&mut self, raw: &mut RawInput, messages: Vec<Message>, pixels: f32) -> Tablet {
        self.add_modifiers(raw);
        let mut tablet = Tablet::default();
        for message in messages {
            self.add(message, raw, pixels.max(0.1), &mut tablet);
        }
        tablet
    }

    fn add_modifiers(&mut self, raw: &mut RawInput) {
        let events = std::mem::take(&mut raw.events);
        for mut event in events {
            let mut changed = false;
            let mut keep = true;
            match &mut event {
                Event::Key { key, pressed, modifiers, .. } => {
                    // The Back gesture, and the keyboard cover's Back key.
                    if *key == Key::BrowserBack {
                        *key = Key::Escape;
                    }
                    let key = *key;
                    if is_modifier(key) {
                        self.held.retain(|held| *held != key);
                        if *pressed {
                            self.held.push(key);
                        }
                        changed = true;
                    }
                    *modifiers = self.modifiers();
                }
                Event::PointerButton { modifiers, .. } | Event::MouseWheel { modifiers, .. } => *modifiers = self.modifiers(),
                // A shortcut types nothing. Ctrl with Alt is AltGr, which types.
                Event::Text(_) => keep = !self.modifiers().ctrl || self.modifiers().alt,
                Event::WindowFocused(false) => {
                    self.held.clear();
                    changed = true;
                }
                _ => {}
            }
            if keep {
                raw.events.push(event);
            }
            if changed {
                raw.events.push(Event::ModifiersChanged(self.modifiers()));
            }
        }
    }

    fn add(&mut self, message: Message, raw: &mut RawInput, pixels: f32, tablet: &mut Tablet) {
        let point = |[x, y]: [f32; 2]| pos2(x / pixels, y / pixels);
        let modifiers = self.modifiers();
        match message {
            Message::Mouse { at, buttons } => {
                let pos = point(at);
                let changed = self.buttons ^ buttons;
                move_pointer(raw, pos, changed == 0 && buttons == 0);
                self.buttons = buttons;
                for (bit, button) in BUTTONS {
                    if changed & bit != 0 {
                        raw.events.push(Event::PointerButton { pos, button, pressed: buttons & bit != 0, modifiers });
                    }
                }
            }
            // Android counts right as positive; egui moves the content, which goes left.
            Message::Wheel { by: [right, up] } => raw.events.push(Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta: vec2(-right, up),
                phase: TouchPhase::Move,
                source: MouseWheelSource::Wheel,
                modifiers,
            }),
            Message::Swipe { by: [dx, dy] } => raw.events.push(Event::MouseWheel {
                unit: MouseWheelUnit::Point,
                delta: vec2(dx / pixels, dy / pixels),
                phase: TouchPhase::Move,
                source: MouseWheelSource::Trackpad,
                modifiers,
            }),
            Message::Pinch(factor) => raw.events.push(Event::Zoom(factor)),
            Message::Hover { at } => move_pointer(raw, point(at), true),
            Message::Gone => {
                if self.buttons == 0 {
                    raw.events.push(Event::PointerGone);
                }
            }
            Message::Barrel(down) => {
                tablet.barrel = Some(down);
                tablet.barrel_pressed |= down;
            }
            Message::Pen(pen) => tablet.pen.push(Some(pen)),
            Message::PenUp => tablet.pen.push(None),
            Message::Files => tablet.files = true,
            Message::Text(text) => {
                for (nr, line) in text.split('\n').enumerate() {
                    if nr > 0 {
                        tap(raw, Key::Enter);
                    }
                    if !line.is_empty() {
                        raw.events.push(Event::Text(line.to_owned()));
                    }
                }
            }
            Message::Delete(count) => {
                for _ in 0..count.min(1024) {
                    tap(raw, Key::Backspace);
                }
            }
            Message::Thermal(level) => tablet.thermal = Some(level),
            Message::Trim => tablet.trim = true,
        }
    }
}

fn is_modifier(key: Key) -> bool {
    matches!(key, Key::ShiftLeft | Key::ShiftRight | Key::ControlLeft | Key::ControlRight | Key::AltLeft | Key::AltRight)
}

/// Moves the pointer; `hover`: only where it ends up matters, not the way there.
fn move_pointer(raw: &mut RawInput, to: Pos2, hover: bool) {
    match raw.events.last_mut() {
        Some(Event::PointerMoved(last)) if hover => *last = to,
        _ => raw.events.push(Event::PointerMoved(to)),
    }
}

fn tap(raw: &mut RawInput, key: Key) {
    for pressed in [true, false] {
        raw.events.push(Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn key(key: Key, pressed: bool) -> Event {
        Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE }
    }

    fn run(input: &mut Input, events: Vec<Event>, lines: &str) -> (Vec<Event>, Tablet) {
        let mut raw = RawInput { events, ..Default::default() };
        let tablet = input.apply(&mut raw, take_messages(&mut lines.as_bytes().to_vec()), 2.0);
        (raw.events, tablet)
    }

    #[test]
    fn a_line_cut_in_two_is_read_whole() {
        let mut bytes = b"x\nm 10 2".to_vec();
        assert_eq!(take_messages(&mut bytes), [Message::Gone]);
        bytes.extend_from_slice(b"0 1\nnonsense\nm 1\n");
        assert_eq!(take_messages(&mut bytes), [Message::Mouse { at: [10.0, 20.0], buttons: 1 }]);
        assert!(bytes.is_empty());
    }

    #[test]
    fn mouse_buttons_press_and_release_where_the_pointer_is() {
        let mut input = Input::default();
        let (events, _) = run(&mut input, vec![], "m 8 8 0\nm 20 40 0\nm 20 40 2\nm 30 40 2\nm 30 40 0\n");
        let button = |x, pressed| Event::PointerButton { pos: pos2(x, 20.0), button: PointerButton::Secondary, pressed, modifiers: Modifiers::NONE };
        let moved = |x| Event::PointerMoved(pos2(x, 20.0));
        assert_eq!(events, [moved(10.0), moved(10.0), button(10.0, true), moved(15.0), moved(15.0), button(15.0, false)]);
    }

    #[test]
    fn held_modifiers_reach_the_events_until_the_window_loses_focus() {
        let mut input = Input::default();
        let (events, _) = run(&mut input, vec![key(Key::ControlLeft, true), key(Key::Z, true), Event::Text("z".into())], "m 0 0 1\n");
        let ctrl = |event: &Event| match event {
            Event::Key { key: Key::Z, modifiers, .. } | Event::PointerButton { modifiers, .. } => Some(modifiers.command && modifiers.ctrl),
            _ => None,
        };
        assert_eq!(events.iter().filter_map(ctrl).collect::<Vec<_>>(), [true, true]);
        assert!(!events.iter().any(|event| matches!(event, Event::Text(_))), "a shortcut types nothing");

        // The key goes up in another app.
        let (events, _) = run(&mut input, vec![Event::WindowFocused(false), key(Key::Z, true), Event::Text("z".into())], "");
        assert_eq!(events.iter().filter_map(ctrl).collect::<Vec<_>>(), [false]);
        assert!(events.contains(&Event::Text("z".into())));
    }

    #[test]
    fn an_input_method_can_take_characters_back() {
        // Telex: "a" and "a" again make "â"; then Enter.
        let (events, _) = run(&mut Input::default(), vec![], "d 1\nt c3a20a\n");
        assert_eq!(events, [key(Key::Backspace, true), key(Key::Backspace, false), Event::Text("â".into()), key(Key::Enter, true), key(Key::Enter, false)]);
        assert_eq!(Message::parse("t c3"), None);
    }

    #[test]
    fn pen_readings_keep_their_order() {
        let (events, tablet) = run(&mut Input::default(), vec![], "h 4 4\nb 1\np 0.5 10 -20 0\np 1.5 0 0 1\nu\nf\n");
        assert_eq!(events, [Event::PointerMoved(pos2(2.0, 2.0))]);
        let first = Pen { pressure: 0.5, tilt: [10.0, -20.0], eraser: false };
        let second = Pen { pressure: 1.0, tilt: [0.0, 0.0], eraser: true };
        assert_eq!(
            tablet,
            Tablet { pen: vec![Some(first), Some(second), None], barrel: Some(true), barrel_pressed: true, files: true, thermal: None, trim: false }
        );
        let (_, sys) = run(&mut Input::default(), vec![], "c 2\nr\n");
        assert_eq!(sys.thermal, Some(2));
        assert!(sys.trim);
    }
}
