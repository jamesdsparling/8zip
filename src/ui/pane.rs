//! The pane: one archive, the folder shown and its history, the list, its toasts and the progress of its jobs. The
//! modules add its methods for each area.

use super::{browse::Browsed, list::list, navigate::Visit, shared::Shared};
use adw::prelude::*;
use eightzip::archive::Archive;
use gtk::{gio, glib};
use std::{cell::RefCell, path::PathBuf, rc::Rc};

/// See `Pane::shown`.
pub(super) type Shown = dyn Fn(&Rc<Pane>);

pub(crate) struct Pane {
    pub(super) shared: Rc<Shared>,
    /// The window it is in: the parent of its dialogs.
    pub(super) window: adw::ApplicationWindow,
    /// Holds `stack`.
    pub(super) toasts: adw::ToastOverlay,
    pub(super) stack: gtk::Stack,
    /// How much of the archive is read while it is opened.
    pub(super) loading: gtk::ProgressBar,
    pub(super) items: gio::ListStore,
    /// Hides hidden files unless they are shown.
    pub(super) filter: gtk::CustomFilter,
    pub(super) selection: gtk::MultiSelection,
    pub(super) view: gtk::ColumnView,
    /// The progress rows of its extractions.
    pub(super) jobs: gtk::Box,
    pub(super) archive: RefCell<Option<Rc<Archive>>>,
    pub(super) dir: RefCell<PathBuf>,
    /// The folders visited before the one shown, latest last, and those to go forward to again, next last. Both belong to
    /// the open archive.
    pub(super) back: RefCell<Vec<Visit>>,
    pub(super) forward: RefCell<Vec<Visit>>,
    /// The archive it last offered to the file manager, while it does.
    pub(super) browsed: RefCell<Option<Browsed>>,
    /// Gives a folder back its scroll position once the list has laid out its rows (see `Pane::restore`), with that
    /// position.
    pub(super) restoring: RefCell<Option<(gtk::TickCallbackId, f64)>>,
    /// Called after it has listed a folder, so that the window can show where it is.
    pub(super) shown: RefCell<Box<Shown>>,
}

impl Pane {
    /// The pane in `window`. Its widgets are `toasts` and `jobs`.
    pub(super) fn new(shared: &Rc<Shared>, window: &adw::ApplicationWindow) -> Rc<Self> {
        let (items, filter, selection, view) = list(&shared.app);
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
        // Over the list while no row is shown, hiding its column headers as in Nautilus. Clicks go through to the list,
        // so that its background menu still opens.
        let folder_empty = adw::StatusPage::builder()
            .icon_name("folder-symbolic")
            .title("Folder is Empty")
            .css_classes(["view"])
            .can_target(false)
            .build();
        let shown = selection.clone();
        let update = glib::clone!(
            #[weak]
            folder_empty,
            move || folder_empty.set_visible(shown.n_items() == 0)
        );
        update();
        selection.connect_items_changed(move |_, _, _, _| update());
        let overlay =
            gtk::Overlay::builder().child(&gtk::ScrolledWindow::builder().child(&view).vexpand(true).build()).build();
        overlay.add_overlay(&folder_empty);
        stack.add_named(&overlay, Some("list"));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&stack));
        let jobs = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let this = Rc::new(Self {
            shared: shared.clone(),
            window: window.clone(),
            toasts,
            stack,
            loading: progress,
            items,
            filter,
            selection,
            view,
            jobs,
            archive: RefCell::default(),
            dir: RefCell::default(),
            back: RefCell::default(),
            forward: RefCell::default(),
            browsed: RefCell::default(),
            restoring: RefCell::default(),
            shown: RefCell::new(Box::new(|_| {})),
        });
        this.connect_list();
        this.add_copy();
        this
    }

    pub(crate) fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::builder().title(text).use_markup(false).build());
    }
}
