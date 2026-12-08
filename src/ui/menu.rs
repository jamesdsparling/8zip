//! The main menu and the application actions it holds: zoom, hidden files, about and quit, and the visible columns.

use super::list::{DEFAULT_COLUMNS, VISIBLE_COLUMNS};
use crate::APP_ID;
use adw::prelude::*;
use gtk::{gio, glib};

/// The setting for the size of the rows and icons in the list, and the application action that holds it: an index
/// into `ZOOM_CLASSES`. The levels and their keys are those of the list view of Nautilus.
pub(super) const ZOOM_LEVEL: &str = "zoom-level";
pub(super) const ZOOM_STANDARD: i32 = 1;
/// The style class of the list at each zoom level (see style.css).
pub(super) const ZOOM_CLASSES: [&str; 3] = ["compact", "standard", "large"];

/// The main menu (see menu.ui): the icon size buttons and the sort options, as in the view menu of Nautilus, hidden
/// files and the shortcuts.
pub(super) fn main_menu() -> gtk::PopoverMenu {
    gtk::Builder::from_string(include_str!("menu.ui")).object("menu").expect("menu.ui has the menu")
}

/// An application action holding the setting `key`. Uninstalled, as in the development shell, there is no schema: the
/// value then lasts until the exit.
fn setting_action(app: &adw::Application, key: &str, default: glib::Variant) {
    let schema = gio::SettingsSchemaSource::default().and_then(|s| s.lookup(APP_ID, true));
    if schema.is_some_and(|s| s.has_key(key)) {
        app.add_action(&gio::Settings::new(APP_ID).create_action(key));
    } else {
        app.add_action(&gio::SimpleAction::new_stateful(key, None, &default));
    }
}

/// Whether hidden files are shown (see `keys::is_hidden`). Remembered, as in Nautilus.
pub(super) const SHOW_HIDDEN: &str = "show-hidden";

pub(super) fn show_hidden(app: &adw::Application) -> bool {
    app.action_state(SHOW_HIDDEN).and_then(|s| s.get()).unwrap_or(false)
}

/// The application actions of the main menu and the keys: show hidden files, about and quit.
pub(super) fn add_app_actions(app: &adw::Application) {
    setting_action(app, SHOW_HIDDEN, false.to_variant());
    setting_action(app, VISIBLE_COLUMNS, DEFAULT_COLUMNS.to_variant());
    // Closing each window first lets it serve drops for a while (see `Shared::linger`).
    let quit = gio::ActionEntry::builder("quit")
        .activate(|app: &adw::Application, _, _| app.windows().iter().for_each(|w| w.close()))
        .build();
    // As About Files in Nautilus.
    let about = gio::ActionEntry::builder("about")
        .activate(|app: &adw::Application, _, _| {
            let dialog = adw::AboutDialog::builder()
                .application_name("8zip")
                .application_icon(APP_ID)
                .version(env!("CARGO_PKG_VERSION"))
                .comments("Browse archives, drag files out of them and extract them")
                .build();
            dialog.present(app.active_window().as_ref());
        })
        .build();
    app.add_action_entries([quit, about]);
}

/// The zoom level of the list, an index into `ZOOM_CLASSES`.
pub(super) fn zoom_level(app: &adw::Application) -> usize {
    let level = app.action_state(ZOOM_LEVEL).and_then(|s| s.get::<i32>()).unwrap_or(ZOOM_STANDARD);
    level.clamp(0, ZOOM_CLASSES.len() as i32 - 1) as usize
}

/// The zoom level and the actions that change it (their keys are in `keys::KEYS`).
pub(super) fn add_zoom_actions(app: &adw::Application) {
    setting_action(app, ZOOM_LEVEL, ZOOM_STANDARD.to_variant());
    let last = ZOOM_CLASSES.len() as i32 - 1;
    let mut steps = Vec::new();
    for (name, step) in [("zoom-in", Some(1)), ("zoom-out", Some(-1)), ("zoom-standard", None)] {
        let action = gio::SimpleAction::new(name, None);
        action.connect_activate(glib::clone!(
            #[weak]
            app,
            move |_, _| {
                let level = step.map_or(ZOOM_STANDARD, |step| zoom_level(&app) as i32 + step).clamp(0, last);
                app.change_action_state(ZOOM_LEVEL, &level.to_variant());
            }
        ));
        app.add_action(&action);
        steps.push((action, step));
    }
    // As in Nautilus, the buttons are off at the ends.
    let enable = move |app: &adw::Application| {
        let level = zoom_level(app) as i32;
        for (action, step) in &steps {
            action.set_enabled(step.is_none_or(|step| (0..=last).contains(&(level + step))));
        }
    };
    enable(app);
    app.connect_action_state_changed(Some(ZOOM_LEVEL), move |app, _, _| enable(app));
}
