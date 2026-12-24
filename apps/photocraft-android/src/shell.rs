//! The Android shell around the app: start-up, the frame's tablet input, files from the system picker, and the bar over
//! the canvas.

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

use crate::bar::{Bar, Pressed};
use crate::bridge::TabletFiles;
use crate::cores::Cores;
use crate::input::{Input, Pipe};
use crate::viewport_lock::{Placement, ViewportLock};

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

/// Reads total physical memory in GiB from `/proc/meminfo` (defaults to 8 GiB on Tab S8).
fn total_memory_gib() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else { return 8 };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            if let Some(kib) = rest.split_whitespace().next().and_then(|value| value.parse::<u64>().ok()) {
                return (kib / (1024 * 1024)).max(1);
            }
        }
    }
    8
}

/// Cap Rayon's global pool to 4 threads on mobile SoCs so heavy filters and composites never saturate all 8 cores
/// simultaneously, leaving clean CPU & thermal headroom for the 120 Hz UI/Vulkan submit thread.
fn configure_worker_pool() {
    let cores = std::thread::available_parallelism().map(std::num::NonZeroUsize::get).unwrap_or(8);
    let workers = cores.clamp(2, 4);
    let _ = rayon::ThreadPoolBuilder::new().num_threads(workers).build_global();
}

/// Runs the app until its window closes.
pub(crate) fn run(app: android_activity::AndroidApp) {
    if log::set_logger(&Logcat).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    let private = app.internal_data_path().unwrap_or_else(std::env::temp_dir);
    let shared = app.external_data_path().unwrap_or_else(|| private.clone());
    keep_panics(&private);
    photocraft_raster::memory::set_heap_counter(|| crate::ALLOCATOR.allocated() as u64);
    configure_worker_pool();

    let mut options = eframe::NativeOptions {
        android_app: Some(app),
        // The app has its own fallback fonts, as on the desktop.
        system_font_fallback: false,
        persist_window: false,
        ..Default::default()
    };
    // A frame a refresh, without tearing: 120 Hz while cool, stepping smoothly to 60 Hz under thermal load.
    options.wgpu_options.surface.present_mode = eframe::wgpu::PresentMode::AutoVsync;
    gpu_canvas::use_adapter_limits(&mut options.wgpu_options.wgpu_setup);
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(create) = &mut options.wgpu_options.wgpu_setup {
        create.power_preference = eframe::wgpu::PowerPreference::HighPerformance;
        create.instance_descriptor.backends = eframe::wgpu::Backends::VULKAN | eframe::wgpu::Backends::GL;
        // Favor lean Vulkan allocator slabs on shared-RAM Android tablets to keep VRAM and memory heat down.
        let base_descriptor = create.device_descriptor.clone();
        create.device_descriptor = Arc::new(move |adapter| {
            let mut desc = base_descriptor(adapter);
            desc.memory_hints = eframe::wgpu::MemoryHints::MemoryUsage;
            desc
        });
    }
    let result = eframe::run_native("PhotoCraft", options, Box::new(move |cc| Ok(Box::new(Shell::new(cc, &private, shared)))));
    if let Err(error) = result {
        log::error!("PhotoCraft could not start: {error}");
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
    cores: Option<Cores>,
    thermal_status: u8,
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
        ctx.all_styles_mut(|style| style.animation_time = 0.12);
        let mut app = PhotocraftApp::with_context(ctx.clone(), Session::new(), services);
        app.background_jobs = true;
        if first_run {
            let mem_percent = if total_memory_gib() <= 8 { 35 } else { 45 };
            app.session.prefs.edit(|prefs| {
                prefs.enhanced_controls.rotate_view_with_trackpad = true;
                // Keep comfortable OS headroom on 8 GB tablets to avoid swap thrashing and LMK kills.
                prefs.performance.memory_usage_percent = Some(mem_percent);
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
        // The threads that share out heavy work, a thread for each core, before this one leaves the slow cores: they and the
        // threads started above keep every core.
        log::info!("{} worker threads", rayon::current_num_threads());
        let cores = Cores::claim();
        let shell = Self {
            app,
            files,
            pipe,
            input: Input::default(),
            barrel,
            look: true,
            lock: ViewportLock::default(),
            bar,
            cores,
            thermal_status: 0,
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

    /// Where the bar floats: the active document's canvas, or without one the window over its status line.
    fn canvas(&self, ctx: &egui::Context) -> egui::Rect {
        let window = ctx.content_rect();
        let canvas = self.app.last_canvas_rect;
        if self.app.session.active_index().is_some() && canvas.is_positive() { canvas } else { window.with_max_y(window.bottom() - 30.0) }
    }

    fn show_bar(&mut self, ctx: &egui::Context, view: Option<Placement>) {
        let canvas = self.canvas(ctx);
        match self.bar.show(ctx, canvas, &mut self.lock, view) {
            Some(Pressed::Open) => self.files.open_documents(),
            Some(Pressed::Undo) => {
                let _ = self.app.run("edit.undo", serde_json::json!({}));
            }
            Some(Pressed::Redo) => {
                let _ = self.app.run("edit.redo", serde_json::json!({}));
            }
            Some(Pressed::Size) => self.apply_size(ctx),
            None => {}
        }
        if self.bar.fps {
            let perf = &self.app.perf;
            let backend = if perf.gpu { perf.gpu_info.backend.as_str() } else { "cpu" };
            let fallback = perf.gpu_fallback.as_deref().map(|reason| format!(" | {reason}")).unwrap_or_default();
            let heap_mb = crate::ALLOCATOR.allocated() / (1024 * 1024);
            let thermal = match self.thermal_status {
                0..=1 => "Mát",
                2 => "Ấm 60Hz",
                _ => "Nóng 60Hz",
            };
            let text = format!(
                "{:.0} FPS | UI {:.1} ms | vẽ {:.1} ms | tải {:.1} ms | {}M | {thermal} | {backend}{fallback}",
                1000.0 / self.frame_ms.max(0.1),
                perf.ui_ms,
                perf.composite_ms,
                perf.upload_ms,
                heap_mb
            );
            self.bar.show_fps(ctx, canvas, text);
        }
    }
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
        if let Some(level) = tablet.thermal {
            self.thermal_status = level;
            if let Some(cores) = &mut self.cores {
                cores.set_warm(level >= 2);
            }
            log::info!("thermal status -> {level}");
        }
        if self.lock.blocks_zoom() {
            raw.events.retain(|event| match event {
                egui::Event::Zoom(_) => false,
                egui::Event::MouseWheel { modifiers, .. } if modifiers.ctrl || modifiers.command || modifiers.mac_cmd => false,
                _ => true,
            });
        }
        let leaving = raw.events.iter().any(|event| matches!(event, egui::Event::WindowFocused(false)));
        eframe::App::raw_input_hook(&mut *self.app, ctx, raw);
        if leaving || tablet.trim {
            // Android may end the app before it is seen again, or asked to shed memory under pressure.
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
        if let Some(cores) = &mut self.cores {
            cores.tick(Instant::now());
        }
    }

    fn on_exit(&mut self) {
        eframe::App::on_exit(&mut *self.app);
    }
}
