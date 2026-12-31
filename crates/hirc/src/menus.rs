//! The macOS menu bar: the app menu (About, Services, Hide, Quit), Edit
//! for the input line, and Window.

use crate::app::Quit;
use crate::input;
use gpui::{App, KeyBinding, Menu, MenuItem, OsAction, PromptLevel, SystemMenuType, actions};

actions!(menus, [About, Hide, HideOthers, ShowAll, Minimize, Zoom]);

/// This build's version, as released (semantic-release sets it in
/// Cargo.toml for every tag).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What `/version` says, and the About window's title.
pub fn version_line() -> String {
    format!("hirc {VERSION}")
}

/// The About window's text under the title.
const ABOUT: &str = "A native macOS IRC client for Ergo.\nhttps://github.com/ssoriche/hirc";

/// Sets the menu bar, its shortcuts, and what its own items do. Quit and
/// the Edit items are actions handled elsewhere (main.rs, the input line).
pub fn install(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("cmd-h", Hide, None), KeyBinding::new("alt-cmd-h", HideOthers, None), KeyBinding::new("cmd-m", Minimize, None)]);
    cx.on_action(|_: &About, cx| about(cx));
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &Minimize, cx| in_window(cx, |window| window.minimize_window()));
    cx.on_action(|_: &Zoom, cx| in_window(cx, |window| window.zoom_window()));
    cx.set_menus(menus());
}

fn menus() -> Vec<Menu> {
    vec![
        Menu {
            name: "hirc".into(),
            items: vec![
                MenuItem::action("About hirc", About),
                MenuItem::separator(),
                MenuItem::os_submenu("Services", SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action("Hide hirc", Hide),
                MenuItem::action("Hide Others", HideOthers),
                MenuItem::action("Show All", ShowAll),
                MenuItem::separator(),
                MenuItem::action("Quit hirc", Quit),
            ],
            disabled: false,
        },
        Menu {
            name: "Edit".into(),
            items: vec![
                MenuItem::os_action("Cut", input::Cut, OsAction::Cut),
                MenuItem::os_action("Copy", input::Copy, OsAction::Copy),
                MenuItem::os_action("Paste", input::Paste, OsAction::Paste),
                MenuItem::os_action("Select All", input::SelectAll, OsAction::SelectAll),
            ],
            disabled: false,
        },
        Menu { name: "Window".into(), items: vec![MenuItem::action("Minimize", Minimize), MenuItem::action("Zoom", Zoom)], disabled: false },
    ]
}

/// `f` on the window in front, if there is one.
fn in_window(cx: &mut App, f: impl FnOnce(&mut gpui::Window)) {
    if let Some(handle) = cx.active_window().or_else(|| cx.windows().first().copied()) {
        let _ = handle.update(cx, |_, window, _| f(window));
    }
}

/// The version, in the platform's own alert.
fn about(cx: &mut App) {
    let Some(handle) = cx.active_window().or_else(|| cx.windows().first().copied()) else { return };
    let _ = handle.update(cx, |_, window, cx| {
        let answer = window.prompt(PromptLevel::Info, &version_line(), Some(ABOUT), &["OK"], cx);
        // Nothing to do with the answer; waiting keeps the alert's reply
        // somewhere to go.
        cx.background_executor().spawn(async move { _ = answer.await }).detach();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_line_names_this_build() {
        assert_eq!(version_line(), format!("hirc {}", env!("CARGO_PKG_VERSION")));
        assert!(VERSION.split('.').count() == 3, "{VERSION}");
    }
}
