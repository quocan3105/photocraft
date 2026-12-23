//! The Android shell around the app: start-up, the frame's tablet input, files from the system picker, and the bar in
//! the bottom left corner.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use photocraft_engine::Session;
use photocraft_ui_egui::pen_barrel::BarrelInput;
use photocraft_ui_egui::stylus::PenSample;
use photocraft_ui_egui::theme::AppTheme;
use photocraft_ui_egui::{PhotocraftApp, gpu_canvas, prefs_ui, texel_guard};

use crate::bridge::TabletFiles;
use crate::input::{Input, Pipe};
use crate::viewport_lock::{Placement, ViewportLock};

pub(crate) const BACKGROUND: egui::Color32 = egui::Color32::from_rgba_premultiplied(15, 17, 20, 225);
pub(crate) const TEXT: egui::Color32 = egui::Color32::from_rgb(235, 240, 248);
const IDLE: egui::Color32 = egui::Color32::from_rgb(38, 42, 50);
const ACTIVE: egui::Color32 = egui::Color32::from_rgb(38, 92, 168);

/// The interface sizes UI − and UI + step through, in percent.
const SMALLEST: u32 = 60;
const LARGEST: u32 = 160;
const STEP: u32 = 5;

/// Writes the log to stderr, which android-activity passes on to logcat.
struct Logcat;

impl log::Log for Logcat {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("[{}] {}: {}", record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

/// Keeps why the app stopped in `crash.txt`, which `MainActivity` shows at the next start.
fn keep_panics(private: &Path) {
    let report = private.join("crash.txt");
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("PhotoCraft internal error: {info}");
        let _ = std::fs::write(&report, format!("PhotoCraft {}: {info}\n", env!("CARGO_PKG_VERSION")));
        before(info);
    }));
}

/// Runs the app until its window closes.
pub(crate) fn run(app: android_activity::AndroidApp) {
    if log::set_logger(&Logcat).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    let private = app.internal_data_path().unwrap_or_else(std::env::temp_dir);
    let shared = app.external_data_path().unwrap_or_else(|| private.clone());
    keep_panics(&private);

    let mut options = eframe::NativeOptions {
        android_app: Some(app),
        // The app has its own fallback fonts, as on the desktop.
        system_font_fallback: false,
        persist_window: false,
        ..Default::default()
    };
    // A frame a refresh, without tearing: 120 Hz once `MainActivity` has picked that display mode.
    options.wgpu_options.surface.present_mode = eframe::wgpu::PresentMode::AutoVsync;
    gpu_canvas::use_adapter_limits(&mut options.wgpu_options.wgpu_setup);
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(create) = &mut options.wgpu_options.wgpu_setup {
        create.power_preference = eframe::wgpu::PowerPreference::HighPerformance;
        create.instance_descriptor.backends = eframe::wgpu::Backends::VULKAN | eframe::wgpu::Backends::GL;
    }
    let result = eframe::run_native("PhotoCraft", options, Box::new(move |cc| Ok(Box::new(Shell::new(cc, &private, shared)))));
    if let Err(error) = result {
        log::error!("PhotoCraft could not start: {error}");
    }
}

/// What the bar remembers from one run to the next, in `tablet-bar.json`.
struct Bar {
    file: PathBuf,
    /// The interface size in percent.
    size: u32,
    fps: bool,
    folded: bool,
}

impl Bar {
    fn load(file: PathBuf) -> Self {
        let saved = std::fs::read_to_string(&file).ok().and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok()).unwrap_or_default();
        let flag = |name: &str| saved.get(name).and_then(serde_json::Value::as_bool).unwrap_or(false);
        let size = saved.get("size").and_then(serde_json::Value::as_u64).and_then(|size| u32::try_from(size).ok()).unwrap_or(100);
        Self { size: size.clamp(SMALLEST, LARGEST), fps: flag("fps"), folded: flag("folded"), file }
    }

    fn save(&self) {
        let text = serde_json::json!({ "size": self.size, "fps": self.fps, "folded": self.folded }).to_string();
        if let Err(error) = std::fs::write(&self.file, text) {
            log::warn!("could not keep the tablet bar's settings: {error}");
        }
    }
}

struct Shell {
    app: Box<PhotocraftApp>,
    files: Arc<TabletFiles>,
    pipe: Option<Pipe>,
    input: Input,
    barrel: Rc<Cell<BarrelInput>>,
    /// An answer may wait in `Inbox/`.
    look: bool,
    lock: ViewportLock,
    bar: Bar,
    last_frame: Instant,
    frame_ms: f32,
}

impl Shell {
    fn new(cc: &eframe::CreationContext<'_>, private: &Path, shared: PathBuf) -> Self {
        let ctx = &cc.egui_ctx;
        let first_run = !private.join("config.toml").exists();
        let files = Arc::new(TabletFiles::new(shared));
        let barrel: Rc<Cell<BarrelInput>> = Rc::default();
        let mut services = crate::services::services(private, &files);
        services.pen_barrel = Some({
            let barrel = barrel.clone();
            Box::new(move || barrel.get())
        });

        PhotocraftApp::setup_context(ctx, AppTheme::pro());
        let mut app = PhotocraftApp::with_context(ctx.clone(), Session::new(), services);
        app.background_jobs = true;
        if first_run {
            app.session.prefs.edit(|prefs| {
                prefs.enhanced_controls.rotate_view_with_trackpad = true;
                // Android ends an app that takes most of the memory; the desktop's share is larger.
                prefs.performance.memory_usage_percent = Some(45);
            });
        }
        if let Some(state) = cc.wgpu_render_state.clone() {
            let info = state.adapter.get_info();
            log::info!("graphics: {} ({:?}, {} {})", info.name, info.backend, info.driver, info.driver_info);
            texel_guard::install(ctx, &info);
            if app.session.prefs().performance.effective_rendering_mode() == photocraft_engine::prefs::RenderingMode::Cpu {
                app.watch_window_device(&state.device);
            } else {
                app.set_wgpu(state);
                app.start_compositor(ctx);
            }
        }

        let pipe = std::env::var_os("CRAFT_INPUT_FIFO").and_then(|path| {
            let ctx = ctx.clone();
            Pipe::open(Path::new(&path), move || ctx.request_repaint()).inspect_err(|error| log::error!("no mouse and pen input: {error}")).ok()
        });
        let bar = Bar::load(private.join("tablet-bar.json"));
        let shell = Self {
            app,
            files,
            pipe,
            input: Input::default(),
            barrel,
            look: true,
            lock: ViewportLock::default(),
            bar,
            last_frame: Instant::now(),
            frame_ms: 0.0,
        };
        shell.apply_size(ctx);
        shell
    }

    fn apply_size(&self, ctx: &egui::Context) {
        prefs_ui::set_host_zoom(ctx, self.bar.size as f32 / 100.0);
    }

    /// Holds the active document's view to the lock; where it is then.
    fn hold_view(&mut self) -> Option<Placement> {
        let index = self.app.session.active_index()?;
        let view = self.app.ui.views.get_mut(index)?;
        let held = self.lock.hold(Placement { rotation: view.rotation, zoom: view.zoom, center: view.center });
        (view.rotation, view.zoom, view.center) = (held.rotation, held.zoom, held.center);
        Some(held)
    }

    fn count_frame(&mut self) {
        let now = Instant::now();
        let ms = now.duration_since(self.last_frame).as_secs_f32() * 1000.0;
        self.last_frame = now;
        // Nothing is drawn while nothing changes: a long gap is rest, not a slow frame.
        if ms < 250.0 {
            self.frame_ms = if self.frame_ms <= 0.0 { ms } else { self.frame_ms * 0.9 + ms * 0.1 };
        }
    }

    fn show_bar(&mut self, ctx: &egui::Context, view: Option<Placement>) {
        let area = egui::Area::new(egui::Id::new("tablet_bar")).anchor(egui::Align2::LEFT_BOTTOM, egui::vec2(8.0, -30.0));
        area.order(egui::Order::Foreground).show(ctx, |ui| {
            egui::Frame::NONE.fill(BACKGROUND).corner_radius(8).inner_margin(4).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if button(ui, if self.bar.folded { "›" } else { "‹" }, false).clicked() {
                        self.bar.folded = !self.bar.folded;
                        self.bar.save();
                    }
                    if self.bar.folded {
                        return;
                    }
                    if button(ui, "Mở", false).clicked() {
                        self.files.open_documents();
                    }
                    self.lock.buttons(ui, view);
                    let mut size = self.bar.size;
                    if button(ui, "UI −", false).clicked() {
                        size = size.saturating_sub(STEP).max(SMALLEST);
                    }
                    if button(ui, &format!("{}%", self.bar.size), false).clicked() {
                        size = 100;
                    }
                    if button(ui, "UI +", false).clicked() {
                        size = (size + STEP).min(LARGEST);
                    }
                    if size != self.bar.size {
                        self.bar.size = size;
                        self.apply_size(ctx);
                        self.bar.save();
                    }
                    if button(ui, "FPS", self.bar.fps).clicked() {
                        self.bar.fps = !self.bar.fps;
                        self.bar.save();
                    }
                });
            });
        });
        if self.bar.folded {
            return;
        }
        self.lock.angle_popup(ctx, view);
        if self.bar.fps {
            self.show_fps(ctx);
        }
    }

    fn show_fps(&self, ctx: &egui::Context) {
        let perf = &self.app.perf;
        let backend = if perf.gpu { perf.gpu_info.backend.as_str() } else { "cpu" };
        let fallback = perf.gpu_fallback.as_deref().map(|reason| format!(" | {reason}")).unwrap_or_default();
        let text = format!(
            "{:.0} FPS | UI {:.1} ms | vẽ {:.1} ms | tải {:.1} ms | {backend}{fallback}",
            1000.0 / self.frame_ms.max(0.1),
            perf.ui_ms,
            perf.composite_ms,
            perf.upload_ms
        );
        let area = egui::Area::new(egui::Id::new("tablet_bar_fps")).anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-8.0, -30.0));
        area.interactable(false).order(egui::Order::Foreground).show(ctx, |ui| {
            egui::Frame::NONE.fill(BACKGROUND).corner_radius(6).inner_margin(6).show(ui, |ui| {
                ui.label(egui::RichText::new(text).monospace().size(11.0).color(egui::Color32::from_rgb(135, 225, 160)));
            });
        });
    }
}

/// A button of the bar, large enough for a finger.
pub(crate) fn button(ui: &mut egui::Ui, text: &str, active: bool) -> egui::Response {
    let label = egui::RichText::new(text).size(12.0).color(TEXT);
    ui.add(egui::Button::new(label).fill(if active { ACTIVE } else { IDLE }).min_size(egui::vec2(30.0, 28.0)))
}

impl eframe::App for Shell {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let messages = self.pipe.as_mut().map(Pipe::read).unwrap_or_default();
        let tablet = self.input.apply(raw, messages, ctx.pixels_per_point());
        for pen in tablet.pen {
            self.app.stylus.feed.set(pen.map(|pen| PenSample {
                pressure: pen.pressure,
                tilt_x: pen.tilt[0],
                tilt_y: pen.tilt[1],
                eraser: pen.eraser,
                // The S Pen does not measure its turn about its own axis.
                rotation_available: Some(false),
                ..PenSample::default()
            }));
        }
        let held = tablet.barrel.unwrap_or(self.barrel.get().held);
        self.barrel.set(BarrelInput { held, pressed: tablet.barrel_pressed, ..BarrelInput::default() });
        self.look |= tablet.files;
        let leaving = raw.events.iter().any(|event| matches!(event, egui::Event::WindowFocused(false)));
        eframe::App::raw_input_hook(&mut *self.app, ctx, raw);
        if leaving {
            // Android may end the app before it is seen again.
            prefs_ui::autosave_now(&mut self.app);
        }
    }

    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // Without the pipe nothing says when an answer has come.
        if std::mem::take(&mut self.look) || self.files.picking() || self.pipe.is_none() {
            let paths: Vec<String> = self.files.collect().iter().map(|path| path.to_string_lossy().into_owned()).collect();
            if !paths.is_empty() {
                self.app.open_paths_in_order(&paths);
            }
            if self.files.picking() {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
        }
        eframe::App::logic(&mut *self.app, ctx, frame);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.count_frame();
        self.hold_view();
        eframe::App::ui(&mut *self.app, ui, frame);
        let view = self.hold_view();
        self.show_bar(ui.ctx(), view);
    }

    fn on_exit(&mut self) {
        eframe::App::on_exit(&mut *self.app);
    }
}
