//! The tablet bar: Open, the viewport lock, the interface size and a frame counter, floating in a corner of the canvas.
//! It stays inside the canvas, so it covers no tool, hint or panel, and its grip moves it to any other place there.

use std::ops::RangeInclusive;
use std::path::PathBuf;

use egui::{Area, AreaState, Color32, Context, FontId, Id, Order, Painter, Pos2, Rect, Response, Sense, Stroke, Ui, Vec2, pos2, vec2};

use crate::viewport_lock::{Placement, ViewportLock};

const BACKGROUND: Color32 = Color32::from_rgba_premultiplied(15, 17, 20, 225);
pub(crate) const TEXT: Color32 = Color32::from_rgb(235, 240, 248);
const IDLE: Color32 = Color32::from_rgb(38, 42, 50);
const POINTED: Color32 = Color32::from_rgb(58, 64, 76);
const ACTIVE: Color32 = Color32::from_rgb(38, 92, 168);

/// The room left between the bar and the canvas's edges, in points.
const MARGIN: f32 = 8.0;
const BUTTON_HEIGHT: f32 = 30.0;
/// How far UI − and UI + step, in percent.
const STEP: u32 = 5;
/// The interface sizes UI − and UI + step through, in percent.
const SIZES: RangeInclusive<u32> = 60..=160;

/// What was pressed on the bar that only the app can do.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Pressed {
    Open,
    Undo,
    Redo,
    /// The interface in [`Bar::size`].
    Size,
}

/// What the bar remembers from one run to the next, in `tablet-bar.json`.
pub(crate) struct Bar {
    file: PathBuf,
    /// The bar's top left corner, from the canvas's: that corner is free, as the app's own floating controls are at the bottom.
    at: Vec2,
    /// The interface size in percent.
    pub(crate) size: u32,
    pub(crate) fps: bool,
    folded: bool,
    /// Whether the bar is unfolded where no document is open. It starts folded there: the home screen's title is behind it.
    unfolded_home: bool,
}

/// `at`, moved as little as a bar of `size` needs to be inside `canvas`.
fn kept_inside(at: Vec2, size: Vec2, canvas: Rect) -> Vec2 {
    let right = (canvas.width() - size.x - MARGIN).max(MARGIN);
    let bottom = (canvas.height() - size.y - MARGIN).max(MARGIN);
    vec2(at.x.clamp(MARGIN, right), at.y.clamp(MARGIN, bottom))
}

impl Bar {
    pub(crate) fn load(file: PathBuf) -> Self {
        let saved = std::fs::read_to_string(&file).ok().and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok()).unwrap_or_default();
        let flag = |name: &str| saved.get(name).and_then(serde_json::Value::as_bool).unwrap_or(false);
        let number = |i: usize| saved.get("at").and_then(|at| at.get(i)).and_then(serde_json::Value::as_f64).map(|n| n as f32);
        let at = number(0).zip(number(1)).map_or(Vec2::splat(MARGIN), |(x, y)| vec2(x, y));
        let size = saved.get("size").and_then(serde_json::Value::as_u64).and_then(|size| u32::try_from(size).ok()).unwrap_or(100);
        Self { at, size: size.clamp(*SIZES.start(), *SIZES.end()), fps: flag("fps"), folded: flag("folded"), unfolded_home: false, file }
    }

    fn save(&self) {
        let text = serde_json::json!({ "at": [self.at.x, self.at.y], "size": self.size, "fps": self.fps, "folded": self.folded }).to_string();
        if let Err(error) = std::fs::write(&self.file, text) {
            log::warn!("could not keep the tablet bar's settings: {error}");
        }
    }

    /// Draws the bar over `canvas`. `view` is the active document's.
    pub(crate) fn show(&mut self, ctx: &Context, canvas: Rect, lock: &mut ViewportLock, view: Option<Placement>) -> Option<Pressed> {
        let id = Id::unique("tablet_bar");
        let drawn = AreaState::load(ctx, id).and_then(|state| state.size);
        // The place asked for stays as it is while the canvas is too small for it.
        let at = drawn.map_or(self.at, |size| kept_inside(self.at, size, canvas));
        let home = view.is_none();
        self.unfolded_home &= home;
        let folded = if home { !self.unfolded_home } else { self.folded };
        let mut pressed = None;
        let area = Area::new(id).order(Order::Foreground).fixed_pos(canvas.left_top() + at).constrain_to(canvas);
        let bar = area.show(ctx, |ui| {
            // Rows of buttons where the canvas is narrower than the bar. The area alone would keep the last frame's width.
            ui.set_max_width((canvas.width() - 2.0 * MARGIN).max(60.0));
            egui::Frame::NONE.fill(BACKGROUND).corner_radius(8).inner_margin(4).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                    let grip = grip(ui);
                    if grip.dragged() {
                        self.at = at + grip.drag_delta();
                        ui.ctx().request_repaint();
                    }
                    if grip.drag_stopped() {
                        self.at = at;
                        self.save();
                    }
                    if Button::new(if folded { "›" } else { "‹" }).named("Thu gọn hoặc mở rộng thanh").show(ui).clicked() {
                        if home {
                            self.unfolded_home = folded;
                        } else {
                            self.folded = !folded;
                            self.save();
                        }
                    }
                    if !folded {
                        pressed = self.buttons(ui, lock, view);
                    }
                });
            });
        });
        if !folded {
            lock.angle_popup(ctx, canvas, bar.response.rect, view);
        }
        pressed
    }

    fn buttons(&mut self, ui: &mut Ui, lock: &mut ViewportLock, view: Option<Placement>) -> Option<Pressed> {
        let mut action = Button::new("Mở").show(ui).clicked().then_some(Pressed::Open);
        if view.is_some() {
            if Button::new("Undo").named("Hoàn tác").show(ui).clicked() {
                action = Some(Pressed::Undo);
            }
            if Button::new("Redo").named("Làm lại").show(ui).clicked() {
                action = Some(Pressed::Redo);
            }
        }
        lock.buttons(ui, view);
        let mut size = self.size;
        if Button::new("UI −").show(ui).clicked() {
            size = size.saturating_sub(STEP).max(*SIZES.start());
        }
        if Button::new(&format!("{}%", self.size)).show(ui).clicked() {
            size = 100;
        }
        if Button::new("UI +").show(ui).clicked() {
            size = (size + STEP).min(*SIZES.end());
        }
        if Button::new("FPS").on(self.fps).show(ui).clicked() {
            self.fps = !self.fps;
            self.save();
        }
        if size == self.size {
            return action;
        }
        self.size = size;
        self.save();
        Some(Pressed::Size)
    }

    /// The frame counter's line, in the canvas's other corner.
    #[cfg(target_os = "android")]
    pub(crate) fn show_fps(&self, ctx: &Context, canvas: Rect, text: String) {
        let corner = canvas.right_bottom() - Vec2::splat(MARGIN);
        let area = Area::new(Id::unique("tablet_bar_fps")).pivot(egui::Align2::RIGHT_BOTTOM).fixed_pos(corner).constrain_to(canvas);
        area.interactable(false).order(Order::Foreground).show(ctx, |ui| {
            egui::Frame::NONE.fill(BACKGROUND).corner_radius(6).inner_margin(6).show(ui, |ui| {
                // In one line: the area alone would wrap it at the width of the last frame's text.
                ui.add(egui::Label::new(egui::RichText::new(text).monospace().size(11.0).color(Color32::from_rgb(135, 225, 160))).extend());
            });
        });
    }
}

/// The frame a popup of the bar draws in.
pub(crate) fn popup_frame() -> egui::Frame {
    egui::Frame::NONE.fill(BACKGROUND).corner_radius(8).inner_margin(8)
}

/// The dots at the bar's left end, which move it.
fn grip(ui: &mut Ui) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(20.0, BUTTON_HEIGHT), Sense::drag());
    let color = if response.hovered() || response.dragged() { TEXT } else { TEXT.gamma_multiply(0.55) };
    for (column, row) in [(-1.0, -1.0), (-1.0, 0.0), (-1.0, 1.0), (1.0, -1.0), (1.0, 0.0), (1.0, 1.0)] {
        ui.painter().circle_filled(rect.center() + vec2(column * 3.0, row * 6.0), 1.5, color);
    }
    response.on_hover_cursor(egui::CursorIcon::Grab)
}

/// A button of the bar, large enough for a finger. The padlock and the menu arrow are drawn: the interface fonts hold
/// neither, and Android's own fonts are not looked in.
pub(crate) struct Button<'a> {
    text: &'a str,
    name: &'a str,
    /// Whether a switch is on; none for a plain button.
    on: Option<bool>,
    locked: bool,
    menu: bool,
}

impl<'a> Button<'a> {
    const PADDING: f32 = 9.0;
    const LOCK: Vec2 = vec2(9.0, 12.0);
    const ARROW: Vec2 = vec2(8.0, 5.0);
    const GAP: f32 = 5.0;

    pub(crate) fn new(text: &'a str) -> Self {
        Self { text, name: text, on: None, locked: false, menu: false }
    }

    /// What assistive technology reads in place of a sign.
    pub(crate) fn named(self, name: &'a str) -> Self {
        Self { name, ..self }
    }

    /// A switch.
    pub(crate) fn on(self, on: bool) -> Self {
        Self { on: Some(on), ..self }
    }

    /// A switch that shows a padlock while it is on.
    pub(crate) fn locked(self, locked: bool) -> Self {
        Self { locked, on: Some(locked), ..self }
    }

    /// With an arrow: it opens a popup.
    pub(crate) fn menu(self) -> Self {
        Self { menu: true, ..self }
    }

    pub(crate) fn show(self, ui: &mut Ui) -> Response {
        let text = ui.painter().layout_no_wrap(self.text.to_owned(), FontId::proportional(13.0), TEXT);
        let before = if self.locked { Self::LOCK.x + Self::GAP } else { 0.0 };
        let after = if self.menu { Self::GAP + Self::ARROW.x } else { 0.0 };
        let content = before + text.size().x + after;
        let (rect, response) = ui.allocate_exact_size(vec2((content + 2.0 * Self::PADDING).max(34.0), BUTTON_HEIGHT), Sense::click());
        response.widget_info(|| match self.on {
            Some(on) => egui::WidgetInfo::selected(egui::Role::Button, true, on, self.name),
            None => egui::WidgetInfo::labeled(egui::Role::Button, true, self.name),
        });
        if ui.is_rect_visible(rect) {
            let painter = ui.painter();
            let fill = if self.on == Some(true) {
                ACTIVE
            } else if response.hovered() || response.is_pointer_button_down_on() {
                POINTED
            } else {
                IDLE
            };
            painter.rect_filled(rect, 5.0, fill);
            if response.has_focus() {
                painter.rect_stroke(rect, 5.0, Stroke::new(1.5, TEXT), egui::StrokeKind::Inside);
            }
            let (left, middle) = (rect.center().x - content / 2.0, rect.center().y);
            if self.locked {
                padlock(painter, Rect::from_center_size(pos2(left + Self::LOCK.x / 2.0, middle), Self::LOCK));
            }
            let end = left + before + text.size().x;
            painter.galley(pos2(left + before, middle - text.size().y / 2.0), text, TEXT);
            if self.menu {
                let arrow = Rect::from_center_size(pos2(end + Self::GAP + Self::ARROW.x / 2.0, middle + 0.5), Self::ARROW);
                let points = vec![arrow.left_top(), arrow.right_top(), arrow.center_bottom()];
                painter.add(egui::Shape::convex_polygon(points, TEXT, Stroke::NONE));
            }
        }
        response
    }
}

fn padlock(painter: &Painter, rect: Rect) {
    let body = Rect::from_min_max(pos2(rect.left(), rect.top() + rect.height() * 0.45), rect.right_bottom());
    painter.rect_filled(body, 1.5, TEXT);
    // The shackle: two legs and the half circle over them.
    let radius = rect.width() * 0.3;
    let bow = pos2(rect.center().x, rect.top() + radius + 0.75);
    let turn = |i: u8| -> Pos2 {
        let angle = std::f32::consts::PI * (1.0 + f32::from(i) / 8.0);
        bow + vec2(angle.cos(), angle.sin()) * radius
    };
    let mut points = vec![pos2(bow.x - radius, body.top())];
    points.extend((0..=8).map(turn));
    points.push(pos2(bow.x + radius, body.top()));
    painter.add(egui::Shape::line(points, Stroke::new(1.5, TEXT)));
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Vec2 = vec2(1200.0, 750.0);

    fn bar() -> Bar {
        Bar::load(std::env::temp_dir().join(format!("tablet-bar-test-{}-{:?}.json", std::process::id(), std::thread::current().id())))
    }

    /// Where the bar is after a frame for each of `events`, over `canvas` with a document in it.
    fn drawn(ctx: &Context, bar: &mut Bar, canvas: Rect, events: &[Vec<egui::Event>]) -> Rect {
        drawn_over(ctx, bar, canvas, Some(Placement { rotation: 0.0, zoom: 1.0, center: [0.0, 0.0] }), events)
    }

    fn drawn_over(ctx: &Context, bar: &mut Bar, canvas: Rect, view: Option<Placement>, events: &[Vec<egui::Event>]) -> Rect {
        let mut lock = ViewportLock::default();
        for events in events {
            let raw = egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SCREEN)), events: events.clone(), ..Default::default() };
            let mut out = ctx.run_ui(raw, |ui| {
                bar.show(ui.ctx(), canvas, &mut lock, view);
            });
            out.textures_delta.clear();
        }
        AreaState::load(ctx, Id::unique("tablet_bar")).map_or(Rect::NOTHING, |state| state.rect())
    }

    fn still(frames: usize) -> Vec<Vec<egui::Event>> {
        vec![vec![]; frames]
    }

    #[test]
    fn the_bar_stays_inside_the_canvas_in_one_row_or_more() {
        let wide = Rect::from_min_max(pos2(50.0, 60.0), pos2(850.0, 700.0));
        let narrow = Rect::from_min_max(pos2(50.0, 60.0), pos2(250.0, 700.0));
        let ctx = Context::default();
        let row = drawn(&ctx, &mut bar(), wide, &still(4));
        assert!(wide.contains_rect(row), "{row:?}");
        // A canvas that narrows, as when panels open: the same bar folds into rows.
        let rows = drawn(&ctx, &mut bar(), narrow, &still(4));
        assert!(narrow.contains_rect(rows) && rows.height() > row.height(), "{rows:?}");
        // And back.
        assert_eq!(drawn(&ctx, &mut bar(), wide, &still(4)).size(), row.size());
    }

    #[test]
    fn the_bar_leaves_the_home_screen_free_until_it_is_unfolded() {
        let canvas = Rect::from_min_max(pos2(50.0, 60.0), pos2(850.0, 700.0));
        let (ctx, mut bar) = (Context::default(), bar());
        let home = drawn_over(&ctx, &mut bar, canvas, None, &still(3));
        let arrow = pos2(home.right() - 12.0, home.center().y);
        let (button, modifiers) = (egui::PointerButton::Primary, egui::Modifiers::NONE);
        let press = |pressed| egui::Event::PointerButton { pos: arrow, button, pressed, modifiers };
        let tap = vec![vec![egui::Event::PointerMoved(arrow)], vec![press(true)], vec![press(false)], vec![], vec![]];
        let unfolded = drawn_over(&ctx, &mut bar, canvas, None, &tap);
        assert!(unfolded.width() > 2.0 * home.width(), "{home:?} {unfolded:?}");
        // A document's bar is unfolded of itself, and leaves the home screen's as it was at first.
        assert!(drawn(&ctx, &mut bar, canvas, &still(3)).width() > 2.0 * home.width());
        assert_eq!(drawn_over(&ctx, &mut bar, canvas, None, &still(3)), home);
    }

    #[test]
    fn the_grip_moves_the_bar_but_not_out_of_the_canvas() {
        let canvas = Rect::from_min_max(pos2(50.0, 60.0), pos2(850.0, 700.0));
        let (ctx, mut bar) = (Context::default(), bar());
        let before = drawn(&ctx, &mut bar, canvas, &still(3));
        let grip = pos2(before.left() + 12.0, before.center().y);
        let (button, modifiers) = (egui::PointerButton::Primary, egui::Modifiers::NONE);
        let press = |pos, pressed| egui::Event::PointerButton { pos, button, pressed, modifiers };
        let to = |x, y| egui::Event::PointerMoved(grip + vec2(x, y));
        let up = vec![vec![to(0.0, 0.0)], vec![press(grip, true)], vec![to(40.0, 60.0)], vec![to(100.0, 200.0)], vec![]];
        let moved = drawn(&ctx, &mut bar, canvas, &up);
        assert!(moved.top() > before.top() + 100.0 && moved.left() > before.left() + 50.0, "{before:?} {moved:?}");
        let out = vec![vec![to(-900.0, 900.0)], vec![press(grip + vec2(-900.0, 900.0), false)], vec![], vec![]];
        let back = drawn(&ctx, &mut bar, canvas, &out);
        assert!(canvas.contains_rect(back), "{back:?}");
        let _ = std::fs::remove_file(&bar.file);
    }
}
