//! The main menu and the zoom actions it holds.

use crate::APP_ID;
use adw::prelude::*;
use gtk::{gio, glib};

/// The setting for the size of the rows and icons in the list, and the application action that holds it: an index
/// into `ZOOM_CLASSES`. The levels and their keys are those of the list view of Nautilus.
pub(super) const ZOOM_LEVEL: &str = "zoom-level";
pub(super) const ZOOM_STANDARD: i32 = 1;
/// The style class of the list at each zoom level (see style.css).
pub(super) const ZOOM_CLASSES: [&str; 3] = ["compact", "standard", "large"];

/// The main menu: the icon size buttons, as in the view menu of Nautilus.
pub(super) fn main_menu() -> gtk::PopoverMenu {
    let section = gio::Menu::new();
    for name in ["zoom-out", "zoom-in"] {
        let item = gio::MenuItem::new(None, None);
        item.set_attribute_value("custom", Some(&name.to_variant()));
        section.append_item(&item);
    }
    let item = gio::MenuItem::new_section(Some("Icon Size"), &section);
    item.set_attribute_value("display-hint", Some(&"inline-buttons".to_variant()));
    let menu = gio::Menu::new();
    menu.append_item(&item);
    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    popover.add_css_class("main-menu");
    for (name, tooltip) in [("zoom-out", "Zoom Out"), ("zoom-in", "Zoom In")] {
        let button = gtk::Button::builder()
            .icon_name(format!("{name}-symbolic"))
            .action_name(format!("app.{name}"))
            .tooltip_text(tooltip)
            .css_classes(["flat"])
            .build();
        popover.add_child(&button, name);
    }
    popover
}

/// The zoom level of the list, an index into `ZOOM_CLASSES`.
pub(super) fn zoom_level(app: &adw::Application) -> usize {
    let level = app.action_state(ZOOM_LEVEL).and_then(|s| s.get::<i32>()).unwrap_or(ZOOM_STANDARD);
    level.clamp(0, ZOOM_CLASSES.len() as i32 - 1) as usize
}

/// The zoom level and the actions that change it, with the keys of Nautilus.
pub(super) fn add_zoom_actions(app: &adw::Application) {
    // Uninstalled, as in the development shell, there is no schema: the level then lasts until the exit.
    let schema = gio::SettingsSchemaSource::default().and_then(|s| s.lookup(APP_ID, true));
    if schema.is_some() {
        app.add_action(&gio::Settings::new(APP_ID).create_action(ZOOM_LEVEL));
    } else {
        app.add_action(&gio::SimpleAction::new_stateful(ZOOM_LEVEL, None, &ZOOM_STANDARD.to_variant()));
    }
    let last = ZOOM_CLASSES.len() as i32 - 1;
    let mut steps = Vec::new();
    for (name, keys, step) in [
        ("zoom-in", &["<Control>equal", "<Control>plus", "<Control>KP_Add", "ZoomIn"][..], Some(1)),
        ("zoom-out", &["<Control>minus", "<Control>KP_Subtract", "ZoomOut"][..], Some(-1)),
        ("zoom-standard", &["<Control>0", "<Control>KP_0"][..], None),
    ] {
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
        app.set_accels_for_action(&format!("app.{name}"), keys);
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
