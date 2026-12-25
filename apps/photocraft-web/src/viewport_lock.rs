//! Viewport lock controls for tablet styluses (Galaxy Tab S8 S Pen & iPad Apple Pencil):
//! - Lock rotation angle to 0° or any custom degree (`-180°..=180°`, with quick presets).
//! - Lock zoom to prevent accidental pinch zoom in/out while still allowing pan.
//! - Lock full view (angle + zoom + pan) like clamping a drawing board.

use photocraft_ui_egui::state::View;

#[derive(Clone, Debug, Default)]
pub(crate) struct ViewportLock {
    pub(crate) lock_angle: bool,
    pub(crate) angle_deg: f32,
    pub(crate) lock_zoom: bool,
    pub(crate) locked_zoom: Option<f32>,
    pub(crate) lock_view: bool,
    pub(crate) locked_center: Option<[f32; 2]>,
    pub(crate) angle_popup: bool,
}

/// Wraps any finite degree value into `(-180.0, 180.0]`.
pub(crate) fn wrap_deg(deg: f32) -> f32 {
    if !deg.is_finite() {
        return 0.0;
    }
    let mut d = (deg + 180.0).rem_euclid(360.0) - 180.0;
    if d <= -180.0 {
        d = 180.0;
    }
    if d == 0.0 { 0.0 } else { d }
}

impl ViewportLock {
    /// Parses initial lock flags from URL query (`?lock-angle=0`, `?lock-angle=30`, `?lock-zoom`, `?lock-view`).
    pub(crate) fn from_query(query: &str) -> Self {
        let mut lock = Self::default();
        for kv in query.trim_start_matches('?').split('&') {
            if kv == "lock-zoom" || kv == "lock-zoom=1" {
                lock.lock_zoom = true;
            } else if kv == "lock-view" || kv == "lock-view=1" {
                lock.lock_view = true;
            } else if kv == "lock-angle" {
                lock.lock_angle = true;
                lock.angle_deg = 0.0;
            } else if let Some(val) = kv.strip_prefix("lock-angle=")
                && let Ok(deg) = val.parse::<f32>()
                && deg.is_finite()
            {
                lock.lock_angle = true;
                lock.angle_deg = wrap_deg(deg);
            }
        }
        lock
    }

    pub(crate) fn blocks_zoom(&self) -> bool {
        self.lock_zoom || self.lock_view
    }

    /// Enforces active locks onto `view` (rotation in degrees, zoom, and center).
    pub(crate) fn enforce(&mut self, view: &mut View) {
        if self.lock_view {
            if !self.lock_angle {
                self.angle_deg = wrap_deg(view.rotation);
                self.lock_angle = true;
            }
            let zoom = *self.locked_zoom.get_or_insert(view.zoom);
            let center = *self.locked_center.get_or_insert(view.center);
            view.rotation = wrap_deg(self.angle_deg);
            view.zoom = zoom;
            view.center = center;
            return;
        }
        self.locked_center = None;
        if self.lock_angle {
            view.rotation = wrap_deg(self.angle_deg);
        }
        if self.lock_zoom {
            let zoom = *self.locked_zoom.get_or_insert(view.zoom);
            view.zoom = zoom;
        } else {
            self.locked_zoom = None;
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn ui(&mut self, ctx: &egui::Context, current: Option<(f32, f32, [f32; 2])>) {
        let active_fill = egui::Color32::from_rgb(38, 92, 168);
        let idle_fill = egui::Color32::from_rgba_unmultiplied(32, 35, 42, 225);
        let text_col = egui::Color32::from_rgb(235, 240, 248);

        egui::Area::new(egui::Id::unique("photocraft_viewport_lock_bar"))
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -28.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgba_unmultiplied(18, 20, 24, 215))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let angle_label = if self.lock_angle {
                                format!("● {:.0}° ▾", wrap_deg(self.angle_deg))
                            } else {
                                let cur = current.map_or(0.0, |(r, _, _)| wrap_deg(r));
                                format!("Góc {:.0}° ▾", cur)
                            };
                            let angle_btn = egui::Button::new(egui::RichText::new(angle_label).size(11.5).color(text_col))
                                .fill(if self.lock_angle { active_fill } else { idle_fill });
                            if ui.add(angle_btn).clicked() {
                                self.angle_popup = !self.angle_popup;
                            }

                            let zoom_label = if self.blocks_zoom() { "● Zoom" } else { "Zoom" };
                            let zoom_btn = egui::Button::new(egui::RichText::new(zoom_label).size(11.5).color(text_col))
                                .fill(if self.blocks_zoom() { active_fill } else { idle_fill });
                            if ui.add(zoom_btn).clicked() {
                                if self.lock_view {
                                    self.lock_view = false;
                                    self.locked_center = None;
                                }
                                self.lock_zoom = !self.lock_zoom;
                                self.locked_zoom = if self.lock_zoom { current.map(|(_, z, _)| z) } else { None };
                            }

                            let view_label = if self.lock_view { "● Khung" } else { "Khung" };
                            let view_btn = egui::Button::new(egui::RichText::new(view_label).size(11.5).color(text_col))
                                .fill(if self.lock_view { active_fill } else { idle_fill });
                            if ui.add(view_btn).clicked() {
                                self.lock_view = !self.lock_view;
                                if self.lock_view {
                                    if let Some((r, z, c)) = current {
                                        self.lock_angle = true;
                                        self.angle_deg = wrap_deg(r);
                                        self.lock_zoom = true;
                                        self.locked_zoom = Some(z);
                                        self.locked_center = Some(c);
                                    }
                                } else {
                                    self.locked_center = None;
                                }
                            }
                        });
                    });
            });

        if self.angle_popup {
            egui::Area::new(egui::Id::unique("photocraft_viewport_lock_angle_popup"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -64.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgba_unmultiplied(24, 27, 32, 245))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::same(8))
                        .show(ui, |ui| {
                            ui.set_min_width(210.0);
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut self.lock_angle, egui::RichText::new("Khóa góc xoay").color(text_col));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("✕").clicked() {
                                        self.angle_popup = false;
                                    }
                                });
                            });
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new("Góc:").color(text_col));
                                let resp = ui.add(egui::DragValue::new(&mut self.angle_deg).range(-180.0..=180.0).speed(1.0).suffix("°"));
                                if resp.changed() {
                                    self.angle_deg = wrap_deg(self.angle_deg);
                                    self.lock_angle = true;
                                }
                                if let Some((cur_r, _, _)) = current
                                    && ui.small_button("Góc hiện tại").clicked()
                                {
                                    self.angle_deg = wrap_deg(cur_r);
                                    self.lock_angle = true;
                                }
                            });
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                for preset in [0.0_f32, -45.0, -30.0, -15.0, 15.0, 30.0, 45.0, 90.0] {
                                    if ui.small_button(format!("{preset:.0}°")).clicked() {
                                        self.angle_deg = preset;
                                        self.lock_angle = true;
                                    }
                                }
                            });
                        });
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lock_query_flags() {
        let l = ViewportLock::from_query("?scale=0.95&lock-angle=30&lock-zoom");
        assert!(l.lock_angle);
        assert!((l.angle_deg - 30.0).abs() < 1e-5);
        assert!(l.lock_zoom);
        assert!(!l.lock_view);

        let v = ViewportLock::from_query("?lock-view");
        assert!(v.lock_view);
    }

    #[test]
    fn enforces_angle_zoom_and_full_view_locks() {
        let mut view = View::default();
        view.zoom = 2.0;
        view.center = [100.0, 200.0];
        view.rotation = 12.0;

        let mut lock = ViewportLock::from_query("?lock-angle=45&lock-zoom");
        lock.enforce(&mut view);
        assert!((view.rotation - 45.0).abs() < 1e-5);
        assert!((view.zoom - 2.0).abs() < 1e-5);

        // Simulated accidental pinch zoom & rotation are clamped back; pan stays free.
        view.rotation = 77.0;
        view.zoom = 3.5;
        view.center = [150.0, 250.0];
        lock.enforce(&mut view);
        assert!((view.rotation - 45.0).abs() < 1e-5);
        assert!((view.zoom - 2.0).abs() < 1e-5);
        assert_eq!(view.center, [150.0, 250.0]);

        // Full view lock also freezes center.
        lock.lock_view = true;
        lock.enforce(&mut view);
        view.center = [999.0, 999.0];
        lock.enforce(&mut view);
        assert_eq!(view.center, [150.0, 250.0]);
    }
}
