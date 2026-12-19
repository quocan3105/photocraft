//! Canvas key combinations also reserved by the browser.

use egui::{Event, Key, KeyboardShortcut, Modifiers};
use photocraft_ui_egui::PhotocraftApp;
use photocraft_ui_egui::shortcuts::{self, SEARCH_COMMAND};

#[derive(Clone, Copy, Default)]
pub(crate) struct FindBindings {
    ctrl: bool,
    meta: bool,
    allowed: bool,
}

impl FindBindings {
    pub(crate) fn with_current_availability(self, app: &PhotocraftApp) -> Self {
        Self { allowed: (self.ctrl || self.meta) && shortcuts::search_allowed(app), ..self }
    }

    pub(crate) fn matches(self, resolved: &Event, key: &str, code: &str, mods: Modifiers, composing: bool) -> bool {
        // Raw browser eligibility and eframe's resolved shortcut must agree.
        let is_f = key.eq_ignore_ascii_case("f") || (code == "KeyF" && !is_ascii_letter(key));
        self.allowed
            && matches!(resolved, Event::Key { key: Key::F, pressed: true, .. })
            && !composing
            && !mods.alt
            && !mods.shift
            && is_f
            && ((mods.ctrl && !mods.mac_cmd && self.ctrl) || (mods.mac_cmd && !mods.ctrl && self.meta))
    }
}

fn is_ascii_letter(key: &str) -> bool {
    matches!(key.as_bytes(), [b] if b.is_ascii_alphabetic())
}

/// Returns `true` for Cmd/Ctrl chords on the canvas that PhotoCraft uses and Safari would
/// otherwise intercept (for example `Cmd+Z` Undo Close Tab, `Cmd+=`/`Cmd+-` page zoom, `Cmd+S`
/// Save Page, `Cmd+O` Open File). Leaves typing, IME composition, AltGr, clipboard (`C`/`V`/`X`),
/// reload (`R`) and dynamic `Cmd+F` (handled by `listen_for_search`) with the browser.
pub(crate) fn should_prevent_browser_chord(key: &str, code: &str, mods: Modifiers, alt_graph: bool, composing: bool) -> bool {
    if composing || alt_graph || !(mods.ctrl || mods.mac_cmd) {
        return false;
    }
    let key_lower = key.to_ascii_lowercase();
    if matches!(key_lower.as_str(), "c" | "v" | "x" | "r" | "f") || matches!(code, "KeyC" | "KeyV" | "KeyX" | "KeyR" | "KeyF") {
        return false;
    }
    matches!(
        key_lower.as_str(),
        "z" | "=" | "+" | "-" | "_" | "0" | "1" | "s" | "o" | "p" | "g" | "d" | "j" | "e" | "l" | "m" | "u" | "b" | "i" | "k" | "h" | "[" | "]" | "'" | ";"
    ) || matches!(
        code,
        "KeyZ"
            | "Equal"
            | "Minus"
            | "Digit0"
            | "Digit1"
            | "KeyS"
            | "KeyO"
            | "KeyP"
            | "KeyG"
            | "KeyD"
            | "KeyJ"
            | "KeyE"
            | "KeyL"
            | "KeyM"
            | "KeyU"
            | "KeyB"
            | "KeyI"
            | "KeyK"
            | "KeyH"
            | "BracketLeft"
            | "BracketRight"
            | "Quote"
            | "Semicolon"
    )
}

/// Additional chords (`Ctrl+T` Free Transform, `Ctrl+W` Close Document, `Ctrl+N` New Document,
/// `Ctrl+R` Rulers) intercepted only while in fullscreen (where Android Chrome Keyboard Lock can
/// hand them to the app instead of the browser).
pub(crate) fn should_prevent_fullscreen_chord(key: &str, code: &str, mods: Modifiers, alt_graph: bool, composing: bool) -> bool {
    if composing || alt_graph || !(mods.ctrl || mods.mac_cmd) {
        return false;
    }
    let key_lower = key.to_ascii_lowercase();
    matches!(key_lower.as_str(), "t" | "w" | "n" | "r") || matches!(code, "KeyT" | "KeyW" | "KeyN" | "KeyR")
}

pub(crate) fn active_find_bindings(app: &PhotocraftApp) -> FindBindings {
    let primary = shortcuts::chord(app, SEARCH_COMMAND).map(|chord| chord.to_egui_shortcut());
    let alternates = shortcuts::effective_alternates(app, SEARCH_COMMAND);
    search_find_bindings(primary.into_iter().chain(alternates.iter().filter_map(|key| shortcuts::parse(key)))).with_current_availability(app)
}

fn search_find_bindings(shortcuts: impl IntoIterator<Item = KeyboardShortcut>) -> FindBindings {
    // Match the modifiers eframe reports for each of the browser's two Find chords.
    let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
    let meta = Modifiers::MAC_CMD | Modifiers::COMMAND;
    let mut bindings = FindBindings { allowed: true, ..FindBindings::default() };
    for shortcut in shortcuts {
        if shortcut.logical_key == Key::F {
            bindings.ctrl |= ctrl.matches_exact(shortcut.modifiers);
            bindings.meta |= meta.matches_exact(shortcut.modifiers);
        }
    }
    bindings
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved_key(key: Key, pressed: bool) -> Event {
        Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::CTRL | Modifiers::COMMAND }
    }

    #[test]
    fn browser_find_is_cancelled_for_the_canvas_search_chord() {
        let search = search_find_bindings([KeyboardShortcut::new(Modifiers::COMMAND, Key::F)]);
        let resolved = resolved_key(Key::F, true);
        assert!(search.matches(&resolved, "f", "KeyF", Modifiers::CTRL, false));
        assert!(search.matches(&resolved, "F", "KeyF", Modifiers::MAC_CMD, false));
        assert!(!search.matches(&resolved, "f", "KeyF", Modifiers::NONE, false));
        assert!(!search.matches(&resolved, "f", "KeyF", Modifiers::CTRL | Modifiers::MAC_CMD, false));
        assert!(!search.matches(&resolved, "f", "KeyF", Modifiers::CTRL | Modifiers::SHIFT, false));
        assert!(!search.matches(&resolved, "f", "KeyF", Modifiers::CTRL | Modifiers::ALT, false));
        assert!(!search.matches(&resolved, "f", "KeyF", Modifiers::CTRL, true));
        assert!(!search.matches(&resolved, "g", "KeyG", Modifiers::CTRL, false));
        assert!(search.matches(&resolved, "а", "KeyF", Modifiers::CTRL, false), "non-Latin layouts resolve the key from its physical code");
        assert!(!search.matches(&resolved, "u", "KeyF", Modifiers::CTRL, false), "a Latin letter on the physical key wins");
        assert!(!search.matches(&resolved, "а", "KeyG", Modifiers::CTRL, false));
    }

    #[test]
    fn browser_find_requires_the_resolved_press_for_the_same_chord() {
        let search = search_find_bindings([KeyboardShortcut::new(Modifiers::COMMAND, Key::F)]);
        let ctrl = Modifiers::CTRL;
        let resolved_f = resolved_key(Key::F, true);

        assert!(search.matches(&resolved_f, "f", "KeyY", ctrl, false), "Dvorak F works after the layout updates");
        assert!(!search.matches(&resolved_key(Key::Y, true), "f", "KeyY", ctrl, false), "a stale layout resolves the chord to Y");
        assert!(!search.matches(&resolved_f, "y", "KeyF", ctrl, false), "a stale F resolution cannot claim another browser chord");
        assert!(!search.matches(&resolved_key(Key::F, false), "f", "KeyY", ctrl, false));
        assert!(!search.matches(&Event::Text("f".into()), "f", "KeyY", ctrl, false));
    }

    #[test]
    fn search_uses_the_configured_primary_and_alternate_shortcuts() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), photocraft_ui_egui::Services::default());
        let resolved = resolved_key(Key::F, true);
        let ctrl_f = |app: &PhotocraftApp| active_find_bindings(app).matches(&resolved, "f", "KeyF", Modifiers::CTRL, false);

        assert!(ctrl_f(&app));
        app.session.prefs.edit(|prefs| {
            prefs.shortcuts.insert(SEARCH_COMMAND.into(), "Cmd+Alt+Shift+F".into());
        });
        assert!(!ctrl_f(&app), "rebinding Search keeps browser Find available");
        app.session.prefs.edit(|prefs| {
            prefs.shortcuts.insert(SEARCH_COMMAND.into(), String::new());
        });
        assert!(!ctrl_f(&app), "unbinding Search keeps browser Find available");
        app.session.prefs.edit(|prefs| {
            prefs.alternate_shortcuts.insert(SEARCH_COMMAND.into(), vec!["Cmd+F".into()]);
        });
        assert!(ctrl_f(&app), "an alternate Search shortcut can own the canvas chord");
    }

    #[test]
    fn browser_find_stays_available_while_about_blocks_canvas_search() -> Result<(), String> {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), photocraft_ui_egui::Services::default());
        let ctx = app.ctx().clone();
        app.session.prefs.edit(|prefs| {
            prefs.shortcuts.insert(SEARCH_COMMAND.into(), "Cmd+Alt+Shift+F".into());
            prefs.alternate_shortcuts.insert(SEARCH_COMMAND.into(), vec!["Cmd+F".into()]);
        });
        let prefs_revision = app.session.prefs.rev();
        let bindings = active_find_bindings(&app);
        let resolved = resolved_key(Key::F, true);
        let canvas_owns_find = |bindings: FindBindings| bindings.matches(&resolved, "f", "KeyF", Modifiers::CTRL, false);
        assert!(canvas_owns_find(bindings));

        photocraft_ui_egui::menus::invoke(&mut app, &ctx, "help.about", serde_json::json!({}))?;
        let about = app.top_dialog().ok_or("About dialog did not open")?;
        let blocked = bindings.with_current_availability(&app);
        assert!(!canvas_owns_find(blocked));
        assert!(!canvas_owns_find(blocked.with_current_availability(&app)));

        photocraft_ui_egui::dialogs::cancel(&mut app, &ctx, about)?;
        assert!(canvas_owns_find(blocked.with_current_availability(&app)));
        assert_eq!(app.session.prefs.rev(), prefs_revision, "the same binding is blocked only while About is open");
        Ok(())
    }

    #[test]
    fn magic_keyboard_chords_are_kept_from_safari_without_blocking_clipboard_or_typing() {
        let cmd = Modifiers::MAC_CMD | Modifiers::COMMAND;
        for (key, code, mods) in [
            ("z", "KeyZ", cmd),
            ("Z", "KeyZ", cmd | Modifiers::SHIFT),
            ("=", "Equal", cmd),
            ("-", "Minus", cmd),
            ("0", "Digit0", cmd),
            ("s", "KeyS", cmd),
            ("o", "KeyO", cmd),
            ("d", "KeyD", cmd),
            ("j", "KeyJ", cmd),
            ("g", "KeyG", cmd),
            ("[", "BracketLeft", cmd),
            ("]", "BracketRight", cmd),
        ] {
            assert!(should_prevent_browser_chord(key, code, mods, false, false), "{key} ({code})");
        }
        for (key, code, mods, alt_graph, composing) in [
            ("z", "KeyZ", Modifiers::NONE, false, false),
            ("c", "KeyC", cmd, false, false),
            ("v", "KeyV", cmd, false, false),
            ("x", "KeyX", cmd, false, false),
            ("r", "KeyR", cmd, false, false),
            ("f", "KeyF", cmd, false, false),
            ("z", "KeyZ", cmd | Modifiers::ALT, true, false),
            ("z", "KeyZ", cmd, false, true),
        ] {
            assert!(!should_prevent_browser_chord(key, code, mods, alt_graph, composing), "{key} ({code})");
        }
    }
}
