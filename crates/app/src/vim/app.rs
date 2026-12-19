//! Vim mode's place in the app: the setting and the keystrokes.

/// Whether vim keys are on, for every editor. Saved in settings.toml.
pub struct Enabled(pub bool);

impl gpui_kit::Global for Enabled {}

pub fn init(cx: &mut gpui_kit::App) {
    cx.set_global(Enabled(yadbc_core::settings::load(&yadbc_core::settings::default_path()).vim));
}

pub fn enabled(cx: &gpui_kit::App) -> bool {
    cx.global::<Enabled>().0
}

pub fn toggle(cx: &mut gpui_kit::App) {
    let on = !enabled(cx);
    set(on, cx);
    let path = yadbc_core::settings::default_path();
    let settings = yadbc_core::settings::Settings { vim: on, ..yadbc_core::settings::load(&path) };
    if let Err(e) = yadbc_core::settings::save(&path, &settings) {
        crate::report(format!("couldn't save the vim setting: {e}"));
    }
}

/// Applies the current Vim preference to all editors.
pub fn set(on: bool, cx: &mut gpui_kit::App) {
    cx.set_global(Enabled(on));
    cx.refresh_windows();
}

/// A keystroke as [`Vim::key`] takes it: the typed character, or the key's name.
pub fn token(k: &gpui_kit::Keystroke) -> String {
    let m = &k.modifiers;
    if m.alt || m.platform || m.function {
        return "mod".into();
    }
    if m.control {
        return format!("ctrl-{}", k.key);
    }
    match k.key.as_str() {
        "enter" | "backspace" | "tab" | "escape" | "left" | "right" | "up" | "down" | "home" | "end" | "delete" | "pageup" | "pagedown" => k.key.clone(),
        _ => k.key_char.clone().unwrap_or_else(|| k.key.clone()),
    }
}
