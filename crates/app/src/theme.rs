//! Themes: the bundled ones, the user's own folder (reloaded on change), and the picker.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, Theme, ThemeRegistry};
use gpui_kit::*;
use yadbc_core::settings::{self, Settings};

const BUNDLED: &[&str] = &[
    include_str!("../themes/adventure.json"),
    include_str!("../themes/alduin.json"),
    include_str!("../themes/asciinema.json"),
    include_str!("../themes/aurora.json"),
    include_str!("../themes/ayu.json"),
    include_str!("../themes/catppuccin.json"),
    include_str!("../themes/everforest.json"),
    include_str!("../themes/fahrenheit.json"),
    include_str!("../themes/flexoki.json"),
    include_str!("../themes/gruvbox.json"),
    include_str!("../themes/harper.json"),
    include_str!("../themes/hybrid.json"),
    include_str!("../themes/jellybeans.json"),
    include_str!("../themes/kibble.json"),
    include_str!("../themes/macos-classic.json"),
    include_str!("../themes/mellifluous.json"),
    include_str!("../themes/nord.json"),
    include_str!("../themes/molokai.json"),
    include_str!("../themes/solarized.json"),
    include_str!("../themes/spaceduck.json"),
    include_str!("../themes/tokyonight.json"),
    include_str!("../themes/twilight.json"),
];

/// The chosen theme name; `None` follows the system.
struct Choice(Option<String>);

impl Global for Choice {}

/// Adds the bundled themes the registry lacks; the user's folder, loaded first, wins on a name.
fn load_bundled(cx: &mut App) {
    let registry = ThemeRegistry::global_mut(cx);
    for json in BUNDLED {
        if let Err(e) = registry.load_themes_from_str(json) {
            crate::report(format!("a bundled theme didn't load: {e}"));
        }
    }
}

/// A connection's colour tag in the theme's palette.
pub fn tag(name: &str, cx: &App) -> Option<Hsla> {
    let theme = cx.theme();
    Some(match name {
        "red" => theme.red,
        "yellow" => theme.yellow,
        "green" => theme.green,
        "cyan" => theme.cyan,
        "blue" => theme.blue,
        "magenta" => theme.magenta,
        _ => return None,
    })
}

pub fn init(cx: &mut App) {
    load_bundled(cx);
    let prefs = settings::load(&settings::default_path());
    crate::fonts::init(prefs.fonts, cx);
    cx.set_global(Choice(prefs.theme));
    let dir = settings::config_dir().join("themes");
    let _ = std::fs::create_dir_all(&dir);
    // Loads the user's themes, and again whenever one changes. A reload keeps only
    // the folder's themes, so the bundled ones go back in after it.
    let reloaded = |cx: &mut App| {
        load_bundled(cx);
        apply(cx);
    };
    if let Err(e) = ThemeRegistry::watch_dir(dir, cx, reloaded) {
        crate::report(format!("couldn't watch the themes folder: {e}"));
    }
    apply(cx);
}

/// The chosen theme's name; `None` follows the system.
pub fn chosen(cx: &App) -> Option<String> {
    cx.try_global::<Choice>().and_then(|c| c.0.clone())
}

pub fn follows_system(cx: &App) -> bool {
    chosen(cx).is_none()
}

fn apply(cx: &mut App) {
    let registry = ThemeRegistry::global(cx);
    match chosen(cx).and_then(|name| registry.themes().get(name.as_str()).cloned()) {
        Some(config) => {
            let mode = config.mode;
            Theme::update(cx, |theme| theme.apply_config(&config));
            Theme::change(mode, None, cx);
        }
        // System, or a theme that's gone: the default light and dark, following the system.
        None => {
            let (light, dark) = (registry.default_light_theme().clone(), registry.default_dark_theme().clone());
            Theme::update(cx, |theme| {
                theme.apply_config(&light);
                theme.apply_config(&dark);
            });
            Theme::sync_system_appearance(None, cx);
        }
    }
    crate::fonts::apply_ui(cx);
}

/// The themes' names, in the order they're listed.
pub fn names(cx: &App) -> Vec<SharedString> {
    ThemeRegistry::global(cx).sorted_themes().iter().map(|t| t.name.clone()).collect()
}

/// Shows a theme without saving it; `None` follows the system.
pub fn preview(name: Option<String>, cx: &mut App) {
    cx.set_global(Choice(name));
    apply(cx);
}

/// Applies and saves a theme; `None` follows the system.
pub fn choose(name: Option<String>, cx: &mut App) {
    preview(name.clone(), cx);
    let path = settings::default_path();
    if let Err(e) = settings::save(&path, &Settings { theme: name, ..settings::load(&path) }) {
        crate::report(format!("couldn't save the theme choice: {e}"));
    }
}

/// A button that opens the list of themes.
pub fn picker(id: &'static str) -> impl IntoElement {
    Button::new(id).ghost().small().icon(IconName::Palette).accessibility_label("Theme").tooltip("Theme").dropdown_menu(|menu, _, cx| {
        let current = chosen(cx);
        let mut menu = menu.scrollable(true).max_h(px(420.)).item(
            PopupMenuItem::new("System light or dark").checked(current.is_none()).on_click(|_, _, cx| choose(None, cx)),
        );
        menu = menu.separator();
        for name in names(cx) {
            let checked = current.as_deref() == Some(name.as_ref());
            let pick = name.to_string();
            menu = menu.item(PopupMenuItem::new(name).checked(checked).on_click(move |_, _, cx| choose(Some(pick.clone()), cx)));
        }
        menu
    })
}
