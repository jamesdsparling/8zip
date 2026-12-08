//! The window: its header bar, its pane and the actions of its buttons.

use super::{keys::shortcuts_dialog, menu::main_menu, pane::Pane, path_bar::path_bar, shared::Shared};
use adw::prelude::*;
use gtk::{gio, glib};
use std::{
    cell::Cell,
    path::{Path, PathBuf},
    rc::Rc,
};

pub(crate) struct Window {
    pub(crate) window: adw::ApplicationWindow,
    /// Shows the title without an archive, else the path bar or the entry that edits the path.
    pub(super) header: gtk::Stack,
    /// The buttons of the path bar.
    pub(super) path: gtk::Box,
    pub(super) entry: gtk::Entry,
    pub(super) menu: gtk::MenuButton,
    pub(super) pane: Rc<Pane>,
}

fn button(icon: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder().icon_name(icon).tooltip_text(tooltip).build()
}

/// A button for a window action.
fn action_button(icon: &str, tooltip: &str, action: &str) -> gtk::Button {
    let b = button(icon, tooltip);
    b.set_action_name(Some(action));
    b
}

/// Back, forward and up, as in Nautilus (`nautilus-history-controls.blp`).
fn history_buttons() -> gtk::Box {
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.append(&action_button("go-previous-symbolic", "Back", "win.back"));
    buttons.append(&action_button("go-next-symbolic", "Forward", "win.forward"));
    buttons.append(&action_button("go-up-symbolic", "Parent Folder", "win.up"));
    buttons
}

/// The Browse in Files and Extract… buttons.
fn archive_buttons() -> (gtk::Button, gtk::Button) {
    let extract =
        gtk::Button::builder().label("Extract…").css_classes(["suggested-action"]).action_name("win.extract").build();
    (action_button("folder-symbolic", "Browse in Files", "win.browse"), extract)
}

impl Window {
    pub(crate) fn new(shared: &Rc<Shared>) -> Rc<Self> {
        let open = button("document-open-symbolic", "Open Archive");
        let (history, (browse, extract)) = (history_buttons(), archive_buttons());
        // Not expanding, as in Nautilus: the entry's maximum width then caps the path bar too, and wider windows centre
        // it with growing margins.
        let title = gtk::Stack::builder()
            .hexpand(false)
            .valign(gtk::Align::Center)
            .hhomogeneous(false)
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        title.add_named(&adw::WindowTitle::new("8zip", ""), Some("title"));
        let (bar, path) = path_bar();
        title.add_named(&bar, Some("path"));
        let entry = gtk::Entry::builder()
            .max_width_chars(88)
            .hexpand(true)
            .input_purpose(gtk::InputPurpose::Url)
            .input_hints(gtk::InputHints::NO_SPELLCHECK | gtk::InputHints::NO_EMOJI)
            .build();
        let cancel = button("window-close-symbolic", "Cancel");
        cancel.set_focus_on_click(false);
        let editor = gtk::Box::builder().css_classes(["linked"]).build();
        editor.append(&entry);
        editor.append(&cancel);
        title.add_named(&editor, Some("entry"));
        let header = adw::HeaderBar::builder().title_widget(&title).build();
        header.pack_start(&open);
        header.pack_start(&history);
        let menu = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text("Main Menu")
            .popover(&main_menu())
            .build();
        header.pack_end(&menu);
        header.pack_end(&extract);
        header.pack_end(&browse);
        let window = adw::ApplicationWindow::builder()
            .application(&shared.app)
            .title("8zip")
            .default_width(800)
            .default_height(560)
            // The smallest size of Nautilus's window, which a breakpoint needs.
            .width_request(360)
            .height_request(294)
            .build();
        let pane = Pane::new(shared, &window);
        let content = adw::ToolbarView::builder().content(&pane.toasts).build();
        content.add_top_bar(&header);
        content.add_bottom_bar(&pane.jobs);
        // As in Nautilus (`nautilus-window.blp`): in a narrow window, the history buttons move to a bottom bar, and so
        // do the buttons for the archive, leaving room for the path bar.
        let bar = gtk::ActionBar::builder().revealed(false).build();
        let (bar_browse, bar_extract) = archive_buttons();
        bar.pack_start(&history_buttons());
        bar.pack_end(&bar_extract);
        bar.pack_end(&bar_browse);
        content.add_bottom_bar(&bar);
        let narrow = adw::Breakpoint::new(adw::BreakpointCondition::parse("max-width: 682sp").expect("a condition"));
        narrow.add_setter(&bar, "revealed", Some(&true.to_value()));
        for header_only in [history.upcast_ref::<gtk::Widget>(), browse.upcast_ref(), extract.upcast_ref()] {
            narrow.add_setter(header_only, "visible", Some(&false.to_value()));
        }
        window.add_breakpoint(narrow);
        window.set_content(Some(&content));

        let this = Rc::new(Self { window, header: title, path, entry, menu, pane });
        this.add_actions();
        let w = Rc::downgrade(&this);
        *this.pane.shown.borrow_mut() = Box::new(move |pane| {
            let Some(w) = w.upgrade() else { return };
            w.enable("extract", true);
            w.enable("browse", true);
            w.enable("up", !pane.dir.borrow().as_os_str().is_empty());
            w.enable("back", !pane.back.borrow().is_empty());
            w.enable("forward", !pane.forward.borrow().is_empty());
            w.show_path();
        });
        this.connect_path(&cancel);
        // The list starts with the focus, as in Nautilus; otherwise GTK gives it to the first button, Open Archive, and
        // Return would open the file chooser.
        gtk::prelude::GtkWindowExt::set_focus(&this.window, Some(&this.pane.view));
        // The mouse's back and forward buttons, anywhere in the window, as in Nautilus.
        let click = gtk::GestureClick::builder().button(0).propagation_phase(gtk::PropagationPhase::Capture).build();
        click.connect_pressed(glib::clone!(
            #[weak(rename_to = p)]
            this.pane,
            move |click, _, _, _| match click.current_button() {
                8 => p.step(true),
                9 => p.step(false),
                _ => {}
            }
        ));
        this.window.add_controller(click);
        open.connect_clicked(glib::clone!(
            #[weak(rename_to = p)]
            this.pane,
            move |_| {
                glib::spawn_future_local(async move {
                    if let Ok(file) = gtk::FileDialog::new().open_future(Some(&p.window)).await {
                        p.open(file, PathBuf::new(), None);
                    }
                });
            }
        ));
        let s = shared.clone();
        this.window.connect_close_request(move |_| {
            s.linger();
            glib::Propagation::Proceed
        });
        // The other handlers hold weak references, as they would keep the window in memory. This one lasts until it closes.
        let owner = Cell::new(Some(this.clone()));
        this.window.connect_unrealize(move |_| {
            let Some(w) = owner.take() else { return };
            // Drops are served for longer, which keeps the pane but doesn't need its list.
            w.pane.archive.take();
            w.pane.items.remove_all();
        });
        this
    }

    /// The window actions of the buttons and the keys (see `keys::KEYS`).
    fn add_actions(self: &Rc<Self>) {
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
            entry("back", |w| w.pane.step(true)),
            entry("forward", |w| w.pane.step(false)),
            entry("up", |w| {
                let parent = w.pane.dir.borrow().parent().map(Path::to_path_buf);
                // Not past the top of the archive.
                if let Some(parent) = parent {
                    w.pane.show(parent);
                }
            }),
            entry("reload", |w| {
                // Not while the location is being typed, which reloading would discard.
                if w.header.visible_child_name().as_deref() != Some("entry") {
                    w.pane.reload();
                }
            }),
            entry("open", |w| w.pane.open_selection()),
            entry("properties", |w| w.pane.show_properties()),
            entry("browse", |w| w.pane.browse()),
            entry("extract", |w| w.pane.extract_to_chosen()),
            entry("invert-selection", |w| w.pane.invert_selection()),
            entry("main-menu", |w| w.menu.popup()),
            entry("shortcuts", |w| shortcuts_dialog().present(Some(&w.window))),
            entry("close", |w| w.window.close()),
        ]);
        for action in ["back", "forward", "up", "browse", "extract"] {
            self.enable(action, false);
        }
    }

    fn enable(&self, action: &str, enabled: bool) {
        if let Some(a) = self.window.lookup_action(action).and_downcast::<gio::SimpleAction>() {
            a.set_enabled(enabled);
        }
    }

    pub(crate) fn toast(&self, text: &str) {
        self.pane.toast(text);
    }

    /// Opens an archive in the pane (see `Pane::open`).
    pub(crate) fn open(&self, file: gio::File, inside: PathBuf, extract_here: Option<bool>) {
        self.pane.open(file, inside, extract_here);
    }
}
