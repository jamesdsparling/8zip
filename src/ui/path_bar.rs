//! The path bar and the entry that edits the location.

use super::window::Window;
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use std::rc::Rc;

/// An empty path bar built like the one in Nautilus, and the box for its buttons.
pub(super) fn path_bar() -> (gtk::Box, gtk::Box) {
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let scrolled = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::External)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .hexpand(true)
        .child(&buttons)
        .build();
    // Keeps the current folder in view.
    let (b, s) = (buttons.downgrade(), scrolled.downgrade());
    scrolled.hadjustment().connect_changed(move |_| {
        let (Some(buttons), Some(scrolled)) = (b.upgrade(), s.upgrade()) else { return };
        if let (Some(last), Some(view)) = (buttons.last_child(), scrolled.child().and_downcast::<gtk::Viewport>()) {
            view.scroll_to(&last, None);
        }
    });
    let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    let position = scrolled.hadjustment();
    wheel.connect_scroll(move |_, _, dy| {
        position.set_value(position.value() + dy * position.step_increment());
        glib::Propagation::Stop
    });
    scrolled.add_controller(wheel);
    let menu = gio::Menu::new();
    menu.append(Some("_Copy Location"), Some("win.copy-location"));
    menu.append(Some("Select _All"), Some("win.select-all"));
    let menu = gtk::MenuButton::builder()
        .child(&gtk::Image::from_icon_name("view-more-symbolic"))
        .tooltip_text("Current Folder Menu")
        .css_classes(["flat"])
        .menu_model(&menu)
        .build();
    let bar = gtk::Box::builder().css_classes(["linked", "path-bar"]).build();
    bar.append(&scrolled);
    bar.append(&menu);
    (bar, buttons)
}

/// A button of the path bar, and the widget that holds it. `root` is the name and icon of the archive the bar starts at.
fn path_button(name: &str, root: Option<(glib::GString, gio::Icon)>, current: bool) -> (gtk::Button, gtk::Box) {
    let part = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let name = root.as_ref().map_or(name, |r| &r.0);
    let bold = gtk::pango::AttrList::new();
    bold.insert(gtk::pango::AttrInt::new_weight(gtk::pango::Weight::Bold));
    let label = gtk::Label::builder().label(name).single_line_mode(true).attributes(&bold).build();
    // Long names can shrink, but not to a single ellipsis.
    let min_chars = if current { 28 } else { 7 };
    if name.chars().count() > min_chars * 3 / 2 {
        label.set_width_chars(min_chars as i32);
        label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    }
    if let Some((_, icon)) = &root {
        content.append(&gtk::Image::from_gicon(icon));
    } else {
        part.append(&gtk::Label::builder().label("/").css_classes(["dimmed"]).build());
    }
    content.append(&label);
    let button = gtk::Button::builder()
        .child(&content)
        .tooltip_text(name)
        .focus_on_click(false)
        .css_classes(["path-button"])
        .build();
    if current {
        // Fills the rest of the bar, so that clicking blank space edits the path.
        button.add_css_class("current");
        button.set_hexpand(true);
        label.set_halign(gtk::Align::Start);
        button.set_action_name(Some("win.edit-location"));
    } else {
        content.observe_children().into_iter().flatten().for_each(|w| {
            w.downcast_ref::<gtk::Widget>().unwrap().add_css_class("dimmed");
        });
    }
    part.append(&button);
    (button, part)
}

impl Window {
    /// Connects the path bar and its entry. `cancel` closes the entry.
    pub(super) fn connect_path(self: &Rc<Self>, cancel: &gtk::Button) {
        let entry = |name: &str, run: fn(&Rc<Self>)| {
            let w = Rc::downgrade(self);
            gio::ActionEntry::builder(name)
                .activate(move |_: &adw::ApplicationWindow, _, _| {
                    if let Some(w) = w.upgrade() {
                        run(&w);
                    }
                })
                .build()
        };
        self.window.add_action_entries([
            entry("edit-location", |w| {
                let path = w.pane.location().unwrap_or_else(glib::home_dir);
                w.entry.set_text(&path.to_string_lossy());
                w.header.set_visible_child_name("entry");
                w.entry.grab_focus();
            }),
            entry("copy-location", |w| {
                if let Some(path) = w.pane.location() {
                    w.window.clipboard().set_text(&path.to_string_lossy());
                }
            }),
            entry("select-all", |w| _ = w.pane.selection.select_all()),
        ]);
        let w = Rc::downgrade(self);
        let update = move |entry: &gtk::Entry| {
            let Some(w) = w.upgrade() else { return };
            let same = w.pane.location().is_some_and(|p| p.to_string_lossy() == entry.text().as_str());
            let (icon, tooltip) =
                if same { ("edit-clear-symbolic", "Clear Entry") } else { ("go-next-symbolic", "Go to Location") };
            entry.set_secondary_icon_name(Some(icon));
            entry.set_secondary_icon_tooltip_text(Some(tooltip));
        };
        update(&self.entry);
        self.entry.connect_changed(update);
        self.entry.connect_icon_release(|entry, _| {
            if entry.secondary_icon_name().as_deref() == Some("edit-clear-symbolic") {
                entry.set_text("");
            } else {
                entry.emit_activate();
            }
        });
        let w = Rc::downgrade(self);
        self.entry.connect_activate(move |entry| {
            let Some(w) = w.upgrade() else { return };
            let text = entry.text();
            w.close_entry();
            let base = w.pane.location().unwrap_or_else(glib::home_dir);
            // The text can differ from the path it shows, such as for a name that isn't UTF-8.
            let unchanged = base.to_string_lossy() == text.as_str();
            let text = text.trim();
            if unchanged || text.is_empty() {
                return;
            }
            let text = match text.strip_prefix('~') {
                Some(rest) if rest.is_empty() || rest.starts_with('/') => glib::home_dir().display().to_string() + rest,
                _ => text.into(),
            };
            match gio::File::for_commandline_arg_and_cwd(&text, base).path() {
                Some(path) => _ = glib::spawn_future_local(w.pane.clone().go(path)),
                None => w.toast("Only local archives can be opened"),
            }
        });
        let w = Rc::downgrade(self);
        let close = move || {
            if let Some(w) = w.upgrade() {
                w.close_entry();
            }
        };
        let c = close.clone();
        cancel.connect_clicked(move |_| c());
        let escape = gtk::CallbackAction::new(move |_, _| {
            close();
            glib::Propagation::Stop
        });
        let keys = gtk::ShortcutController::new();
        let trigger = gtk::KeyvalTrigger::new(gdk::Key::Escape, gdk::ModifierType::empty());
        keys.add_shortcut(gtk::Shortcut::new(Some(trigger), Some(escape)));
        self.entry.add_controller(keys);
    }

    pub(super) fn close_entry(&self) {
        self.header.set_visible_child_name(if self.pane.archive.borrow().is_some() { "path" } else { "title" });
        self.pane.view.grab_focus();
    }

    /// Fills the path bar. It starts at the archive: folders on disk above it are not shown.
    pub(super) fn show_path(&self) {
        let pane = &self.pane;
        let (Some(archive), Some(location)) = (pane.archive.borrow().as_ref().map(|a| a.path.clone()), pane.location())
        else {
            return;
        };
        while let Some(child) = self.path.first_child() {
            self.path.remove(&child);
        }
        for path in location.ancestors() {
            let root = (path == archive).then(|| {
                let name = archive.file_name().unwrap_or_default().to_string_lossy().into();
                (name, gio::ThemedIcon::new("package-x-generic-symbolic").upcast())
            });
            let is_root = root.is_some();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let (button, part) = path_button(&name, root, path == location);
            if path != location {
                let (p, path) = (Rc::downgrade(pane), path.to_path_buf());
                button.connect_clicked(move |_| {
                    if let Some(p) = p.upgrade() {
                        glib::spawn_future_local(p.go(path.clone()));
                    }
                });
            }
            self.path.prepend(&part);
            if is_root {
                break;
            }
        }
        // As wide as the entry, unlike the centred title.
        self.header.set_hhomogeneous(true);
        self.header.set_visible_child_name("path");
    }
}
