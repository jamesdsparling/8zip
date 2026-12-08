//! The window: its header bar, pages, toasts and the actions of its buttons.

use super::{list::list, menu::main_menu, path_bar::path_bar, shared::Shared};
use adw::prelude::*;
use eightzip::archive::Archive;
use gtk::{gio, glib};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
};

pub(crate) struct Window {
    pub(super) shared: Rc<Shared>,
    pub(crate) window: adw::ApplicationWindow,
    /// Shows the title without an archive, else the path bar or the entry that edits the path.
    pub(super) header: gtk::Stack,
    /// The buttons of the path bar.
    pub(super) path: gtk::Box,
    pub(super) entry: gtk::Entry,
    pub(super) toasts: adw::ToastOverlay,
    pub(super) stack: gtk::Stack,
    /// How much of the archive is read while it is opened.
    pub(super) loading: gtk::ProgressBar,
    pub(super) items: gio::ListStore,
    pub(super) selection: gtk::MultiSelection,
    pub(super) view: gtk::ColumnView,
    pub(super) jobs: gtk::Box,
    pub(super) up: gtk::Button,
    pub(super) extract: gtk::Button,
    pub(super) archive: RefCell<Option<Rc<Archive>>>,
    pub(super) dir: RefCell<PathBuf>,
    /// The folders visited before the one shown, latest last, and those to go forward to again, next last. Both belong to
    /// the open archive.
    pub(super) back: RefCell<Vec<PathBuf>>,
    pub(super) forward: RefCell<Vec<PathBuf>>,
    /// How many items each folder in the list holds.
    pub(super) counts: RefCell<HashMap<PathBuf, u64>>,
}

fn button(icon: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder().icon_name(icon).tooltip_text(tooltip).build()
}

impl Window {
    pub(crate) fn new(shared: &Rc<Shared>) -> Rc<Self> {
        let (items, selection, view) = list();
        let (open, up, extract) = (
            button("document-open-symbolic", "Open Archive"),
            button("go-up-symbolic", "Parent Folder"),
            gtk::Button::builder().label("Extract…").css_classes(["suggested-action"]).sensitive(false).build(),
        );
        up.set_sensitive(false);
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
        header.pack_start(&up);
        header.pack_end(
            &gtk::MenuButton::builder()
                .icon_name("open-menu-symbolic")
                .tooltip_text("Main Menu")
                .popover(&main_menu())
                .build(),
        );
        header.pack_end(&extract);
        let stack = gtk::Stack::new();
        stack.add_named(
            &adw::StatusPage::builder()
                .icon_name("package-x-generic-symbolic")
                .title("Open an Archive")
                .description("Drag files out of it into any application")
                .build(),
            Some("empty"),
        );
        let loading = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(24)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        let progress = gtk::ProgressBar::builder().width_request(240).opacity(0.0).build();
        loading.append(&adw::Spinner::builder().height_request(64).build());
        loading.append(&progress);
        stack.add_named(&loading, Some("loading"));
        stack.add_named(&adw::Spinner::new(), Some("extracting"));
        stack.add_named(&gtk::ScrolledWindow::builder().child(&view).vexpand(true).build(), Some("list"));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&stack));
        let jobs = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let content = adw::ToolbarView::builder().content(&toasts).build();
        content.add_top_bar(&header);
        content.add_bottom_bar(&jobs);
        let window = adw::ApplicationWindow::builder()
            .application(&shared.app)
            .title("8zip")
            .default_width(800)
            .default_height(560)
            .content(&content)
            .build();

        let this = Rc::new(Self {
            shared: shared.clone(),
            window,
            header: title,
            path,
            entry,
            toasts,
            stack,
            loading: progress,
            items,
            selection,
            view,
            jobs,
            up,
            extract,
            archive: RefCell::default(),
            dir: RefCell::default(),
            back: RefCell::default(),
            forward: RefCell::default(),
            counts: RefCell::default(),
        });
        this.connect_list();
        this.connect_path(&cancel);
        this.add_copy();
        let w = Rc::downgrade(&this);
        this.up.connect_clicked(move |_| {
            let Some(w) = w.upgrade() else { return };
            let parent = w.dir.borrow().parent().map(Path::to_path_buf);
            w.show(parent.unwrap_or_default());
        });
        // The mouse's back and forward buttons, anywhere in the window, as in Nautilus.
        let click = gtk::GestureClick::builder().button(0).propagation_phase(gtk::PropagationPhase::Capture).build();
        let w = Rc::downgrade(&this);
        click.connect_pressed(move |click, _, _, _| {
            let Some(w) = w.upgrade() else { return };
            match click.current_button() {
                8 => w.step(true),
                9 => w.step(false),
                _ => {}
            }
        });
        this.window.add_controller(click);
        for (name, back) in [("back", true), ("forward", false)] {
            let action = gio::SimpleAction::new(name, None);
            let w = Rc::downgrade(&this);
            action.connect_activate(move |_, _| {
                if let Some(w) = w.upgrade() {
                    w.step(back);
                }
            });
            this.window.add_action(&action);
        }
        let w = Rc::downgrade(&this);
        open.connect_clicked(move |_| {
            let Some(w) = w.upgrade() else { return };
            glib::spawn_future_local(async move {
                if let Ok(file) = gtk::FileDialog::new().open_future(Some(&w.window)).await {
                    w.open(file, PathBuf::new(), None);
                }
            });
        });
        let w = Rc::downgrade(&this);
        this.extract.connect_clicked(move |_| {
            let Some(w) = w.upgrade() else { return };
            // The window may close before the dialog does.
            let (Some(archive), paths) = (w.archive.borrow().clone(), w.selected()) else { return };
            glib::spawn_future_local(async move {
                let dialog = gtk::FileDialog::builder().title("Extract To").accept_label("Extract").build();
                if let Some(parent) = dialog.select_folder_future(Some(&w.window)).await.ok().and_then(|f| f.path()) {
                    w.extract_to(&archive, &paths, &parent, false).await;
                }
            });
        });
        let s = shared.clone();
        this.window.connect_close_request(move |_| {
            s.linger();
            glib::Propagation::Proceed
        });
        // The other handlers hold weak references, as they would keep the window in memory. This one lasts until it closes.
        let owner = Cell::new(Some(this.clone()));
        this.window.connect_unrealize(move |_| {
            let Some(w) = owner.take() else { return };
            // Drops are served for longer, which keeps the window but doesn't need its list.
            w.archive.take();
            w.counts.take();
            w.items.remove_all();
        });
        this
    }

    pub(crate) fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::builder().title(text).use_markup(false).build());
    }
}
