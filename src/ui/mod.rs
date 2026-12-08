//! The GUI. `Window` holds the header bar and a `Pane`, which shows one archive; each module adds the methods of one
//! of them for one area (see docs/architecture.md).

mod browse;
mod cell;
mod context;
mod dialogs;
mod drag;
mod entry;
mod extract;
mod keys;
mod launch;
mod list;
mod menu;
mod navigate;
mod pane;
mod path_bar;
mod properties;
mod shared;
mod window;

pub(crate) use {shared::Shared, window::Window};

use menu::{add_app_actions, add_zoom_actions};

use adw::prelude::*;
use gtk::gdk;
use std::rc::Rc;

/// `name` with the characters replaced that could break the line or reorder the text around it.
fn printable(name: &str) -> String {
    let unsafe_char = |c: char| {
        c.is_control()
            || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    name.replace(unsafe_char, "\u{fffd}")
}

/// Sets up the application once it starts: keys, the mount (removing what a crashed instance left), the clipboard, style
/// and the application actions. Returns why dragging out is unavailable, if it is.
pub(crate) fn startup(app: &adw::Application, shared: &Rc<Shared>) -> Option<String> {
    keys::set_accels(app);
    let error = shared.mount().err();
    let s = shared.clone();
    app.connect_shutdown(move |_| s.shut_down());
    let css = gtk::CssProvider::new();
    css.load_from_string(include_str!("../style.css"));
    let display = gdk::Display::default().expect("GTK has a display");
    shared.watch_clipboard(&display.clipboard());
    gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    add_zoom_actions(app);
    add_app_actions(app);
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_names() {
        assert_eq!(printable("naïve שלום [x] 日本.exe"), "naïve שלום [x] 日本.exe");
        assert_eq!(printable("holiday-\u{202e}gpj.nur"), "holiday-\u{fffd}gpj.nur");
        for c in "\n\r\t\u{7f}\u{85}\u{61c}\u{200e}\u{200f}\u{2028}\u{2029}\u{202a}\u{202e}\u{2066}\u{2069}".chars() {
            assert_eq!(printable(&format!("a{c}b")), "a\u{fffd}b", "{c:?}");
        }
    }
}
