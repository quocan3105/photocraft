//! The viewport lock of the tablet bar, for drawing with a palm on the screen: the view's angle, its zoom, or the whole
//! view stays where it was set. The same lock as the web build's (`apps/photocraft-web/src/viewport_lock.rs`).

/// The view of a document: its rotation in degrees, its zoom and the point at its centre.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Placement {
    pub(crate) rotation: f32,
    pub(crate) zoom: f32,
    pub(crate) center: [f32; 2],
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ViewportLock {
    /// The angle held, in degrees.
    angle: Option<f32>,
    zoom: Option<f32>,
    /// The centre held: the whole view is locked.
    center: Option<[f32; 2]>,
    /// The angle in the popup's field while no angle is held.
    typed: f32,
    popup: bool,
}

/// `degrees` in `(-180, 180]`.
fn wrap(degrees: f32) -> f32 {
    if !degrees.is_finite() {
        return 0.0;
    }
    let wrapped = (degrees + 180.0).rem_euclid(360.0) - 180.0;
    if wrapped <= -180.0 { 180.0 } else { wrapped }
}

impl ViewportLock {
    /// `now`, held to what is locked.
    pub(crate) fn hold(&self, now: Placement) -> Placement {
        Placement { rotation: self.angle.unwrap_or(now.rotation), zoom: self.zoom.unwrap_or(now.zoom), center: self.center.unwrap_or(now.center) }
    }

    fn toggle_zoom(&mut self, now: Placement) {
        self.zoom = if self.zoom.is_some() { None } else { Some(now.zoom) };
        // The whole view is no longer held without its zoom.
        self.center = self.center.filter(|_| self.zoom.is_some());
    }

    fn toggle_view(&mut self, now: Placement) {
        *self = if self.center.is_some() {
            Self { popup: self.popup, typed: self.typed, ..Self::default() }
        } else {
            Self { angle: Some(wrap(now.rotation)), zoom: Some(now.zoom), center: Some(now.center), popup: self.popup, typed: self.typed }
        };
    }

    /// The bar's three buttons, for the active document's view.
    #[cfg(target_os = "android")]
    pub(crate) fn buttons(&mut self, ui: &mut egui::Ui, now: Option<Placement>) {
        use crate::shell::button;
        let shown = wrap(self.angle.or(now.map(|now| now.rotation)).unwrap_or(0.0));
        let locked = |on: bool, name: &str| if on { format!("🔒 {name}") } else { name.to_owned() };
        if button(ui, &format!("{} ▾", locked(self.angle.is_some(), &format!("Góc {shown:.0}°"))), self.angle.is_some()).clicked() {
            self.popup = !self.popup;
        }
        if button(ui, &locked(self.zoom.is_some(), "Zoom"), self.zoom.is_some()).clicked()
            && let Some(now) = now
        {
            self.toggle_zoom(now);
        }
        if button(ui, &locked(self.center.is_some(), "Khung"), self.center.is_some()).clicked()
            && let Some(now) = now
        {
            self.toggle_view(now);
        }
    }

    /// The angle popup, above the bar.
    #[cfg(target_os = "android")]
    pub(crate) fn angle_popup(&mut self, ctx: &egui::Context, now: Option<Placement>) {
        use crate::shell::{BACKGROUND, TEXT, button};
        if !self.popup {
            return;
        }
        let area = egui::Area::new(egui::Id::new("tablet_bar_angle")).anchor(egui::Align2::LEFT_BOTTOM, egui::vec2(8.0, -72.0));
        area.order(egui::Order::Foreground).show(ctx, |ui| {
            egui::Frame::NONE.fill(BACKGROUND).corner_radius(8).inner_margin(8).show(ui, |ui| {
                ui.set_max_width(260.0);
                ui.visuals_mut().override_text_color = Some(TEXT);
                let mut degrees = self.angle.unwrap_or(self.typed);
                let mut held = self.angle.is_some();
                ui.horizontal(|ui| {
                    ui.checkbox(&mut held, "Khóa góc xoay");
                    if ui.add(egui::DragValue::new(&mut degrees).range(-180.0..=180.0).speed(1.0).suffix("°")).changed() {
                        held = true;
                    }
                    if button(ui, "×", false).clicked() {
                        self.popup = false;
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    if let Some(now) = now
                        && button(ui, "Góc hiện tại", false).clicked()
                    {
                        (degrees, held) = (now.rotation, true);
                    }
                    for preset in [0.0, -45.0, -30.0, -15.0, 15.0, 30.0, 45.0, 90.0] {
                        if button(ui, &format!("{preset:.0}°"), false).clicked() {
                            (degrees, held) = (preset, true);
                        }
                    }
                });
                self.typed = wrap(degrees);
                self.angle = held.then_some(self.typed);
                // The whole view is no longer held without its angle.
                self.center = self.center.filter(|_| held);
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Placement = Placement { rotation: 12.0, zoom: 2.0, center: [100.0, 200.0] };
    const MOVED: Placement = Placement { rotation: 77.0, zoom: 3.5, center: [150.0, 250.0] };

    #[test]
    fn a_locked_zoom_leaves_the_view_free_to_pan_and_turn() {
        let mut lock = ViewportLock::default();
        assert_eq!(lock.hold(MOVED), MOVED);
        lock.toggle_zoom(NOW);
        assert_eq!(lock.hold(MOVED), Placement { zoom: NOW.zoom, ..MOVED });
        lock.toggle_zoom(MOVED);
        assert_eq!(lock.hold(MOVED), MOVED);
    }

    #[test]
    fn a_locked_view_holds_everything_until_its_zoom_is_freed() {
        let mut lock = ViewportLock::default();
        lock.toggle_view(NOW);
        assert_eq!(lock.hold(MOVED), NOW);
        lock.toggle_zoom(NOW);
        assert_eq!(lock.hold(MOVED), Placement { rotation: NOW.rotation, ..MOVED });
        lock.toggle_view(NOW);
        lock.toggle_view(NOW);
        assert_eq!(lock.hold(MOVED), MOVED);
    }

    #[test]
    fn angles_wrap_to_half_a_turn_each_way() {
        assert_eq!([wrap(190.0), wrap(-180.0), wrap(360.0), wrap(f32::NAN)], [-170.0, 180.0, 0.0, 0.0]);
    }
}
