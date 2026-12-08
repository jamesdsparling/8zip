//! The pane: one archive, the folder shown and its history, the list, its toasts and the progress of its jobs. The
//! modules add its methods for each area.

use super::{
    browse::Browsed,
    entry::Entry,
    list::{list, selection_status},
    navigate::Visit,
    shared::Shared,
};
use adw::prelude::*;
use eightzip::archive::{Archive, Job};
use gtk::{gio, glib, graphene, pango};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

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
    /// The listing of the archive being opened, while it is: a later one cancels it (see `Pane::load`).
    pub(super) opening: RefCell<Option<Arc<Job>>>,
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
        folder_empty.set_visible(selection.n_items() == 0);
        selection.connect_items_changed(glib::clone!(
            #[weak]
            folder_empty,
            move |s, _, _, _| folder_empty.set_visible(s.n_items() == 0)
        ));
        // When the last row goes while a row has the focus, GTK moves the focus out of the list and the list's own keys
        // (see `keys::add_list_keys`) stop working until it is clicked. The list keeps it instead.
        let focus = gtk::EventControllerFocus::new();
        view.add_controller(focus.clone());
        selection.connect_items_changed(glib::clone!(
            #[weak]
            view,
            #[weak]
            focus,
            move |s, _, _, _| {
                if s.n_items() == 0 && focus.contains_focus() {
                    view.grab_focus();
                }
            }
        ));
        let overlay =
            gtk::Overlay::builder().child(&gtk::ScrolledWindow::builder().child(&view).vexpand(true).build()).build();
        overlay.add_overlay(&folder_empty);
        add_floating_bar(&overlay, &selection);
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
            opening: RefCell::default(),
            shown: RefCell::new(Box::new(|_| {})),
        });
        this.connect_list();
        this.add_copy();
        // A closed window shows no archive: the one still being opened stops (see `Pane::load`).
        window.connect_unrealize(glib::clone!(
            #[weak]
            this,
            move |_| {
                if let Some(job) = this.opening.take() {
                    job.cancel();
                }
            }
        ));
        this
    }

    pub(crate) fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::builder().title(text).use_markup(false).build());
    }
}

/// A timeout that can be replaced or removed before it runs.
#[derive(Clone, Default)]
struct Timeout(Rc<RefCell<Option<glib::SourceId>>>);

impl Timeout {
    fn remove(&self) {
        if let Some(id) = self.0.take() {
            id.remove();
        }
    }

    /// Runs `f` after `ms`, instead of what was due.
    fn set(&self, ms: u32, f: impl FnOnce() + 'static) {
        self.remove();
        let slot = self.0.clone();
        *self.0.borrow_mut() = Some(glib::timeout_add_local_once(Duration::from_millis(ms.into()), move || {
            slot.take();
            f();
        }));
    }

    fn is_set(&self) -> bool {
        self.0.borrow().is_some()
    }
}

/// The floating bar at the bottom right of the list, with the rules of Nautilus's (`nautilus-floating-bar.c`, and
/// `set_floating_bar_status` in `nautilus-files-view.c`): it tells what is selected (see `selection_status`) and is hidden
/// while nothing is. The text follows a change after half the double-click time, and it hides while the pointer is over
/// it. Unlike Nautilus's, it never takes clicks: it has no buttons, and the row under it gets them, both clicks of a
/// double click too.
struct FloatingBar {
    bar: gtk::Box,
    primary: gtk::Label,
    details: gtk::Label,
    /// Shows the status of the selection.
    status: Timeout,
    /// Checks whether the pointer has left the bar, while it hides it.
    hover: Timeout,
    /// Where the pointer is in the overlay, while it is in it.
    pointer: Cell<Option<graphene::Point>>,
}

fn add_floating_bar(overlay: &gtk::Overlay, selection: &gtk::MultiSelection) {
    let primary = gtk::Label::builder().ellipsize(pango::EllipsizeMode::Middle).single_line_mode(true).build();
    let details = gtk::Label::builder().single_line_mode(true).build();
    let labels = gtk::Box::builder()
        .spacing(6)
        .hexpand(true)
        .margin_top(2)
        .margin_bottom(2)
        .margin_start(8)
        .margin_end(8)
        .build();
    labels.append(&primary);
    labels.append(&details);
    let bar = gtk::Box::builder()
        .spacing(8)
        .halign(gtk::Align::End)
        .valign(gtk::Align::End)
        .margin_top(4)
        .margin_bottom(4)
        .margin_start(4)
        .margin_end(4)
        .css_classes(["floating-bar"])
        .visible(false)
        .can_target(false)
        .build();
    bar.append(&labels);
    overlay.add_overlay(&bar);
    let this = Rc::new(FloatingBar {
        bar,
        primary,
        details,
        status: Timeout::default(),
        hover: Timeout::default(),
        pointer: Cell::default(),
    });
    let t = Rc::downgrade(&this);
    selection.connect_selection_changed(move |s, _, _| {
        if let Some(t) = t.upgrade() {
            t.changed(s);
        }
    });
    let t = Rc::downgrade(&this);
    selection.connect_items_changed(move |s, _, _, _| {
        if let Some(t) = t.upgrade() {
            t.changed(s);
        }
    });
    // On the overlay, in the capture phase, as in Nautilus: it sees the pointer over the list and over the bar alike,
    // which takes no events.
    let motion = gtk::EventControllerMotion::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
    let t = this.clone();
    motion.connect_motion(move |m, x, y| {
        if let Some(overlay) = m.widget() {
            t.moved(&overlay, graphene::Point::new(x as f32, y as f32));
        }
    });
    motion.connect_leave(move |_| this.pointer.set(None));
    overlay.add_controller(motion);
}

impl FloatingBar {
    /// Shows the status of `selection` after half the double-click time.
    fn changed(self: &Rc<Self>, selection: &gtk::MultiSelection) {
        let double_click = self.bar.settings().gtk_double_click_time().max(0) as u32;
        let t = Rc::downgrade(self);
        let selection = selection.downgrade();
        self.status.set(double_click / 2, move || {
            if let (Some(t), Some(selection)) = (t.upgrade(), selection.upgrade()) {
                t.show(&selection);
            }
        });
    }

    fn show(&self, selection: &gtk::MultiSelection) {
        let set = selection.selection();
        let entries: Vec<Entry> =
            (0..set.size()).filter_map(|n| selection.item(set.nth(n as u32)).and_downcast()).collect();
        let Some((primary, details)) = selection_status(&entries) else {
            self.bar.set_visible(false);
            self.hover.remove();
            return;
        };
        self.primary.set_text(&primary);
        self.primary.set_visible(!primary.is_empty());
        self.details.set_text(&details);
        self.details.set_visible(!details.is_empty());
        self.bar.set_visible(true);
    }

    /// The pointer moved to `at` in `overlay`: over the bar, it hides it until the pointer has left where it was.
    fn moved(self: &Rc<Self>, overlay: &gtk::Widget, at: graphene::Point) {
        self.pointer.set(Some(at));
        if !self.bar.is_visible() || self.hover.is_set() {
            return;
        }
        if let Some(bounds) = self.bar.compute_bounds(overlay)
            && bounds.contains_point(&at)
        {
            self.check_hover(bounds);
        }
    }

    /// Hides the bar while the pointer is in `bounds`, checking every 100 ms as Nautilus does.
    fn check_hover(self: &Rc<Self>, bounds: graphene::Rect) {
        let t = Rc::downgrade(self);
        self.hover.set(100, move || {
            let Some(t) = t.upgrade() else { return };
            let inside = t.pointer.get().is_some_and(|p| bounds.contains_point(&p));
            t.bar.set_visible(!inside);
            if inside {
                t.check_hover(bounds);
            }
        });
    }
}
