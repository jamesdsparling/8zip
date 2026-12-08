//! The keyboard shortcuts: one table, which sets the keys of the actions and fills the shortcuts dialog. The keys are
//! those of Nautilus (`nautilus-files-view.c`, `nautilus-window-slot.c`, `nautilus-window.c`, `nautilus-application.c`),
//! plus Backspace for Go Up, which the issue asks for.

use adw::prelude::*;

/// A shortcut: an action, the keys that activate it and its name in the shortcuts dialog.
pub(super) struct Key {
    /// The section of the shortcuts dialog.
    pub(super) section: &'static str,
    pub(super) title: &'static str,
    /// The detailed action name, such as `win.up`.
    pub(super) action: &'static str,
    /// Keys that work anywhere in the window, as application accelerators.
    pub(super) window: &'static [&'static str],
    /// Keys that work only while the list has the focus, so that the location entry keeps them for its text.
    pub(super) list: &'static [&'static str],
}

const fn key(section: &'static str, title: &'static str, action: &'static str, window: &'static [&'static str]) -> Key {
    Key { section, title, action, window, list: &[] }
}

const fn list_key(
    section: &'static str,
    title: &'static str,
    action: &'static str,
    list: &'static [&'static str],
) -> Key {
    Key { section, title, action, window: &[], list }
}

/// The action of a key that GTK handles itself, which only the shortcuts dialog lists.
const GTK_KEY: &str = "";

/// Every shortcut of 8zip, in the order of the shortcuts dialog.
pub(super) const KEYS: &[Key] = &[
    list_key("Actions", "Open", "win.open", &["Return"]),
    list_key("Actions", "Show Context Menu", "win.context-menu", &["Menu", "<Shift>F10"]),
    key("Actions", "Copy", "win.copy", &["<Control>c"]),
    key("Actions", "Properties", "win.properties", &["<Alt>Return", "<Control>i"]),
    key("View", "Zoom In", "app.zoom-in", &["<Control>equal", "<Control>plus", "<Control>KP_Add", "ZoomIn"]),
    key("View", "Zoom Out", "app.zoom-out", &["<Control>minus", "<Control>KP_Subtract", "ZoomOut"]),
    key("View", "Reset Zoom", "app.zoom-standard", &["<Control>0", "<Control>KP_0"]),
    key("View", "Reload", "win.reload", &["F5", "<Control>r"]),
    key("View", "Show/Hide Hidden Files", "app.show-hidden", &["<Control>h"]),
    list_key("Select", "Select All", "win.select-all", &["<Control>a"]),
    list_key("Select", "Invert Selection", "win.invert-selection", &["<Shift><Control>i"]),
    // The rows' own key in GTK, listed as in Nautilus. With it the dialog has enough shortcuts for libadwaita to show
    // the section filter buttons that Nautilus's has (`N_MIN_SHORTCUTS` in `adw-shortcuts-dialog.c`).
    list_key("Select", "Toggle Selection of Focused Item", GTK_KEY, &["<Control>space"]),
    key("Navigation", "Go Back", "win.back", &["<Alt>Left"]),
    key("Navigation", "Go Forward", "win.forward", &["<Alt>Right"]),
    Key { section: "Navigation", title: "Go Up", action: "win.up", window: &["<Alt>Up"], list: &["BackSpace"] },
    key("Navigation", "Enter Location", "win.edit-location", &["<Control>l"]),
    key("App", "Main Menu", "win.main-menu", &["F10"]),
    key("App", "Keyboard Shortcuts", "win.shortcuts", &["<Control>question"]),
    key("App", "Close Window", "win.close", &["<Control>w"]),
    key("App", "Quit", "app.quit", &["<Control>q"]),
];

/// Sets the keys that work anywhere in the window.
pub(super) fn set_accels(app: &adw::Application) {
    for k in KEYS.iter().filter(|k| !k.window.is_empty()) {
        app.set_accels_for_action(k.action, k.window);
    }
}

/// The keys that work only while `list` has the focus.
pub(super) fn add_list_keys(list: &impl IsA<gtk::Widget>) {
    let keys = gtk::ShortcutController::new();
    for k in KEYS.iter().filter(|k| !k.list.is_empty() && k.action != GTK_KEY) {
        let trigger = gtk::ShortcutTrigger::parse_string(&k.list.join("|"));
        keys.add_shortcut(gtk::Shortcut::new(trigger, Some(gtk::NamedAction::new(k.action))));
    }
    list.add_controller(keys);
}

/// The shortcuts dialog, listing `KEYS`.
pub(super) fn shortcuts_dialog() -> adw::ShortcutsDialog {
    let dialog = adw::ShortcutsDialog::new();
    let mut keys = KEYS.iter().peekable();
    while let Some(first) = keys.peek().map(|k| k.section) {
        let section = adw::ShortcutsSection::new(Some(first));
        while let Some(k) = keys.next_if(|k| k.section == first) {
            let accels: Vec<_> = k.list.iter().chain(k.window).copied().collect();
            section.add(adw::ShortcutsItem::new(k.title, &accels.join(" ")));
        }
        dialog.add(section);
    }
    dialog
}

/// Whether the name of an item is one that Nautilus hides until hidden files are shown: a dot file or a backup.
pub(super) fn is_hidden(name: &str) -> bool {
    name.starts_with('.') || name.ends_with('~')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn keys_are_unique() {
        let mut seen = HashSet::new();
        for k in KEYS {
            assert!(!k.window.is_empty() || !k.list.is_empty(), "{}", k.title);
            for accel in k.window.iter().chain(k.list) {
                assert!(seen.insert(*accel), "{accel} twice");
            }
        }
    }

    /// libadwaita shows the section filter buttons, as in Nautilus, from 4 sections and 20 shortcuts on
    /// (`N_MIN_SECTIONS` and `N_MIN_SHORTCUTS` in `adw-shortcuts-dialog.c`).
    #[test]
    fn shortcuts_dialog_has_section_filters() {
        let sections: HashSet<_> = KEYS.iter().map(|k| k.section).collect();
        assert!(sections.len() >= 4 && KEYS.len() >= 20);
    }

    #[test]
    fn hidden_names() {
        assert!(is_hidden(".git") && is_hidden("notes.txt~"));
        assert!(!is_hidden("a.txt") && !is_hidden("~x"));
    }
}
