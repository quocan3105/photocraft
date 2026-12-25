//! The browser shell: web `Services`, drag-and-drop, and the eframe web runner.

use photocraft_engine::actions_cmds::ActionsExt;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use photocraft_doc::Document;
use photocraft_ui_egui::i18n;
use photocraft_ui_egui::served_fonts;
use photocraft_ui_egui::theme::AppTheme;
use photocraft_ui_egui::{FileDialogAnswer, FileDialogRequest, PhotocraftApp, Services};
use wasm_bindgen::JsCast as _;

use crate::preset_bridge::{ActionRecovery, SaveWarning};
use crate::web_keys::{FindBindings, active_find_bindings};

mod type_clipboard;

type Inbox = Arc<Mutex<Vec<(String, Vec<u8>)>>>;
type PlaceInbox = photocraft_ui_egui::PlaceInbox;

/// Everything File › Open reads: PhotoCraft, Photoshop, OpenRaster, Krita and Affinity documents, flat images, and
/// Photoshop brushes (.abr), gradients (.grd), layer styles (.asl) and swatches (.aco, .act, .ase), which go to the preset libraries.
const OPEN_EXTS: &[&str] = &[
    "pcraft", "pdn", "ora", "xcf", "xcfgz", "gz", "kra", "krz", "psd", "psb", "psdt", "png", "jpg", "jpeg", "tif", "tiff", "tx", "webp", "gif", "bmp", "tga",
    "ico", "qoi", "exr", "hdr", "pbm", "pgm", "ppm", "pam", "pfm", "dds", "fits", "fit", "fts", "dpx", "cin", "dcm", "dicom", "dc3", "iff", "lbm", "ilbm",
    "heic", "heif", "hif", "dng", "cr2", "cr3", "nef", "nrw", "arw", "pef", "orf", "rw2", "raf", "abr", "grd", "asl", "svg", "svgz", "aco", "act", "ase", "af",
    "afdesign", "afphoto", "afpub",
];
const SVG_EXTS: &[&str] = &["svg", "svgz"];
/// Set once the module has trapped: the page is dead, so nothing is left to protect.
static STOPPED: AtomicBool = AtomicBool::new(false);
const CANVAS_ID: &str = "photocraft_canvas";

/// Fonts the host serves next to the page (`photocraft_ui_egui::served_fonts`): craft-fonts' manifest
/// format, each file relative to the site root. No manifest (a 404) means no served fonts.
const FONTS_MANIFEST: &str = "fonts/manifest.txt";

/// The served fonts: the manifest once read, and what the network has delivered.
#[derive(Default)]
struct ServedFonts {
    /// Font files by family, each with its Subresource Integrity value when the manifest has one.
    files: HashMap<String, Vec<(String, Option<String>)>>,
    /// Families fetched or being fetched: each one once per page load.
    fetched: HashSet<String>,
    /// Downloaded files waiting for the next frame: (family, bytes).
    arrived: Vec<(String, Vec<u8>)>,
}

type Served = Arc<Mutex<ServedFonts>>;

pub fn start() {
    eframe::WebLogger::init(log::LevelFilter::Info).ok();
    wasm_bindgen_futures::spawn_local(async {
        let Some(document) = web_sys::window().and_then(|w| w.document()) else {
            log::error!("no document");
            return;
        };
        let Some(canvas) = document.get_element_by_id(CANVAS_ID).and_then(|e| e.dyn_into::<web_sys::HtmlCanvasElement>().ok()) else {
            log::error!("missing <canvas id=\"{CANVAS_ID}\">");
            return;
        };
        let q = query();
        let force_cpu = q.contains("cpu");
        let show_perf_hud = q.trim_start_matches('?').split('&').any(|kv| kv == "perf" || kv == "perf=1");
        let spen_eraser = query_param(&q, "spen").is_some_and(|v| v.eq_ignore_ascii_case("eraser"));
        let initial_lock = crate::viewport_lock::ViewportLock::from_query(&q);
        apply_dpr_override(&q);
        let ipad = is_ipad_like();
        let android = is_android();
        // `?free-mb=N`: the memory gates and the low-memory warning see only N MiB (diagnostics).
        if let Some(mb) = crate::diagnostics::free_mb(&q) {
            photocraft_raster::headroom::simulate_available(Some(crate::diagnostics::free_bytes(mb)));
        }
        // `?ceiling-mb=N`: cap the wasm32 memory ceiling per device profile:
        // - iPad Pro 2020 (6 GB RAM, Safari JetSam): 2200 MiB
        // - Galaxy Tab S8 / Android Tablet (8 GB+ RAM, Chrome): 3000 MiB (or 2600 MiB on <8 GB)
        let ceiling_mb = query_param(&q, "ceiling-mb").and_then(|s| s.parse::<u64>().ok()).or_else(|| {
            if crate::diagnostics::free_mb(&q).is_some() {
                None
            } else if ipad {
                Some(2200)
            } else if android {
                Some(if device_memory_gb().is_some_and(|gb| gb >= 8.0) { 3000 } else { 2600 })
            } else {
                None
            }
        });
        if let Some(mb) = ceiling_mb {
            photocraft_raster::headroom::set_ceiling(Some(crate::diagnostics::free_bytes(mb)));
            log::info!("photocraft-web: memory ceiling set to {mb} MiB");
        }
        let ui_scale = query_param(&q, "scale").and_then(|s| s.parse::<f32>().ok()).filter(|v| v.is_finite()).map(|v| v.clamp(0.75, 1.75));
        let mut options = eframe::WebOptions::default();
        photocraft_ui_egui::gpu_canvas::use_adapter_limits(&mut options.wgpu_options.wgpu_setup);
        if let eframe::egui_wgpu::WgpuSetup::CreateNew(create) = &mut options.wgpu_options.wgpu_setup {
            create.power_preference = eframe::wgpu::PowerPreference::HighPerformance;
            if q.contains("webgl") {
                create.instance_descriptor.backends = eframe::wgpu::Backends::GL;
            }
        }
        // Hydrate before constructing an interactive session: a late load must never undo a
        // user deletion/reorder. Storage denial or timeout still opens a usable session.
        let (database, presets, mut preset_warnings) = match crate::indexed_presets::load().await {
            Ok((db, bridge, warnings)) => (Some(db), bridge, warnings),
            Err(e) => {
                let bridge = crate::preset_bridge::Bridge::default();
                bridge.unavailable(e);
                (None, bridge, Vec::new())
            }
        };
        let find_bindings = Rc::new(Cell::new(FindBindings::default()));
        options = listen_for_search(&canvas, find_bindings.clone(), options);
        let pen_target = canvas.clone();
        let runner = eframe::WebRunner::new();
        // After the runner's own panic handler, so the message is kept and the runner's handler
        // still runs (a panic aborts the module).
        keep_panic_message();
        // Before the app is built: a trap while building it shows the stopped message too.
        listen_for_trap();
        let result = runner
            .start(
                canvas,
                options,
                Box::new(move |cc| {
                    PhotocraftApp::setup_context(&cc.egui_ctx, AppTheme::pro());
                    let inbox: Inbox = Arc::default();
                    let place_inbox: PlaceInbox = Arc::default();
                    let served: Served = Arc::default();
                    load_font_manifest(served.clone(), cc.egui_ctx.clone());
                    let (session, warnings) = crate::preset_bridge::session(presets.clone());
                    let actions_revision = session.actions().list.revision();
                    preset_warnings.extend(warnings);
                    let drag = listen_drag(&pen_target);
                    let mut services = services(inbox.clone(), place_inbox.clone(), drag_pos_service(pen_target.clone(), drag));
                    let clipboard = type_clipboard::Browser::listen();
                    let pasted = clipboard.pasted.clone();
                    services.type_clipboard = Some(Box::new(clipboard));
                    let mut initial = Some(load_initial_preferences(&presets, database.is_some() && !session.actions().list.actions().is_empty()));
                    services.load_prefs = Some(Box::new(move || initial.take().unwrap_or_else(stored_preferences)));
                    let mut app = PhotocraftApp::with_context(cc.egui_ctx.clone(), session, services);
                    find_bindings.set(active_find_bindings(&app));
                    if !preset_warnings.is_empty() {
                        photocraft_ui_egui::notices::post(
                            &mut app,
                            i18n::t("Some brush presets could not be loaded"),
                            preset_warnings,
                            photocraft_ui_egui::notices::Tone::Bad,
                            None,
                        );
                    }
                    let gesture_queue = Rc::new(Cell::new(None));
                    listen_pen(&pen_target, app.stylus.feed.clone(), spen_eraser, gesture_queue.clone(), cc.egui_ctx.clone());
                    listen_contextmenu(&pen_target);
                    listen_magic_keyboard();
                    listen_fullscreen_keyboard_lock();
                    if let Some(scale) = ui_scale {
                        cc.egui_ctx.set_zoom_factor(scale);
                    }
                    if ipad || android {
                        app.session.prefs.edit(|p| {
                            p.enhanced_controls.rotate_view_with_trackpad = true;
                        });
                    }
                    app.set_theme(&cc.egui_ctx, AppTheme::pro());
                    // Smooth UI transitions (menus, hover, sliders) on iPadOS & Android 60/120 Hz displays.
                    cc.egui_ctx.all_styles_mut(|s| {
                        s.animation_time = 0.14;
                    });
                    if let Some(rs) = cc.wgpu_render_state.clone()
                        && !force_cpu
                    {
                        log::info!("photocraft-web: wgpu backend {:?}", rs.adapter.get_info().backend);
                        app.set_wgpu(rs);
                    }
                    let unsaved = Arc::new(AtomicBool::new(false));
                    guard_unload(unsaved.clone());
                    if android {
                        guard_android_back(unsaved.clone());
                    }
                    let autosave_state = Rc::new(std::cell::RefCell::new(AutosaveState::default()));
                    let flush_requested = Rc::new(Cell::new(false));
                    install_autosave_hooks(autosave_state.clone(), flush_requested.clone(), cc.egui_ctx.clone());
                    Ok(Box::new(WebShell {
                        pasted,
                        app,
                        inbox,
                        place_inbox,
                        dropped: Vec::new(),
                        unsaved,
                        served,
                        served_dirty: Arc::new(AtomicBool::new(false)),
                        database,
                        presets,
                        ui_language: "",
                        actions_revision,
                        prefs_revision: None,
                        find_bindings,
                        show_perf_hud,
                        last_frame_ms: 0.0,
                        smoothed_fps: 0.0,
                        viewport_lock: initial_lock,
                        gesture_queue,
                        autosave_state,
                        autosave_schedule: crate::indexed_autosave::AutosaveSchedule::default(),
                        autosave_flush_requested: flush_requested,
                        autosave_had_unsaved: false,
                    }))
                }),
            )
            .await;
        if let Some(el) = document.get_element_by_id("photocraft_loading") {
            match result {
                Ok(()) => el.remove(),
                Err(e) => el.set_inner_html(&format!("<p>PhotoCraft failed to start: {e:?}</p><p>A browser with WebGPU or WebGL2 is required.</p>")),
            }
        }
    });
}

/// Optional `?dpr=<0.75..2.5>` backing-store density cap applied before eframe initializes.
/// On iPad Pro 2020 (native 2x Retina, 120 Hz), `?dpr=1.5` cuts shaded framebuffer pixels by 44%
/// while keeping exact CSS-pixel pointer & Apple Pencil coordinates.
fn apply_dpr_override(q: &str) {
    let Some(raw) = query_param(q, "dpr").and_then(|s| s.parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 0.75 && *v <= 2.5) else {
        return;
    };
    let Some(window) = web_sys::window() else { return };
    let native = window.device_pixel_ratio();
    let clamped = raw.min(native.max(1.0));
    let desc = js_sys::Object::new();
    let getter = wasm_bindgen::closure::Closure::<dyn Fn() -> f64>::new(move || clamped);
    let _ = js_sys::Reflect::set(&desc, &"get".into(), getter.as_ref());
    let _ = js_sys::Reflect::set(&desc, &"configurable".into(), &wasm_bindgen::JsValue::TRUE);
    if js_sys::Reflect::define_property(&window, &"devicePixelRatio".into(), &desc).unwrap_or(false) {
        getter.forget();
        log::info!("photocraft-web: devicePixelRatio capped to {clamped:.2}x (native {native:.2}x)");
    }
}

/// Pair the canvas keydown with the logical key eframe resolves synchronously.
fn listen_for_search(canvas: &web_sys::HtmlCanvasElement, bindings: Rc<Cell<FindBindings>>, options: eframe::WebOptions) -> eframe::WebOptions {
    use wasm_bindgen::closure::Closure;
    let keydown = Rc::new(Cell::new(None));
    let cb = Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new({
        let keydown = keydown.clone();
        move |event: web_sys::KeyboardEvent| {
            if !STOPPED.load(Ordering::Relaxed) {
                keydown.set(Some(event));
            }
        }
    });
    // Capture runs before eframe's canvas keydown listener, which uses the bubble phase.
    if canvas.add_event_listener_with_callback_and_bool("keydown", cb.as_ref().unchecked_ref(), true).is_err() {
        return options;
    }
    cb.forget();

    let canvas: web_sys::EventTarget = canvas.clone().into();
    let stop_propagation = options.should_stop_propagation;
    let should_stop_propagation = Box::new(move |resolved: &egui::Event| {
        // current_target is cleared when a dispatch ends, including keydowns eframe ignores.
        if let Some(event) = keydown.take()
            && event.target().as_ref() == Some(&canvas)
            && event.current_target().as_ref() == Some(&canvas)
        {
            let modifiers =
                egui::Modifiers { alt: event.alt_key(), ctrl: event.ctrl_key(), shift: event.shift_key(), mac_cmd: event.meta_key(), command: false };
            if bindings.get().matches(resolved, &event.key(), &event.code(), modifiers, event.is_composing()) {
                event.prevent_default();
            }
        }
        stop_propagation(resolved)
    });
    eframe::WebOptions { should_stop_propagation, ..options }
}

/// Quick multi-finger tap gesture emitted into `raw_input_hook`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TouchShortcut {
    Undo,
    Redo,
}

/// True when a DOM `TouchEvent` contains at least one Apple Pencil / stylus touch
/// (`Touch.touchType === "stylus"` on iPadOS Safari).
fn touch_event_has_stylus(e: &web_sys::TouchEvent) -> bool {
    let Ok(list) = js_sys::Reflect::get(e, &"changedTouches".into()) else { return false };
    let len = js_sys::Reflect::get(&list, &"length".into()).ok().and_then(|v| v.as_f64()).unwrap_or(0.0) as u32;
    for i in 0..len {
        if let Ok(touch) = js_sys::Reflect::get_u32(&list, i)
            && js_sys::Reflect::get(&touch, &"touchType".into()).ok().and_then(|v| v.as_string()).as_deref() == Some("stylus")
        {
            return true;
        }
    }
    false
}

/// Count active touches (`e.touches.length`) and return first touch `(clientX, clientY)` via Reflect.
fn touch_list_summary(e: &web_sys::TouchEvent, prop: &str) -> (u32, Option<(f64, f64)>) {
    let Ok(list) = js_sys::Reflect::get(e, &prop.into()) else { return (0, None) };
    let len = js_sys::Reflect::get(&list, &"length".into()).ok().and_then(|v| v.as_f64()).unwrap_or(0.0) as u32;
    let first = (len > 0).then(|| {
        let t = js_sys::Reflect::get_u32(&list, 0).ok()?;
        let x = js_sys::Reflect::get(&t, &"clientX".into()).ok()?.as_f64()?;
        let y = js_sys::Reflect::get(&t, &"clientY".into()).ok()?.as_f64()?;
        Some((x, y))
    }).flatten();
    (len, first)
}

/// Push a single pen sample from `e` into `feed`.
fn push_pen_sample(
    e: &web_sys::PointerEvent,
    ty: &str,
    spen_eraser: bool,
    rotation_state: &Cell<crate::pen_rotation::RotationTracker>,
    feed: &photocraft_ui_egui::stylus::StylusFeed,
) {
    use photocraft_ui_egui::stylus::PenSample;
    let rotation = e.twist() as f32;
    let mut tracker = rotation_state.get();
    let rotation_available = if ty != "pointercancel" && ty != "pointerleave" {
        tracker.observe(e.pointer_id(), e.twist())
    } else {
        tracker.clear();
        None
    };
    rotation_state.set(tracker);
    // W3C Pointer Events: `buttons` bit 5 (32) is eraser; on Android S Pen `?spen=eraser`
    // also maps the side barrel button (`buttons` bit 1 = 2) to the Eraser tool.
    let eraser = (e.buttons() & 32 != 0) || (spen_eraser && (e.buttons() & 2 != 0));
    feed.set(Some(PenSample {
        rotation_available,
        pressure: e.pressure(),
        tilt_x: e.tilt_x() as f32,
        tilt_y: e.tilt_y() as f32,
        rotation,
        eraser,
    }));
}

/// Pen pressure, tilt, twist, 240 Hz coalesced samples, and the eraser button from Pointer Events
/// into the app's stylus feed, plus stylus-safe palm rejection (with 350 ms grace window) and
/// 2-finger tap Undo / 3-finger tap Redo gestures on iPadOS & Android tablets.
///
/// Uses capture + passive on `pointermove` so `StylusFeed` updates *before* eframe's bubble
/// handler (zero 1-sample lag) without stalling Safari's compositor.
fn listen_pen(
    target: &web_sys::HtmlCanvasElement,
    feed: photocraft_ui_egui::stylus::StylusFeed,
    spen_eraser: bool,
    gestures: Rc<Cell<Option<TouchShortcut>>>,
    ctx: egui::Context,
) {
    use wasm_bindgen::closure::Closure;
    let rotation_state = Rc::new(Cell::new(crate::pen_rotation::RotationTracker::default()));
    let pen_active = Rc::new(Cell::new(false));
    let pen_last_ms = Rc::new(Cell::new(-10_000.0_f64));
    let active_opts = web_sys::AddEventListenerOptions::new();
    active_opts.set_capture(true);
    active_opts.set_passive(false);
    let capture_passive_opts = web_sys::AddEventListenerOptions::new();
    capture_passive_opts.set_capture(true);
    capture_passive_opts.set_passive(true);

    for kind in ["pointerdown", "pointermove", "pointerup", "pointercancel", "pointerleave"] {
        let feed = feed.clone();
        let rotation_state = rotation_state.clone();
        let pen_active = pen_active.clone();
        let pen_last_ms = pen_last_ms.clone();
        let canvas = target.clone();
        let is_down = kind == "pointerdown";
        let cb = Closure::<dyn FnMut(web_sys::PointerEvent)>::new(move |e: web_sys::PointerEvent| {
            let ty = e.type_();
            let ptype = e.pointer_type();
            let now = js_sys::Date::now();
            if ptype == "touch" {
                let recent_pen = pen_active.get() || (now - pen_last_ms.get() < 350.0);
                if recent_pen {
                    if is_down {
                        e.stop_immediate_propagation();
                        if e.cancelable() {
                            e.prevent_default();
                        }
                    }
                    return;
                }
                if ty == "pointerup" && e.target().as_ref() == Some(canvas.unchecked_ref::<web_sys::EventTarget>()) {
                    canvas.focus().ok();
                }
                return;
            }
            if ptype != "pen" {
                if ty == "pointerdown" {
                    feed.set(None);
                }
                return;
            }
            pen_last_ms.set(now);
            if ty == "pointerdown" {
                pen_active.set(true);
            } else if matches!(ty.as_str(), "pointerup" | "pointercancel" | "pointerleave") {
                pen_active.set(false);
            }
            if ty == "pointerup" {
                let mut tracker = rotation_state.get();
                tracker.clear();
                rotation_state.set(tracker);
                canvas.focus().ok();
                return;
            }
            // Keep S Pen Air View hover alive without clearing the pen cursor when buttons == 0.
            if ty == "pointermove" && e.buttons() == 0 {
                return;
            }
            let pen = e.buttons() != 0 && ty != "pointercancel" && ty != "pointerleave";
            if !pen {
                feed.set(None);
                return;
            }
            // Feed 240 Hz Apple Pencil 2 coalesced samples when available (Safari 17+ / Chrome).
            if ty == "pointermove" && js_sys::Reflect::has(&e, &"getCoalescedEvents".into()).unwrap_or(false) {
                let coalesced = e.get_coalesced_events();
                if coalesced.length() > 0 {
                    for sample in coalesced.iter() {
                        if let Ok(ce) = sample.dyn_into::<web_sys::PointerEvent>() {
                            push_pen_sample(&ce, &ty, spen_eraser, &rotation_state, &feed);
                        }
                    }
                    return;
                }
            }
            push_pen_sample(&e, &ty, spen_eraser, &rotation_state, &feed);
        });
        let opts = if is_down { &active_opts } else { &capture_passive_opts };
        if target.add_event_listener_with_callback_and_add_event_listener_options(kind, cb.as_ref().unchecked_ref(), opts).is_ok() {
            cb.forget();
        }
    }

    // Drop paired DOM touch events ONLY from direct finger/palm touches while Apple Pencil / S Pen is
    // active (or within the 350 ms grace window), never blocking the stylus's own touch events.
    // Also detects quick 2-finger tap (Undo) and 3-finger tap (Redo) on the canvas.
    let tap_start_ms = Rc::new(Cell::new(0.0_f64));
    let tap_max_fingers = Rc::new(Cell::new(0_u32));
    let tap_origin = Rc::new(Cell::new(None::<(f64, f64)>));
    let tap_moved = Rc::new(Cell::new(false));

    for kind in ["touchstart", "touchmove", "touchend", "touchcancel"] {
        let pen_active = pen_active.clone();
        let pen_last_ms = pen_last_ms.clone();
        let tap_start_ms = tap_start_ms.clone();
        let tap_max_fingers = tap_max_fingers.clone();
        let tap_origin = tap_origin.clone();
        let tap_moved = tap_moved.clone();
        let gestures = gestures.clone();
        let ctx = ctx.clone();
        let is_cancel_kind = matches!(kind, "touchstart" | "touchmove");
        let cb = Closure::<dyn FnMut(web_sys::TouchEvent)>::new(move |e: web_sys::TouchEvent| {
            let now = js_sys::Date::now();
            if touch_event_has_stylus(&e) {
                tap_max_fingers.set(0);
                return;
            }
            let recent_pen = pen_active.get() || (now - pen_last_ms.get() < 350.0);
            if recent_pen {
                tap_max_fingers.set(0);
                if is_cancel_kind {
                    e.stop_immediate_propagation();
                    if e.cancelable() {
                        e.prevent_default();
                    }
                }
                return;
            }
            let (active_count, first_pos) = touch_list_summary(&e, "touches");
            match e.type_().as_str() {
                "touchstart" => {
                    if tap_max_fingers.get() == 0 {
                        tap_start_ms.set(now);
                        tap_origin.set(first_pos);
                        tap_moved.set(false);
                    }
                    if active_count > tap_max_fingers.get() {
                        tap_max_fingers.set(active_count);
                    }
                }
                "touchmove" => {
                    if let (Some((x0, y0)), Some((x1, y1))) = (tap_origin.get(), first_pos)
                        && ((x1 - x0).hypot(y1 - y0) > 16.0)
                    {
                        tap_moved.set(true);
                    }
                }
                "touchend" => {
                    if active_count == 0 {
                        let max_f = tap_max_fingers.replace(0);
                        let dt = now - tap_start_ms.get();
                        if !tap_moved.get() && (15.0..=280.0).contains(&dt) {
                            let shortcut = match max_f {
                                2 => Some(TouchShortcut::Undo),
                                3 => Some(TouchShortcut::Redo),
                                _ => None,
                            };
                            if let Some(s) = shortcut {
                                gestures.set(Some(s));
                                ctx.request_repaint();
                            }
                        }
                        tap_origin.set(None);
                    }
                }
                _ => {
                    tap_max_fingers.set(0);
                    tap_origin.set(None);
                }
            }
        });
        let opts = if is_cancel_kind { &active_opts } else { &capture_passive_opts };
        if target.add_event_listener_with_callback_and_add_event_listener_options(kind, cb.as_ref().unchecked_ref(), opts).is_ok() {
            cb.forget();
        }
    }
}

/// Suppresses the browser's native context menu on the canvas so S Pen barrel button & Book
/// Cover / Magic Keyboard right-clicks reach PhotoCraft's own context menus.
fn listen_contextmenu(target: &web_sys::HtmlCanvasElement) {
    use wasm_bindgen::closure::Closure;
    let cb = Closure::<dyn FnMut(web_sys::Event)>::new(|e: web_sys::Event| {
        e.prevent_default();
    });
    if target.add_event_listener_with_callback("contextmenu", cb.as_ref().unchecked_ref()).is_ok() {
        cb.forget();
    }
}

/// Prevents Safari / Chrome Android from hijacking Magic Keyboard / Book Cover Keyboard Cmd/Ctrl
/// chords (`Cmd/Ctrl+Z`, `=`, `-`, `0`, `S`, `O`, …; plus `Ctrl+T/W/N/R` in fullscreen).
fn listen_magic_keyboard() {
    use wasm_bindgen::closure::Closure;
    let Some(window) = web_sys::window() else { return };
    let cb = Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |e: web_sys::KeyboardEvent| {
        if STOPPED.load(Ordering::Relaxed) {
            return;
        }
        let Some(target) = e.target() else { return };
        let to_app = target.has_type::<web_sys::HtmlCanvasElement>()
            || target
                .dyn_ref::<web_sys::HtmlInputElement>()
                .and_then(|input| input.previous_element_sibling())
                .is_some_and(|before| before.has_type::<web_sys::HtmlCanvasElement>());
        if !to_app {
            return;
        }
        let mods = egui::Modifiers {
            alt: e.alt_key(),
            ctrl: e.ctrl_key(),
            shift: e.shift_key(),
            mac_cmd: e.meta_key(),
            command: e.ctrl_key() || e.meta_key(),
        };
        let key = e.key();
        let code = e.code();
        let alt_graph = e.get_modifier_state("AltGraph");
        let composing = e.is_composing();
        let fullscreen = web_sys::window().and_then(|w| w.document()).and_then(|d| d.fullscreen_element()).is_some();
        if crate::web_keys::should_prevent_browser_chord(&key, &code, mods, alt_graph, composing)
            || (fullscreen && crate::web_keys::should_prevent_fullscreen_chord(&key, &code, mods, alt_graph, composing))
        {
            e.prevent_default();
        }
    });
    if window.add_event_listener_with_callback_and_bool("keydown", cb.as_ref().unchecked_ref(), true).is_ok() {
        cb.forget();
    }
}

/// On Chromium / Android Chrome (Galaxy Tab S8), requests Keyboard Lock whenever the page enters
/// fullscreen so `Ctrl+T` (Free Transform), `Ctrl+W`, `Ctrl+N`, `Ctrl+R` reach PhotoCraft.
fn listen_fullscreen_keyboard_lock() {
    use wasm_bindgen::closure::Closure;
    let Some(document) = web_sys::window().and_then(|w| w.document()) else { return };
    let doc_cb = document.clone();
    let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |_: web_sys::Event| {
        let Some(nav) = web_sys::window().map(|w| w.navigator()) else { return };
        let Ok(kb) = js_sys::Reflect::get(&nav, &"keyboard".into()) else { return };
        if !kb.is_object() {
            return;
        }
        if doc_cb.fullscreen_element().is_some() {
            if let Ok(lock_fn) = js_sys::Reflect::get(&kb, &"lock".into())
                && let Ok(func) = lock_fn.dyn_into::<js_sys::Function>()
            {
                let keys = js_sys::Array::new();
                for k in ["KeyT", "KeyW", "KeyN", "KeyR", "KeyS", "KeyO", "KeyZ", "Equal", "Minus", "Digit0", "Escape"] {
                    keys.push(&k.into());
                }
                let _ = func.call1(&kb, &keys);
            }
        } else if let Ok(unlock_fn) = js_sys::Reflect::get(&kb, &"unlock".into())
            && let Ok(func) = unlock_fn.dyn_into::<js_sys::Function>()
        {
            let _ = func.call0(&kb);
        }
    });
    if document.add_event_listener_with_callback("fullscreenchange", cb.as_ref().unchecked_ref()).is_ok() {
        cb.forget();
    }
}

/// Prevents accidental Android edge-swipe Back navigation from closing the app while unsaved work
/// is open.
fn guard_android_back(unsaved: Arc<AtomicBool>) {
    use wasm_bindgen::closure::Closure;
    let Some(window) = web_sys::window() else { return };
    if let Ok(history) = window.history() {
        let _ = history.push_state_with_url(&wasm_bindgen::JsValue::NULL, "", None);
    }
    let win_cb = window.clone();
    let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |_: web_sys::Event| {
        if STOPPED.load(Ordering::Relaxed) {
            return;
        }
        if unsaved.load(Ordering::Relaxed)
            && let Ok(history) = win_cb.history()
        {
            let _ = history.push_state_with_url(&wasm_bindgen::JsValue::NULL, "", None);
        }
    });
    if window.add_event_listener_with_callback("popstate", cb.as_ref().unchecked_ref()).is_ok() {
        cb.forget();
    }
}

/// The pointer in a drag over the page, in CSS pixels relative to the viewport (`clientX`,
/// `clientY`): the last `dragover` or `drop` event's.
type DragPos = Rc<Cell<Option<(f32, f32)>>>;

/// Follows files dragged over the canvas. eframe's drop events carry no pointer position and the
/// page gets no pointer events during a drag, so this is where a drop lands: on the document's
/// canvas it places the files, elsewhere it opens them (#5749).
fn listen_drag(target: &web_sys::HtmlCanvasElement) -> DragPos {
    use wasm_bindgen::closure::Closure;
    let pos = DragPos::default();
    for kind in ["dragover", "drop"] {
        let pos = pos.clone();
        // A DragEvent is a MouseEvent: only its client position is read.
        let cb = Closure::<dyn FnMut(web_sys::MouseEvent)>::new(move |e: web_sys::MouseEvent| pos.set(Some((e.client_x() as f32, e.client_y() as f32))));
        if target.add_event_listener_with_callback(kind, cb.as_ref().unchecked_ref()).is_ok() {
            cb.forget();
        }
    }
    pos
}

/// `Services::cursor_pos` for the web: the last drag position in egui points, mapped as eframe
/// maps pointer events (relative to the canvas, divided by the zoom factor).
fn drag_pos_service(canvas: web_sys::HtmlCanvasElement, pos: DragPos) -> photocraft_ui_egui::CursorPosFn {
    Box::new(move |ctx: &egui::Context| {
        let (x, y) = pos.get()?;
        let rect = canvas.get_bounding_client_rect();
        let zoom = ctx.zoom_factor();
        (zoom.is_finite() && zoom > 0.0).then(|| egui::pos2((x - rect.left() as f32) / zoom, (y - rect.top() as f32) / zoom))
    })
}

/// Closing or reloading the tab while a document has unsaved changes asks first, as closing the
/// desktop window does: the browser shows its own "Leave site?" prompt (#1380). `unsaved` is
/// refreshed every frame by [`WebShell`]. Once the module has stopped ([`STOPPED`]) the prompt is
/// skipped: the document can't be saved any more, and Reload is the only way on.
fn guard_unload(unsaved: Arc<AtomicBool>) {
    use wasm_bindgen::closure::Closure;
    let Some(window) = web_sys::window() else { return };
    let cb = Closure::<dyn FnMut(web_sys::BeforeUnloadEvent)>::new(move |e: web_sys::BeforeUnloadEvent| {
        if STOPPED.load(Ordering::Relaxed) {
            return;
        }
        if unsaved.load(Ordering::Relaxed) {
            e.prevent_default();
            // Older browsers show the prompt only when a return value is set.
            e.set_return_value("");
        }
    });
    if window.add_event_listener_with_callback("beforeunload", cb.as_ref().unchecked_ref()).is_ok() {
        cb.forget();
    }
}

/// Keeps the message of a panic, then calls the handler that was installed before (the web
/// runner's, which logs it). A panic aborts the module, so the trap that follows has no message of
/// its own; this is what lets the stopped page tell an internal error from running out of memory.
fn keep_panic_message() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        crate::diagnostics::record_panic(&info.to_string());
        previous(info);
    }));
}

/// Shows the page's static `#photocraft_stopped` message when the module traps. The page learns of
/// a trap as an uncaught `WebAssembly.RuntimeError` (the `error` event) or, inside a spawned
/// future, an unhandled rejection. The module may be mid-call and its runner still borrowed, so
/// the handler touches no app state: it sets [`STOPPED`] and the element, nothing more.
fn listen_for_trap() {
    use wasm_bindgen::closure::Closure;
    let Some(window) = web_sys::window() else { return };
    let on_error = Closure::<dyn FnMut(web_sys::ErrorEvent)>::new(move |e: web_sys::ErrorEvent| {
        let error = e.error();
        let (name, message) = error_parts(&error, &e.message());
        if crate::diagnostics::is_trap(&name, &message) {
            show_stopped(&message);
        }
    });
    if window.add_event_listener_with_callback("error", on_error.as_ref().unchecked_ref()).is_ok() {
        on_error.forget();
    }
    let on_rejection = Closure::<dyn FnMut(web_sys::PromiseRejectionEvent)>::new(move |e: web_sys::PromiseRejectionEvent| {
        let (name, message) = error_parts(&e.reason(), "");
        if crate::diagnostics::is_trap(&name, &message) {
            show_stopped(&message);
        }
    });
    if window.add_event_listener_with_callback("unhandledrejection", on_rejection.as_ref().unchecked_ref()).is_ok() {
        on_rejection.forget();
    }
}

/// The name and message of a thrown value; `fallback` is the event's own message when the value
/// is not an `Error`.
fn error_parts(value: &wasm_bindgen::JsValue, fallback: &str) -> (String, String) {
    match value.dyn_ref::<js_sys::Error>() {
        Some(error) => (String::from(error.name()), String::from(error.message())),
        None => (String::new(), value.as_string().unwrap_or_else(|| fallback.to_owned())),
    }
}

/// Reveals `#photocraft_stopped` with the cause. Does as little as possible.
fn show_stopped(trap_message: &str) {
    STOPPED.store(true, Ordering::Relaxed);
    let detail = crate::diagnostics::detail(crate::diagnostics::take_panic().as_deref(), trap_message);
    let Some(document) = web_sys::window().and_then(|w| w.document()) else { return };
    if let Some(el) = document.get_element_by_id("photocraft_stopped_detail") {
        el.set_text_content(Some(&detail));
    }
    if let Some(el) = document.get_element_by_id("photocraft_stopped") {
        let _ = el.remove_attribute("hidden");
    }
}

fn query() -> String {
    web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default()
}

fn query_param<'a>(q: &'a str, name: &str) -> Option<&'a str> {
    q.trim_start_matches('?').split('&').find_map(|pair| pair.strip_prefix(name)?.strip_prefix('=')).filter(|v| !v.is_empty())
}

/// Detects iPadOS Safari (desktop-class iPad reports `MacIntel` with `maxTouchPoints > 1`, older
/// reports `iPad` in the user agent).
fn is_ipad_like() -> bool {
    let Some(nav) = web_sys::window().map(|w| w.navigator()) else { return false };
    let ua = nav.user_agent().unwrap_or_default();
    if ua.contains("iPad") {
        return true;
    }
    let platform = nav.platform().unwrap_or_default();
    platform == "MacIntel" && nav.max_touch_points() > 1
}

fn is_android() -> bool {
    web_sys::window().map(|w| w.navigator()).and_then(|n| n.user_agent().ok()).is_some_and(|ua| ua.contains("Android"))
}

fn device_memory_gb() -> Option<f64> {
    let nav = web_sys::window()?.navigator();
    js_sys::Reflect::get(&nav, &"deviceMemory".into()).ok()?.as_f64()
}

/// Reads the served font manifest, if the host has one, and lists its families in the font menus.
fn load_font_manifest(served: Served, ctx: egui::Context) {
    wasm_bindgen_futures::spawn_local(async move {
        // Most hosts serve no fonts: a missing manifest is the normal case, not an error.
        let bytes = match fetch_bytes(FONTS_MANIFEST, None).await {
            Ok(bytes) => bytes,
            Err(e) => {
                log::debug!("{FONTS_MANIFEST}: not loaded: {e}");
                return;
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        // A host that answers unknown paths with its HTML page (single-page app fallback).
        if text.trim_start().starts_with('<') {
            return;
        }
        let (fonts, skipped) = served_fonts::parse_manifest(&text);
        for s in skipped {
            log::warn!("{FONTS_MANIFEST}: skipped {s}");
        }
        let mut files: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
        for f in &fonts {
            files.entry(f.family.clone()).or_default().push((f.file.clone(), f.integrity.clone()));
        }
        log::info!("photocraft-web: {} served font families", files.len());
        served.lock().unwrap_or_else(PoisonError::into_inner).files = files;
        // The families for the font menus, and the script fallbacks (the manifest's `scripts`).
        served_fonts::add_fonts(&fonts);
        // Fetch now the fallbacks of the scripts the browser's languages use (an Arabic reader gets
        // the Arabic font before typing); the rest is fetched when text or a font menu needs it.
        // Also the interface language's: `serve_fonts` asked for it once already, maybe before
        // this manifest arrived, when no fallback was registered yet.
        let ui_language = photocraft_ui_egui::i18n::current().code();
        served_fonts::request_for_languages(browser_languages().iter().map(String::as_str).chain([ui_language]));
        ctx.request_repaint();
    });
}

/// The browser's preferred languages (`navigator.languages`, e.g. `["ar-EG", "en"]`).
fn browser_languages() -> Vec<String> {
    web_sys::window().map(|w| w.navigator().languages().iter().filter_map(|l| l.as_string()).collect()).unwrap_or_default()
}

/// GET `url` (a relative path on the same origin) and read the whole body. With `integrity` (a
/// Subresource Integrity value), the browser rejects a body whose hash differs.
async fn fetch_bytes(url: &str, integrity: Option<&str>) -> Result<Vec<u8>, String> {
    use wasm_bindgen_futures::JsFuture;
    if !served_fonts::is_relative_path(url) {
        return Err("url must be a relative path".into());
    }
    let js = |e: wasm_bindgen::JsValue| format!("{e:?}");
    let window = web_sys::window().ok_or("no window")?;
    let init = web_sys::RequestInit::new();
    init.set_mode(web_sys::RequestMode::SameOrigin);
    if let Some(sri) = integrity {
        init.set_integrity(sri);
    }
    let request = window.fetch_with_str_and_init(url, &init);
    let resp: web_sys::Response = JsFuture::from(request).await.map_err(js)?.dyn_into().map_err(|_| "not a Response")?;
    if !resp.ok() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let body = JsFuture::from(resp.array_buffer().map_err(js)?).await.map_err(js)?;
    Ok(js_sys::Uint8Array::new(&body).to_vec())
}

/// Shared async state between `indexed_autosave` tasks and `WebShell`.
#[derive(Default)]
struct AutosaveState {
    db: Option<web_sys::IdbDatabase>,
    recovery: Option<crate::indexed_autosave::SavedSummary>,
    recovering: bool,
    save_finished: Option<bool>,
}

/// Opens `photocraft.autosave` in the background (zero startup latency), probes for a recovery
/// summary, and hooks `visibilitychange` (hidden) + `pagehide` so dirty documents flush before
/// iPadOS Safari JetSam can freeze or terminate the tab.
fn install_autosave_hooks(
    state: Rc<std::cell::RefCell<AutosaveState>>,
    flush_requested: Rc<Cell<bool>>,
    ctx: egui::Context,
) {
    use wasm_bindgen::closure::Closure;
    let state_open = state.clone();
    let ctx_open = ctx.clone();
    wasm_bindgen_futures::spawn_local(async move {
        match crate::indexed_autosave::open_and_probe().await {
            Ok((db, summary)) => {
                let mut s = state_open.borrow_mut();
                s.db = Some(db);
                if summary.is_some() {
                    s.recovery = summary;
                    ctx_open.request_repaint();
                }
            }
            Err(e) => log::debug!("photocraft-web: autosave IDB unavailable: {e}"),
        }
    });
    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        let doc_check = doc.clone();
        let flag = flush_requested.clone();
        let wake = ctx.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |_| {
            if doc_check.hidden() {
                flag.set(true);
                wake.request_repaint();
            }
        });
        if doc.add_event_listener_with_callback("visibilitychange", cb.as_ref().unchecked_ref()).is_ok() {
            cb.forget();
        }
    }
    if let Some(w) = web_sys::window() {
        let flag = flush_requested;
        let wake = ctx;
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |_| {
            flag.set(true);
            wake.request_repaint();
        });
        if w.add_event_listener_with_callback("pagehide", cb.as_ref().unchecked_ref()).is_ok() {
            cb.forget();
        }
    }
}

/// Wraps the app to read dropped files asynchronously (browsers can't read them synchronously,
/// so the app's own drop path can't handle them) and feed them through the inboxes.
struct WebShell {
    pasted: std::rc::Rc<std::cell::RefCell<crate::paste_queue::PasteQueue>>,
    app: Box<PhotocraftApp>,
    /// Dropped files to open as documents.
    inbox: Inbox,
    /// Dropped files to place on the active document's canvas.
    place_inbox: PlaceInbox,
    /// The frame's dropped files, taken in `raw_input_hook` before the pass begins, so the framework's window drop
    /// target never sees them and opens or places them a second time (#24251); `logic` handles them.
    dropped: Vec<egui::DroppedFileHandle>,
    /// Read by the `beforeunload` listener ([`guard_unload`]).
    unsaved: Arc<AtomicBool>,
    served: Served,
    served_dirty: Arc<AtomicBool>,
    database: Option<web_sys::IdbDatabase>,
    presets: crate::preset_bridge::Bridge,
    actions_revision: u64,
    prefs_revision: Option<u64>,
    find_bindings: Rc<Cell<FindBindings>>,
    /// The interface language whose served script font was last asked for.
    ui_language: &'static str,
    /// Optional `?perf` overlay showing live FPS, UI/composite ms, GPU backend & fallback status.
    show_perf_hud: bool,
    last_frame_ms: f64,
    smoothed_fps: f64,
    viewport_lock: crate::viewport_lock::ViewportLock,
    gesture_queue: Rc<Cell<Option<TouchShortcut>>>,
    autosave_state: Rc<std::cell::RefCell<AutosaveState>>,
    autosave_schedule: crate::indexed_autosave::AutosaveSchedule,
    autosave_flush_requested: Rc<Cell<bool>>,
    autosave_had_unsaved: bool,
}

impl WebShell {
    fn save_presets(&mut self, ctx: &egui::Context) {
        let session = &self.app.session;
        if self.actions_revision != session.actions().list.revision() {
            // The engine can reject an oversized definition before calling the backend.
            // Never stage that edit's keys with the last successfully queued definitions.
            self.presets.verify_action_definitions(session.actions());
            self.actions_revision = session.actions().list.revision();
        }
        let prefs_revision = session.prefs.rev();
        let find_bindings = if self.prefs_revision != Some(prefs_revision) {
            self.presets.stage_action_keys(crate::preset_bridge::ActionKeys::from_preferences(session.prefs()));
            self.prefs_revision = Some(prefs_revision);
            active_find_bindings(&self.app)
        } else {
            // A dialog can change command availability without editing preferences.
            self.find_bindings.get().with_current_availability(&self.app)
        };
        self.find_bindings.set(find_bindings);
        if let Some(db) = self.database.clone()
            && let Some(batch) = self.presets.begin()
        {
            let presets = self.presets.clone();
            let wake = ctx.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let result = crate::indexed_presets::write(&db, &batch).await;
                if let Err(e) = &result {
                    log::error!("Could not save browser presets: {}", e.message());
                }
                presets.finish(batch, result);
                wake.request_repaint();
            });
        }
        self.unsaved.store(self.app.has_unsaved_work() || self.presets.unsaved(), Ordering::Relaxed);
    }

    /// Persist active dirty document snapshot to IndexedDB while idle or on backgrounding.
    fn step_autosave(&mut self, ctx: &egui::Context) {
        let (db, finished) = {
            let mut s = self.autosave_state.borrow_mut();
            (s.db.clone(), s.save_finished.take())
        };
        if let Some(ok) = finished {
            self.autosave_schedule.finish(ok);
        }
        let Some(db) = db else { return };
        let has_unsaved = self.app.has_unsaved_work();
        if !has_unsaved {
            if self.autosave_had_unsaved {
                self.autosave_had_unsaved = false;
                self.autosave_schedule.reset();
                wasm_bindgen_futures::spawn_local(async move {
                    let _ = crate::indexed_autosave::clear_snapshot(&db).await;
                });
            }
            return;
        }
        self.autosave_had_unsaved = true;
        let force_now = self.autosave_flush_requested.replace(false);
        // Never stall an active brush stroke unless the tab is being hidden right now.
        if !force_now && ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        let key = self.app.session.active().map(|st| (st.doc.id.0, st.revision));
        let now_ms = photocraft_ui_egui::gpu_canvas::now_ms();
        if !self.autosave_schedule.poll(key, true, now_ms, force_now) {
            return;
        }
        let Some(key) = key else { return };
        // Respect iPad 6 GB RAM headroom before serializing a `.pcraft` snapshot.
        if photocraft_raster::headroom::ensure(64 << 20).is_err() {
            return;
        }
        let Some(st) = self.app.session.active() else { return };
        let filename = crate::indexed_autosave::recovery_filename(&st.doc.name);
        let bytes = match photocraft_io::export(&st.doc, &filename, &photocraft_io::ExportOptions::default()) {
            Ok(out) if out.bytes.len() <= crate::indexed_autosave::MAX_SNAPSHOT_BYTES => out.bytes,
            Ok(_) => {
                self.autosave_schedule.begin(key, now_ms);
                self.autosave_schedule.finish(true);
                return;
            }
            Err(e) => {
                log::warn!("photocraft-web: autosave export skipped: {e}");
                return;
            }
        };
        self.autosave_schedule.begin(key, now_ms);
        let state = self.autosave_state.clone();
        let wake = ctx.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let ok = crate::indexed_autosave::save_snapshot(&db, &filename, &bytes).await.is_ok();
            state.borrow_mut().save_finished = Some(ok);
            wake.request_repaint();
        });
    }

    fn draw_recovery_banner(&mut self, ui: &mut egui::Ui) {
        let (summary, recovering, db) = {
            let s = self.autosave_state.borrow();
            (s.recovery.clone(), s.recovering, s.db.clone())
        };
        let Some(summary) = summary else { return };
        egui::Panel::top("photocraft_autosave_recovery").show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let mb = summary.bytes_len as f64 / (1024.0 * 1024.0);
                ui.label(format!("Tìm thấy bản tự lưu trước đó: {} ({mb:.1} MB)", summary.name));
                if !recovering && ui.button("Khôi phục").clicked() {
                    if let Some(db) = db.clone() {
                        self.autosave_state.borrow_mut().recovering = true;
                        let inbox = self.inbox.clone();
                        let state = self.autosave_state.clone();
                        let wake = ui.ctx().clone();
                        wasm_bindgen_futures::spawn_local(async move {
                            match crate::indexed_autosave::load_bytes(&db).await {
                                Ok((name, bytes)) => {
                                    inbox.lock().unwrap_or_else(PoisonError::into_inner).push((name, bytes));
                                    let _ = crate::indexed_autosave::clear_snapshot(&db).await;
                                }
                                Err(e) => log::warn!("photocraft-web: failed to load recovery snapshot: {e}"),
                            }
                            let mut s = state.borrow_mut();
                            s.recovery = None;
                            s.recovering = false;
                            wake.request_repaint();
                        });
                    }
                }
                if ui.button("Bỏ qua").clicked() {
                    self.autosave_state.borrow_mut().recovery = None;
                    if let Some(db) = db {
                        wasm_bindgen_futures::spawn_local(async move {
                            let _ = crate::indexed_autosave::clear_snapshot(&db).await;
                        });
                    }
                }
            });
        });
    }

    /// Fetches the served families asked for (picked in a font menu, or needed by a layout) and
    /// installs the files that arrived. Fast-paths without locking when nothing was requested or arrived.
    fn serve_fonts(&mut self, ctx: &egui::Context) {
        // The interface language's script font draws its labels (Arabic, Japanese…).
        let ui_language = photocraft_ui_egui::i18n::current().code();
        if ui_language != self.ui_language {
            self.ui_language = ui_language;
            served_fonts::request_for_languages([ui_language]);
        }
        let requested = served_fonts::take_requests();
        if requested.is_empty() && !self.served_dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        let (fetch, arrived) = {
            let mut s = self.served.lock().unwrap_or_else(PoisonError::into_inner);
            let mut fetch = Vec::new();
            for family in requested {
                if let Some(files) = s.files.get(&family).cloned()
                    && s.fetched.insert(family.clone())
                {
                    fetch.extend(files.into_iter().map(|(file, integrity)| (family.clone(), file, integrity)));
                }
            }
            (fetch, std::mem::take(&mut s.arrived))
        };
        for (family, file, integrity) in fetch {
            let served = self.served.clone();
            let served_dirty = self.served_dirty.clone();
            let ctx = ctx.clone();
            wasm_bindgen_futures::spawn_local(async move {
                match fetch_bytes(&file, integrity.as_deref()).await {
                    Ok(bytes) => {
                        served.lock().unwrap_or_else(PoisonError::into_inner).arrived.push((family, bytes));
                        served_dirty.store(true, Ordering::Release);
                        ctx.request_repaint();
                    }
                    Err(e) => log::error!("couldn't fetch served font {file}: {e}"),
                }
            });
        }
        if !arrived.is_empty() {
            served_fonts::install(&mut self.app, ctx, arrived);
        }
    }

    fn show_perf_overlay(&mut self, ctx: &egui::Context) {
        let now = photocraft_ui_egui::gpu_canvas::now_ms();
        if self.last_frame_ms > 0.0 {
            let dt = (now - self.last_frame_ms).clamp(1.0, 2000.0);
            let inst_fps = 1000.0 / dt;
            self.smoothed_fps = if self.smoothed_fps <= 0.0 { inst_fps } else { self.smoothed_fps * 0.85 + inst_fps * 0.15 };
        }
        self.last_frame_ms = now;
        if !self.show_perf_hud {
            return;
        }
        let perf = &self.app.perf;
        let backend = if perf.gpu_info.backend.is_empty() { "cpu" } else { perf.gpu_info.backend.as_str() };
        let path = if perf.gpu { "GPU" } else { "CPU" };
        let dpr = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio());
        let text = if let Some(fb) = perf.gpu_fallback.as_deref().filter(|s| !s.is_empty()) {
            format!("{:.0} FPS · UI {:.1}ms · Comp {:.1}ms · {}[{}] · {dpr:.2}x · fb:{fb}", self.smoothed_fps, perf.ui_ms, perf.composite_ms, path, backend)
        } else {
            format!("{:.0} FPS · UI {:.1}ms · Comp {:.1}ms · {}[{}] · {dpr:.2}x", self.smoothed_fps, perf.ui_ms, perf.composite_ms, path, backend)
        };
        egui::Area::new(egui::Id::unique("photocraft_web_perf_hud"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-8.0, -28.0))
            .interactable(false)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgba_unmultiplied(16, 18, 22, 210))
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(text).monospace().size(11.0).color(egui::Color32::from_rgb(135, 225, 160)),
                            )
                            .extend(),
                        );
                    });
            });
    }
}

impl eframe::App for WebShell {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.pasted.borrow_mut().begin_frame(raw_input.events.iter().filter(|e| matches!(e, egui::Event::Paste(_))).count());
        if self.viewport_lock.blocks_zoom() {
            raw_input.events.retain(|ev| match ev {
                egui::Event::Zoom(_) => false,
                egui::Event::MouseWheel { modifiers, .. } if modifiers.ctrl || modifiers.command || modifiers.mac_cmd => false,
                _ => true,
            });
        }
        if let Some(shortcut) = self.gesture_queue.take() {
            let mods = egui::Modifiers {
                command: true,
                mac_cmd: is_ipad_like(),
                ctrl: !is_ipad_like(),
                shift: shortcut == TouchShortcut::Redo,
                alt: false,
            };
            raw_input.events.push(egui::Event::Key {
                key: egui::Key::Z,
                physical_key: Some(egui::Key::Z),
                pressed: true,
                repeat: false,
                modifiers: mods,
            });
        }
        // A tap reaches eframe as Pointer Events and Touch Events: keep one press per tap, or the
        // twin press closes the menu the first one opened (#2095).
        photocraft_ui_egui::touch_twins::drop_twins(ctx, raw_input);
        // The shell opens or places the frame's dropped files itself (`logic`). The framework reads them when the pass
        // begins, so they leave the input before it does. Files dropped on the tab strip stay: only the strip knows the
        // slot between two tabs they open in, and as the one target that takes them, it opens them once.
        if !raw_input.dropped_files.is_empty() && !self.app.dropped_on_tab_strip(ctx) {
            self.dropped.append(&mut raw_input.dropped_files);
        }
        // The clipboard key mapping (`Event::PasteImage`), legacy pinch, pen-hold and titlebar
        // normalization live in the app hook and must run here too.
        eframe::App::raw_input_hook(&mut self.app, ctx, raw_input);
    }

    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let dropped = std::mem::take(&mut self.dropped);
        if !dropped.is_empty() {
            let names: Vec<String> =
                dropped.iter().map(|f| f.path().file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "dropped".into())).collect();
            // Decided now, where the drop landed: on the document's canvas the files are placed
            // as layers (as on the desktop), elsewhere opened.
            let places = self.app.dropped_on_canvas(ctx, &names);
            let target_doc = self.app.session.active().map(|st| st.doc.id);
            let mut files: Vec<_> = dropped.into_iter().zip(names).zip(places).map(|((f, name), place)| (f, name, place, target_doc)).collect();
            // Files to open go in name order (`page_2` before `page_10`), as on the desktop, not
            // the order the browser lists them in (#12806); placed ones stay in drop order.
            if files.iter().all(|(_, _, place, _)| !place) {
                files.sort_by(|a, b| photocraft_ui_egui::file_open::natural_cmp(&a.1, &b.1));
            }
            let (inbox, place_inbox) = (self.inbox.clone(), self.place_inbox.clone());
            let ctx = ctx.clone();
            // One after another, so they open or place in this order.
            wasm_bindgen_futures::spawn_local(async move {
                for (f, name, place, target_doc) in files {
                    match f.bytes_async().await {
                        Ok(bytes) => {
                            if place {
                                if let Some(doc) = target_doc {
                                    let mut queued = place_inbox.lock().unwrap_or_else(PoisonError::into_inner);
                                    let held = queued.iter().fold(0usize, |sum, (_, _, b)| sum.saturating_add(b.len()));
                                    // Reads that finish before the next frame drains the inbox are
                                    // bounded like the app's own drop queue.
                                    if photocraft_ui_egui::file_open::place_inbox_takes(queued.len(), held, bytes.len()) {
                                        queued.push((doc, name, bytes));
                                    } else {
                                        log::warn!("dropped file {name} wasn't placed: too many dropped files are waiting");
                                    }
                                }
                            } else {
                                inbox.lock().unwrap_or_else(PoisonError::into_inner).push((name, bytes));
                            }
                            ctx.request_repaint();
                        }
                        Err(e) => log::error!("couldn't read dropped file {name}: {e}"),
                    }
                }
            });
        }
        self.serve_fonts(ctx);
        self.app.logic_frame(ctx, frame);
        self.save_presets(ctx);
        self.step_autosave(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.draw_recovery_banner(ui);
        // Only while a change is unsaved. Storage the browser denies from the start (a
        // sandboxed iframe, blocked site data) loses nothing until the first change, and that
        // change brings the banner with the reason.
        if self.presets.unsaved()
            && let Some(warning) = self.presets.error()
        {
            egui::Panel::top("browser_preset_storage").show(ui, |ui| {
                let tokens = self.app.ui.theme.tokens();
                // Put retry first so floating brush windows cannot cover the control.
                ui.horizontal_wrapped(|ui| {
                    if self.database.is_some() && ui.button(i18n::t("Retry saving presets")).clicked() {
                        self.presets.retry();
                        ui.ctx().request_repaint();
                    }
                    match &warning {
                        SaveWarning::Actions(error, _) => {
                            ui.colored_label(tokens.warning, i18n::t("Actions"));
                            ui.colored_label(tokens.warning, error.as_str());
                        }
                        SaveWarning::Presets(error) => {
                            ui.colored_label(tokens.warning, i18n::fmt(i18n::t("Brush preset changes are not saved: {error}"), &[("error", error)]));
                        }
                    }
                });
                match warning {
                    SaveWarning::Actions(_, Some(ActionRecovery::Reopen)) => {
                        ui.label(i18n::t("Export a copy of any unsaved Actions before reopening this page. Reopening can discard unsaved changes."));
                    }
                    SaveWarning::Actions(_, Some(ActionRecovery::Preserve)) => {
                        ui.label(i18n::t("Keep this tab open and export a copy of any available Actions."));
                    }
                    SaveWarning::Actions(_, None) => {}
                    SaveWarning::Presets(_) => {
                        ui.label(if self.database.is_some() {
                            i18n::t("Keep this tab open to retain your brushes.")
                        } else {
                            i18n::t("Browser storage is unavailable; brushes are session-only. Keep this tab open to retain them.")
                        });
                    }
                }
            });
        }
        if let Some(idx) = self.app.session.active_index()
            && let Some(view) = self.app.ui.views.get_mut(idx)
        {
            self.viewport_lock.enforce(view);
        }
        self.app.ui_frame(ui, frame);
        let current_view = self.app.session.active_index().and_then(|idx| {
            let view = self.app.ui.views.get_mut(idx)?;
            self.viewport_lock.enforce(view);
            Some((view.rotation, view.zoom, view.center))
        });
        self.viewport_lock.ui(ui.ctx(), current_view);
        self.show_perf_overlay(ui.ctx());
    }
}

fn services(inbox: Inbox, place_inbox: PlaceInbox, cursor_pos: photocraft_ui_egui::CursorPosFn) -> Services {
    Services {
        import: Some(Box::new(|name: &str, bytes: &[u8], opts: &photocraft_io::ImportOptions| {
            photocraft_io::import_with_options(name, bytes, opts).map(|r| (r.document, r.warnings)).map_err(|e| e.to_string())
        })),
        export: Some(Box::new(|doc: &Document, path: &str, settings: &photocraft_ui_egui::ExportSettings| {
            photocraft_io::export(doc, path, &settings.io_options()).map(|r| (r.bytes, r.warnings)).map_err(|e| e.to_string())
        })),
        file_dialog: Some(Box::new(|request, _parent, reply| match request {
            // The browser's file picker hands over the files' contents, not paths. File › Open
            // asks for several files (`multiple`), each opened in its own tab.
            FileDialogRequest::Open { multiple, extensions, .. } => wasm_bindgen_futures::spawn_local(async move {
                let dialog = if let Some(exts) = extensions {
                    rfd::AsyncFileDialog::new().add_filter("Supported Files", &exts)
                } else {
                    rfd::AsyncFileDialog::new().add_filter("All Formats", OPEN_EXTS).add_filter("SVG", SVG_EXTS)
                };
                let answer = if multiple {
                    match dialog.pick_files().await {
                        Some(picked) if !picked.is_empty() => {
                            let mut files = Vec::with_capacity(picked.len());
                            for file in picked {
                                files.push((file.file_name(), file.read().await));
                            }
                            Some(FileDialogAnswer::ContentsMany(files))
                        }
                        _ => None,
                    }
                } else {
                    match dialog.pick_file().await {
                        Some(file) => Some(FileDialogAnswer::Contents(file.file_name(), file.read().await)),
                        None => None,
                    }
                };
                reply.send(answer);
            }),
            // Browser folder handles cannot be represented as filesystem paths for engine commands.
            FileDialogRequest::Folder { .. } => reply.send(None),
            // No save dialog on the web: the suggested name becomes the download name.
            FileDialogRequest::Save { suggested } => {
                let name = std::path::Path::new(&suggested).file_name().map_or_else(|| suggested.clone(), |n| n.to_string_lossy().to_string());
                reply.send(Some(FileDialogAnswer::SaveTo(name)));
            }
        })),
        write: Some(Box::new(|path: &str, bytes: &[u8]| download(path, bytes))),
        // A download may be cancelled and never reports back: it doesn't save the document.
        write_unconfirmed: true,
        inbox: Some(inbox),
        place_inbox: Some(place_inbox),
        cursor_pos: Some(cursor_pos),
        save_prefs: Some(Box::new(save_local_preferences)),
        load_gpu_memo: None,
        save_gpu_memo: None,
        shader_compiler: None,
        ..Default::default()
    }
}

const PREFS_KEY: &str = "photocraft.preferences";

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

fn stored_preferences() -> Option<String> {
    local_storage()?.get_item(PREFS_KEY).ok().flatten()
}

fn load_initial_preferences(presets: &crate::preset_bridge::Bridge, legacy_definitions_loaded: bool) -> Option<String> {
    use crate::preset_bridge::ActionKeys;
    use serde_json::{Value, json};

    let stored = stored_preferences();
    let mut prefs: Value = stored.as_deref().and_then(|text| serde_json::from_str(text).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}));
    if let Some(keys) = presets.committed_action_keys().or_else(|| (!legacy_definitions_loaded).then(ActionKeys::default)) {
        // An authoritative empty map also replaces old rows. When storage could not be read,
        // the old localStorage rows cannot be matched with a known definition generation.
        for section in ["shortcuts", "alternateShortcuts"] {
            if !prefs.get(section).is_some_and(Value::is_object) {
                prefs[section] = json!({});
            }
        }
        if let Err(e) = keys.overlay(&mut prefs) {
            log::warn!("could not apply action keys to stored preferences: {e}");
            return None;
        }
        Some(prefs.to_string())
    } else {
        presets.load_action_keys(0, ActionKeys::from_legacy(&prefs));
        stored
    }
}

fn save_local_preferences(text: &str) -> Result<(), String> {
    let storage = local_storage().ok_or("no localStorage")?;
    let stored = storage.get_item(PREFS_KEY).map_err(|e| format!("{e:?}"))?;
    let legacy = stored.as_deref().and_then(|text| serde_json::from_str(text).ok()).unwrap_or(serde_json::Value::Null);
    let mut ordinary = serde_json::from_str(text).map_err(|e| e.to_string())?;
    // A crash before the first v2 write still needs the original legacy keys. New Action
    // bindings, including removals, belong to the same IndexedDB record as their definitions.
    crate::preset_bridge::replace_action_keys(&mut ordinary, &legacy)?;
    storage.set_item(PREFS_KEY, &ordinary.to_string()).map_err(|e| format!("{e:?}"))
}

fn anchor_download(name: &str, mime: &str, bytes: &[u8]) -> Result<(), String> {
    let js = |e: wasm_bindgen::JsValue| format!("{e:?}");
    let window = web_sys::window().ok_or("no window")?;
    let document = window.document().ok_or("no document")?;
    let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(bytes));
    let opts = web_sys::BlobPropertyBag::new();
    opts.set_type(mime);
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &opts).map_err(js)?;
    let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(js)?;
    let a: web_sys::HtmlAnchorElement = document.create_element("a").map_err(js)?.dyn_into().map_err(|_| "not an anchor")?;
    a.set_href(&url);
    a.set_download(name);
    a.style().set_property("display", "none").map_err(js)?;
    let body = document.body().ok_or("no body")?;
    body.append_child(&a).map_err(js)?;
    a.click();
    a.remove();
    // Revoke after the click has been dispatched; the download keeps its own reference.
    let revoke = wasm_bindgen::closure::Closure::once_into_js(move || {
        web_sys::Url::revoke_object_url(&url).ok();
    });
    window.set_timeout_with_callback_and_timeout_and_arguments_0(revoke.unchecked_ref(), 10_000).map_err(js)?;
    Ok(())
}

/// On iPadOS Safari, try `navigator.share({ files })` so exported images/documents can save
/// directly to Apple Photos, Files, or AirDrop; falls back to `<a download>` on non-cancel failure.
fn try_ipad_share(name: &str, mime: &str, bytes: &[u8]) -> bool {
    if !is_ipad_like() {
        return false;
    }
    let Some(w) = web_sys::window() else { return false };
    let nav = w.navigator();
    let Ok(share_fn) = js_sys::Reflect::get(&nav, &"share".into()).and_then(|v| v.dyn_into::<js_sys::Function>()) else {
        return false;
    };
    let Ok(can_share_fn) = js_sys::Reflect::get(&nav, &"canShare".into()).and_then(|v| v.dyn_into::<js_sys::Function>()) else {
        return false;
    };
    let Ok(file_ctor) = js_sys::Reflect::get(&w, &"File".into()).and_then(|v| v.dyn_into::<js_sys::Function>()) else {
        return false;
    };
    let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(bytes));
    let bag = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&bag, &"type".into(), &mime.into());
    let ctor_args = js_sys::Array::of3(&parts, &name.into(), &bag);
    let Ok(file) = js_sys::Reflect::construct(&file_ctor, &ctor_args) else {
        return false;
    };
    let files = js_sys::Array::of1(&file);
    let payload = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&payload, &"files".into(), &files);
    let _ = js_sys::Reflect::set(&payload, &"title".into(), &name.into());
    if !can_share_fn.call1(&nav, &payload).ok().and_then(|v| v.as_bool()).unwrap_or(false) {
        return false;
    }
    let Ok(promise) = share_fn.call1(&nav, &payload).and_then(|v| v.dyn_into::<js_sys::Promise>()) else {
        return false;
    };
    let fallback_name = name.to_string();
    let fallback_mime = mime.to_string();
    let fallback_bytes = bytes.to_vec();
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(err) = wasm_bindgen_futures::JsFuture::from(promise).await {
            let err_name = js_sys::Reflect::get(&err, &"name".into()).ok().and_then(|v| v.as_string()).unwrap_or_default();
            if err_name != "AbortError" {
                let _ = anchor_download(&fallback_name, &fallback_mime, &fallback_bytes);
            }
        }
    });
    true
}

/// Trigger a browser download (or native iPadOS Share Sheet) of `bytes` named after `path`.
fn download(path: &str, bytes: &[u8]) -> Result<(), String> {
    let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "photocraft".into());
    let mime = mime_for(&name);
    if !try_ipad_share(&name, mime, bytes) {
        anchor_download(&name, mime, bytes)?;
    }
    Ok(())
}

fn mime_for(name: &str) -> &'static str {
    match name.rsplit('.').next().map(str::to_ascii_lowercase).as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("tif" | "tiff") => "image/tiff",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("psd" | "psb") => "image/vnd.adobe.photoshop",
        Some("ora") => "image/openraster",
        Some("kra" | "krz") => "application/x-krita",
        _ => "application/octet-stream",
    }
}
