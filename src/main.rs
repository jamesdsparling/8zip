use adw::prelude::*;
use eightzip::{
    archive::{Archive, Entry, Job, WRONG_PASSWORD, is_tar},
    lazyfs::{IDLE, Item, Kind, LazyFs, Payload, Phase, remove_tree},
    place::{place, place_each},
};
use gtk::{gdk, gio, glib, subclass::prelude::ObjectSubclassIsExt};
use std::{
    cell::{Cell, RefCell},
    cmp::Ordering,
    collections::{BTreeSet, HashMap},
    ops::ControlFlow,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

const APP_ID: &str = "dev.eightzip.EightZip";

/// The command-line options that extract an archive next to itself, and the hints that pass them to the running
/// instance: by the usual rule (see `Window::extract_to`), or each top-level item by itself.
const EXTRACT_HERE: &str = "extract-here";
const EXTRACT_ALL_HERE: &str = "extract-all-here";

/// The setting for the size of the rows and icons in the list, and the application action that holds it: an index
/// into `ZOOM_CLASSES`. The levels and their keys are those of the list view of Nautilus.
const ZOOM_LEVEL: &str = "zoom-level";
const ZOOM_STANDARD: i32 = 1;
/// The style class of the list at each zoom level (see style.css).
const ZOOM_CLASSES: [&str; 3] = ["compact", "standard", "large"];

/// How long a file opened in another application stays available unused. Slow applications read it late.
const OPENED_IDLE: Duration = Duration::from_secs(60);

/// Whether the default application for `mime` may run the file or install it, such as Wine or `appimage-run`.
/// Other scripts are text, which normally opens in an editor.
fn may_run(mime: &str) -> bool {
    let is = |t: &&str| gio::content_type_is_a(mime, t);
    let programs = [
        "application/x-msi",
        "application/x-wine-extension-msp",
        "application/x-ms-shortcut",
        "application/x-mswinurl",
        "application/x-bat",
        "application/java-archive",
        "application/x-java-jnlp-file",
        "text/vbscript",
        "application/vnd.ms-htmlhelp",
        "application/winhlp",
    ];
    is(&"application/x-executable") && !is(&"text/plain") || programs.iter().any(is)
}

/// What to call the folder for the files from `archive`: its name without the extensions.
fn folder_name(archive: &Path) -> String {
    let name = archive.file_name().unwrap_or_default().to_string_lossy();
    let is_split = |n: &&str| is_tar(archive) || [".7z", ".zip"].iter().any(|e| n.to_lowercase().ends_with(e));
    let name = name.strip_suffix(".001").filter(is_split).unwrap_or(&name);
    let stem = name.split_once(".tar").map_or_else(|| name.rsplit_once('.').map_or(name, |s| s.0), |s| s.0);
    if stem.is_empty() { "archive".into() } else { stem.into() }
}

/// `name` with the characters replaced that could break the line or reorder the text around it.
fn printable(name: &str) -> String {
    let unsafe_char = |c: char| {
        c.is_control()
            || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    name.replace(unsafe_char, "\u{fffd}")
}

/// Tells that `links` were left out of a drop. Short, as a narrow window cuts off the end.
fn not_copied(links: &[Item]) -> String {
    let name = |i: &Item| printable(&i.path.file_name().unwrap_or_default().to_string_lossy());
    let names: Vec<String> = links.iter().take(3).map(name).collect();
    let (s, more) = (if links.len() == 1 { "" } else { "s" }, if links.len() > names.len() { ", …" } else { "" });
    format!("{} link{s} not copied: {}{more}", links.len(), names.join(", "))
}

/// The payload offered by the current drag and the archive paths it holds.
type Dragged = Rc<RefCell<Option<(Arc<Payload>, Vec<PathBuf>)>>>;

glib::wrapper! {
    /// Offers dragged files, and knows whether the target got them without the links among them.
    pub struct Offer(ObjectSubclass<offer::Offer>) @extends gdk::ContentProvider;
}

impl Offer {
    fn new(files: gdk::ContentProvider, not_copied: String) -> Self {
        let offer: Self = glib::Object::new();
        let _ = offer.imp().files.set(files);
        offer.imp().not_copied.replace(not_copied);
        offer
    }

    /// What to tell if the target that asked last didn't get the links.
    fn not_copied(&self) -> Option<String> {
        self.imp().portal.get().then(|| self.imp().not_copied.take()).filter(|text| !text.is_empty())
    }
}

mod offer {
    use gtk::{gdk, gio, glib, prelude::*, subclass::prelude::*};
    use std::{
        cell::{Cell, OnceCell, RefCell},
        pin::Pin,
    };

    #[derive(Default)]
    pub struct Offer {
        pub files: OnceCell<gdk::ContentProvider>,
        /// Empty without links.
        pub not_copied: RefCell<String>,
        /// Whether the last request was for the list without links.
        pub portal: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Offer {
        const NAME: &'static str = "EightZipOffer";
        type Type = super::Offer;
        type ParentType = gdk::ContentProvider;
    }

    impl ObjectImpl for Offer {}

    impl ContentProviderImpl for Offer {
        fn formats(&self) -> gdk::ContentFormats {
            self.files.get().map_or_else(|| gdk::ContentFormats::new(&[]), |f| f.formats())
        }

        fn write_mime_type_future(
            &self,
            mime_type: &str,
            stream: &gio::OutputStream,
            io_priority: glib::Priority,
        ) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>> + 'static>> {
            self.portal.set(false);
            self.files.get().unwrap().write_mime_type_future(mime_type, stream, io_priority)
        }

        /// GTK converts the list without links to what the document portal needs.
        fn value(&self, type_: glib::Type) -> Result<glib::Value, glib::Error> {
            self.portal.set(true);
            self.files.get().unwrap().value(type_)
        }
    }
}

/// State shared by all windows. The application is single-instance, so it owns its mount and cache.
struct Shared {
    app: adw::Application,
    mount: RefCell<Option<LazyFs>>,
    drags: Cell<u32>,
    running: Cell<u32>,
    /// Files opened in other applications.
    opened: RefCell<Vec<Arc<Payload>>>,
}

impl Shared {
    fn cache() -> PathBuf {
        glib::user_cache_dir().join("8zip/drag")
    }

    /// Mounts the drag filesystem, clearing what a crashed instance left behind.
    fn mount(&self) -> Result<(), String> {
        let point = glib::user_runtime_dir().join("8zip");
        let _ = Command::new("fusermount3").args(["-uzq"]).arg(&point).output();
        let _ = remove_tree(&Self::cache());
        *self.mount.borrow_mut() =
            Some(LazyFs::mount(&point).map_err(|e| format!("Dragging out is unavailable: {e}"))?);
        Ok(())
    }

    /// Publishes `paths` on the mount and returns the directory holding them. `None` without a mount.
    fn publish(&self, archive: &Archive, paths: &[PathBuf]) -> Option<(Arc<Payload>, PathBuf)> {
        let mount = self.mount.borrow();
        let n = self.drags.replace(self.drags.get() + 1);
        let payload = Payload::new(Self::cache().join(n.to_string()));
        // Directories the archive only implies appear through their contents.
        let items: Vec<Item> = archive.below(paths).into_iter().map(|e| e.item).collect();
        let dir = mount.as_ref()?.publish(&items, &payload);
        Some((payload, dir))
    }

    fn busy(&self) -> bool {
        // Contents are not evicted while an application has the file open.
        let open = |p: &Arc<Payload>| matches!(p.phase(), Phase::Extracting | Phase::Ready);
        self.running.get() > 0
            || self.mount.borrow().as_ref().is_some_and(LazyFs::in_use)
            || self.opened.borrow().iter().any(open)
    }

    /// Keeps serving files after the last window closes, until other applications have finished with them.
    fn linger(self: &Rc<Self>) {
        if self.busy() {
            let (shared, hold) = (self.clone(), RefCell::new(Some(self.app.hold())));
            glib::timeout_add_seconds_local(1, move || {
                if shared.busy() {
                    return glib::ControlFlow::Continue;
                }
                hold.take();
                glib::ControlFlow::Break
            });
        }
    }
}

struct Window {
    shared: Rc<Shared>,
    window: adw::ApplicationWindow,
    /// Shows the title without an archive, else the path bar or the entry that edits the path.
    header: gtk::Stack,
    /// The buttons of the path bar.
    path: gtk::Box,
    entry: gtk::Entry,
    toasts: adw::ToastOverlay,
    stack: gtk::Stack,
    /// How much of the archive is read while it is opened.
    loading: gtk::ProgressBar,
    items: gio::ListStore,
    selection: gtk::MultiSelection,
    view: gtk::ColumnView,
    jobs: gtk::Box,
    up: gtk::Button,
    extract: gtk::Button,
    archive: RefCell<Option<Rc<Archive>>>,
    dir: RefCell<PathBuf>,
    /// The folders visited before the one shown, latest last, and those to go forward to again, next last. Both belong to
    /// the open archive.
    back: RefCell<Vec<PathBuf>>,
    forward: RefCell<Vec<PathBuf>>,
    /// How many items each folder in the list holds.
    counts: RefCell<HashMap<PathBuf, u64>>,
}

/// Sorts names as Nautilus does: by number where they have one, and those that start with `.` or `#` last.
type NameKey = (bool, glib::FilenameCollationKey);

fn name_key(name: &str) -> NameKey {
    (name.starts_with(['.', '#']), name.into())
}

/// An item of the list.
struct Row {
    item: Item,
    name: NameKey,
}

impl Row {
    fn new(item: Item) -> Self {
        let name = name_key(&item.path.file_name().unwrap_or_default().to_string_lossy());
        Self { item, name }
    }
}

fn item_of(object: Option<glib::Object>) -> Option<Item> {
    Some(object?.downcast::<glib::BoxedAnyObject>().ok()?.borrow::<Row>().item.clone())
}

fn sorter(compare: impl Fn(&Row, &Row) -> Ordering + 'static) -> gtk::CustomSorter {
    gtk::CustomSorter::new(move |a, b| {
        let row = |o: &glib::Object| o.downcast_ref::<glib::BoxedAnyObject>().unwrap().clone();
        compare(&row(a).borrow(), &row(b).borrow()).into()
    })
}

fn button(icon: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder().icon_name(icon).tooltip_text(tooltip).build()
}

fn item_at(archive: &Archive, path: &Path) -> Option<Item> {
    archive.children(path.parent()?).into_iter().find(|i| i.path == path)
}

fn exists(archive: &Archive, path: &Path) -> bool {
    path.as_os_str().is_empty() || item_at(archive, path).is_some()
}

/// An empty path bar built like the one in Nautilus, and the box for its buttons.
fn path_bar() -> (gtk::Box, gtk::Box) {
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
    fn new(shared: &Rc<Shared>) -> Rc<Self> {
        let items = gio::ListStore::new::<glib::BoxedAnyObject>();
        let view = gtk::ColumnView::builder().enable_rubberband(true).build();
        // Folders stay first when the order of a column is reversed.
        let order = gtk::MultiSorter::new();
        order.append(sorter(|a, b| (a.item.kind != Kind::Dir).cmp(&(b.item.kind != Kind::Dir))));
        order.append(view.sorter().unwrap());
        let selection = gtk::MultiSelection::new(Some(gtk::SortListModel::new(Some(items.clone()), Some(order))));
        view.set_model(Some(&selection));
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
            view: view.clone(),
            jobs,
            up,
            extract,
            archive: RefCell::default(),
            dir: RefCell::default(),
            back: RefCell::default(),
            forward: RefCell::default(),
            counts: RefCell::default(),
        });
        this.column(
            &view,
            "Name",
            true,
            0.0,
            |_, a, b| a.name.cmp(&b.name),
            |_, i| i.path.file_name().unwrap_or_default().to_string_lossy().into(),
        );
        view.sort_by_column(view.columns().item(0).and_downcast_ref(), gtk::SortType::Ascending);
        this.column(
            &view,
            "Size",
            false,
            0.0,
            |w, a, b| w.size(&a.item).cmp(&w.size(&b.item)),
            |w, i| match (&i.kind, i.size) {
                (Kind::File, Some(size)) => glib::format_size(size).into(),
                (Kind::Dir, _) => match w.size(i) {
                    1 => "1 item".into(),
                    n => format!("{n} items"),
                },
                _ => String::new(),
            },
        );
        this.column(
            &view,
            "Modified",
            false,
            1.0,
            |_, a, b| a.item.mtime.cmp(&b.item.mtime),
            |_, i| {
                let unix = i.mtime.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
                let Ok(time) = glib::DateTime::from_unix_local(unix) else { return String::new() };
                let relative = glib::DateTime::now_local().ok().and_then(|now| relative_date(&time, &now));
                relative.or_else(|| Some(time.format("%x %H:%M").ok()?.into())).unwrap_or_default()
            },
        );
        let (w, v) = (Rc::downgrade(&this), view.downgrade());
        let zoom = move || {
            let (Some(w), Some(view)) = (w.upgrade(), v.upgrade()) else { return };
            let level = zoom_level(&w.shared.app);
            for (n, class) in ZOOM_CLASSES.iter().enumerate() {
                if n == level {
                    view.add_css_class(class);
                } else {
                    view.remove_css_class(class);
                }
            }
        };
        zoom();
        shared.app.connect_action_state_changed(Some(ZOOM_LEVEL), move |_, _, _| zoom());
        // GTK would keep the row at the top in view, wherever it moves to.
        let v = view.downgrade();
        view.sorter().unwrap().connect_changed(move |_, _| {
            if let Some(view) = v.upgrade().filter(|v| v.model().is_some_and(|m| m.n_items() > 0)) {
                view.scroll_to(0, None, gtk::ListScrollFlags::NONE, None);
            }
        });
        let w = Rc::downgrade(&this);
        view.connect_activate(move |_, n| {
            let Some(w) = w.upgrade() else { return };
            match item_of(w.selection.item(n)) {
                Some(i) if i.kind == Kind::Dir => w.show(i.path),
                Some(i) if i.kind == Kind::File => _ = glib::spawn_future_local(w.launch(i.path)),
                _ => {}
            }
        });
        this.connect_path(&cancel);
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

    fn column(
        self: &Rc<Self>,
        view: &gtk::ColumnView,
        title: &str,
        main: bool,
        xalign: f32,
        compare: fn(&Self, &Row, &Row) -> Ordering,
        text: fn(&Self, &Item) -> String,
    ) {
        let factory = gtk::SignalListItemFactory::new();
        let this = Rc::downgrade(self);
        factory.connect_setup(move |_, cell| {
            let Some(this) = this.upgrade() else { return };
            let cell = cell.downcast_ref::<gtk::ListItem>().unwrap();
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let label =
                gtk::Label::builder().xalign(0.0).hexpand(!main).ellipsize(gtk::pango::EllipsizeMode::Middle).build();
            if main {
                row.append(&gtk::Image::new());
            } else {
                label.add_css_class("secondary");
            }
            row.append(&label);
            this.add_drag(&row, cell, main);
            cell.set_child(Some(&row));
        });
        let this = Rc::downgrade(self);
        factory.connect_bind(move |_, cell| {
            let Some(this) = this.upgrade() else { return };
            let cell = cell.downcast_ref::<gtk::ListItem>().unwrap();
            let (Some(item), Some(row)) = (item_of(cell.item()), cell.child()) else { return };
            if let Some(image) = row.first_child().and_downcast::<gtk::Image>() {
                let mime = if item.kind == Kind::Dir {
                    "inode/directory".into()
                } else {
                    gio::content_type_guess(Some(&item.path), None::<&[u8]>).0
                };
                image.set_from_gicon(&gio::content_type_get_icon(&mime));
            }
            let label = row.last_child().and_downcast::<gtk::Label>().unwrap();
            label.set_xalign(xalign);
            label.set_label(&text(&this, &item));
        });
        let this = Rc::downgrade(self);
        view.append_column(
            &gtk::ColumnViewColumn::builder()
                .title(title)
                .factory(&factory)
                .sorter(&sorter(move |a, b| this.upgrade().map_or(Ordering::Equal, |w| compare(&w, a, b))))
                .expand(main)
                .resizable(true)
                .build(),
        );
    }

    /// The size of a file, or how many items a folder in the list holds.
    fn size(&self, item: &Item) -> u64 {
        match item.kind {
            Kind::Dir => self.counts.borrow().get(&item.path).copied().unwrap_or(0),
            _ => item.size.unwrap_or(0),
        }
    }

    fn selected_items(&self) -> impl Iterator<Item = Item> {
        let set = self.selection.selection();
        (0..set.size()).filter_map(move |n| item_of(self.selection.item(set.nth(n as u32))))
    }

    fn selected(&self) -> Vec<PathBuf> {
        self.selected_items().map(|i| i.path).collect()
    }

    /// Drags out the selection from anywhere in a selected row, and from the icon and name (in the `main` column) of
    /// other rows. Drags from elsewhere select.
    fn add_drag(self: &Rc<Self>, widget: &gtk::Box, cell: &gtk::ListItem, main: bool) {
        let source = gtk::DragSource::builder().actions(gdk::DragAction::COPY).build();
        let (view, c) = (self.view.downgrade(), cell.downgrade());
        source.connect_begin(move |source, sequence| {
            let Some(view) = view.upgrade() else { return };
            let on_name = || {
                let (row, (x, _)) = (source.widget()?, source.point(sequence)?);
                let (icon, name) = (row.first_child()?.compute_bounds(&row)?, row.last_child()?.compute_bounds(&row)?);
                let area = icon.union(&name);
                let margin = 6.0;
                Some((area.x() - margin..area.x() + area.width() + margin).contains(&(x as f32)))
            };
            if c.upgrade().is_some_and(|c| c.is_selected()) || (main && on_name().unwrap_or(false)) {
                // GTK starts no drag just after the press, so a quick one would draw a selection rectangle instead.
                view.set_enable_rubberband(false);
            } else {
                source.set_state(gtk::EventSequenceState::Denied);
            }
        });
        let view = self.view.downgrade();
        source.connect_end(move |_, _| {
            if let Some(view) = view.upgrade() {
                view.set_enable_rubberband(true);
            }
        });
        let dragged: Dragged = Rc::default();
        let (this, cell, d) = (Rc::downgrade(self), cell.downgrade(), dragged.clone());
        source.connect_prepare(move |_, _, _| {
            let (this, cell) = (this.upgrade()?, cell.upgrade()?);
            if !cell.is_selected() {
                this.selection.select_item(cell.position(), true);
            }
            let archive = this.archive.borrow().clone()?;
            let items: Vec<Item> = this.selected_items().collect();
            let paths: Vec<PathBuf> = items.iter().map(|i| i.path.clone()).collect();
            let (payload, dir) = this.shared.publish(&archive, &paths)?;
            let files: Vec<gio::File> = paths.iter().map(|p| gio::File::for_path(dir.join(p))).collect();
            let list =
                |files: &[gio::File]| gdk::ContentProvider::for_value(&gdk::FileList::from_array(files).to_value());
            // GTK targets get the files through the document portal, which leaves out names that aren't UTF-8 and takes
            // no links: GTK would follow them, and offer nothing at all if one can't be read yet.
            let (links, others): (Vec<Item>, Vec<Item>) = items.into_iter().partition(|i| i.kind == Kind::Symlink);
            let others: Vec<PathBuf> = others.into_iter().map(|i| i.path).collect();
            let copies = if others.iter().all(|p| p.to_str().is_some()) {
                None
            } else {
                this.shared.mount.borrow().as_ref()?.publish_utf8(&dir, &others)
            };
            let offer = if links.is_empty() && copies.is_none() {
                list(&files)
            } else {
                let uris: String = files.iter().map(|f| format!("{}\r\n", f.uri())).collect();
                let uris = gdk::ContentProvider::for_bytes("text/uri-list", &glib::Bytes::from_owned(uris));
                if others.is_empty() {
                    uris
                } else {
                    let others = copies.unwrap_or_else(|| others.iter().map(|p| dir.join(p)).collect());
                    let others: Vec<gio::File> = others.iter().map(gio::File::for_path).collect();
                    Offer::new(
                        gdk::ContentProvider::new_union(&[uris, list(&others)]),
                        if links.is_empty() { String::new() } else { not_copied(&links) },
                    )
                    .upcast()
                }
            };
            *d.borrow_mut() = Some((payload, paths));
            Some(offer)
        });
        let (this, shared, d) = (Rc::downgrade(self), self.shared.clone(), dragged.clone());
        source.connect_drag_end(move |_, drag, _| {
            // Still there without a drop. After one, the target may read the files at any time.
            if let Some((payload, _)) = d.take() {
                if let Some(mount) = shared.mount.borrow().as_ref() {
                    mount.unpublish(&payload);
                }
            } else if let (Some(this), Ok(offer)) = (this.upgrade(), drag.content().downcast::<Offer>())
                && let Some(text) = offer.not_copied()
            {
                this.toast(&text);
            }
        });
        let this = Rc::downgrade(self);
        source.connect_drag_begin(move |_, drag| {
            let Some(this) = this.upgrade() else { return };
            // The window may close before the drop.
            let Some(archive) = this.archive.borrow().clone() else { return };
            let dragged = dragged.clone();
            drag.connect_drop_performed(move |_| {
                let Some((payload, paths)) = dragged.take() else { return };
                payload.set(Phase::Extracting);
                glib::spawn_future_local(this.clone().serve(archive.clone(), payload, paths, IDLE));
            });
        });
        widget.add_controller(source);
    }

    /// Opens a file with its default application. It is served read-only from the mount, so the application cannot
    /// save changes that would be lost.
    async fn launch(self: Rc<Self>, path: PathBuf) {
        let Some(archive) = self.archive.borrow().clone() else { return };
        let paths = vec![path.clone()];
        let Some((payload, dir)) = self.shared.publish(&archive, &paths) else {
            return self.toast("Opening files is unavailable");
        };
        payload.set(Phase::Extracting);
        self.shared.opened.borrow_mut().push(payload.clone());
        glib::spawn_future_local(self.clone().serve(archive, payload.clone(), paths, OPENED_IDLE));
        while payload.phase() == Phase::Extracting {
            glib::timeout_future(Duration::from_millis(50)).await;
        }
        if payload.phase() != Phase::Ready {
            return;
        }
        let file = gio::File::for_path(dir.join(&path));
        let (attribute, flags) = (gio::FILE_ATTRIBUTE_STANDARD_CONTENT_TYPE, gio::FileQueryInfoFlags::NONE);
        let info = match file.query_info_future(attribute, flags, glib::Priority::DEFAULT).await {
            Ok(info) => info,
            Err(e) => return self.toast(e.message()),
        };
        if info.content_type().is_none_or(|t| may_run(&t)) {
            let app = match file.query_default_handler_future(glib::Priority::DEFAULT).await {
                Ok(app) => app,
                Err(e) => return self.toast(e.message()),
            };
            if !self.confirm_run(&path, &app).await {
                return;
            }
            // Exactly the application that was named, even if the default has changed since.
            let context = WidgetExt::display(&self.window).app_launch_context();
            if let Err(e) = app.launch_uris_future(&[&file.uri()], Some(&context)).await {
                self.toast(e.message());
            }
            return;
        }
        let launcher = gtk::FileLauncher::new(Some(&file));
        if let Err(e) = launcher.launch_future(Some(&self.window)).await
            && !e.matches(gtk::DialogError::Dismissed)
        {
            self.toast(e.message());
        }
    }

    /// Asks whether to open the file at `path`, which `app` may run or install.
    async fn confirm_run(&self, path: &Path, app: &gio::AppInfo) -> bool {
        if !self.window.is_visible() {
            return false;
        }
        // The name comes from the archive: last, so that it can't push the warning out of view or pose as part of it.
        let body = format!(
            "{} may run this file as a program. Only open it if you trust where it came from.\n\nIf it needs other \
             files from the archive, extract it first.\n\n{}",
            app.display_name(),
            printable(&path.file_name().unwrap_or_default().to_string_lossy())
        );
        let dialog = adw::AlertDialog::builder()
            .heading("Open Program?")
            .body(body)
            .close_response("cancel")
            .default_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("open", "_Open")]);
        dialog.set_response_appearance("open", adw::ResponseAppearance::Destructive);
        dialog.choose_future(Some(&self.window)).await == "open"
    }

    /// Extracts dropped or opened files, removes them once unused for `idle`, and again if they are read later.
    async fn serve(self: Rc<Self>, archive: Rc<Archive>, payload: Arc<Payload>, paths: Vec<PathBuf>, idle: Duration) {
        let version = || std::fs::metadata(&archive.path).and_then(|m| Ok((m.len(), m.modified()?))).ok();
        let dropped = version();
        // A single file that is opened can't lack any.
        let mut warn = !self.shared.opened.borrow().iter().any(|p| Arc::ptr_eq(p, &payload));
        loop {
            let extracted = self.extract(&archive, &paths, || payload.data.clone(), Some(&payload)).await;
            payload.set(if extracted.is_some() { Phase::Ready } else { Phase::Failed });
            if extracted.is_some_and(|(_, cut_off)| cut_off) && std::mem::take(&mut warn) {
                let (this, archive) = (self.clone(), archive.clone());
                glib::spawn_future_local(async move { this.warn_cut_off(&archive.path).await });
            }
            loop {
                glib::timeout_future_seconds(2).await;
                let p = payload.clone();
                if payload.phase() == Phase::Failed {
                    return;
                }
                if gio::spawn_blocking(move || p.evict(idle)).await.unwrap_or(false) {
                    break;
                }
            }
            payload.wanted().await;
            // The target was told the old names and sizes: other contents would be cut off.
            if version() != dropped {
                return payload.set(Phase::Failed);
            }
        }
    }

    /// Connects the path bar and its entry. `cancel` closes the entry.
    fn connect_path(self: &Rc<Self>, cancel: &gtk::Button) {
        let action = |name: &str, run: fn(&Rc<Self>)| {
            let action = gio::SimpleAction::new(name, None);
            let w = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(w) = w.upgrade() {
                    run(&w);
                }
            });
            self.window.add_action(&action);
        };
        action("edit-location", |w| {
            let path = w.location().unwrap_or_else(glib::home_dir);
            w.entry.set_text(&path.to_string_lossy());
            w.header.set_visible_child_name("entry");
            w.entry.grab_focus();
        });
        action("copy-location", |w| {
            if let Some(path) = w.location() {
                w.window.clipboard().set_text(&path.to_string_lossy());
            }
        });
        action("select-all", |w| _ = w.selection.select_all());
        let w = Rc::downgrade(self);
        let update = move |entry: &gtk::Entry| {
            let Some(w) = w.upgrade() else { return };
            let same = w.location().is_some_and(|p| p.to_string_lossy() == entry.text().as_str());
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
            let base = w.location().unwrap_or_else(glib::home_dir);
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
                Some(path) => _ = glib::spawn_future_local(w.go(path)),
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

    fn close_entry(&self) {
        self.header.set_visible_child_name(if self.archive.borrow().is_some() { "path" } else { "title" });
        self.view.grab_focus();
    }

    /// The path of the archive followed by the folder shown in it.
    fn location(&self) -> Option<PathBuf> {
        Some(self.archive.borrow().as_ref()?.path.components().chain(self.dir.borrow().components()).collect())
    }

    /// Goes to a path in this archive or another one. A folder on disk opens in the file manager.
    async fn go(self: Rc<Self>, path: PathBuf) {
        let missing = || self.toast(&format!("Not found: {}", path.display()));
        let archive = self.archive.borrow().clone();
        if let Some(archive) = archive
            && let Ok(inside) = path.strip_prefix(&archive.path)
        {
            return if exists(&archive, inside) { self.reveal(inside) } else { missing() };
        }
        if path.is_dir() {
            let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(&path)));
            if let Err(e) = launcher.launch_future(Some(&self.window)).await
                && !e.matches(gtk::DialogError::Dismissed)
            {
                self.toast(e.message());
            }
            return;
        }
        match path.ancestors().find(|p| p.is_file()) {
            Some(file) => {
                let inside = path.strip_prefix(file).unwrap_or(Path::new("")).to_path_buf();
                self.open(gio::File::for_path(file), inside, None);
            }
            None => missing(),
        }
    }

    /// Shows the folder at `path` in the archive. A file is selected in its folder instead.
    fn reveal(self: &Rc<Self>, path: &Path) {
        let Some(archive) = self.archive.borrow().clone() else { return };
        let Some(parent) = path.parent().filter(|_| item_at(&archive, path).is_some_and(|i| i.kind != Kind::Dir))
        else {
            return self.show(path.into());
        };
        self.show(parent.into());
        let position =
            (0..self.selection.n_items()).find(|n| item_of(self.selection.item(*n)).is_some_and(|i| i.path == path));
        if let Some(n) = position {
            self.view.scroll_to(n, None, gtk::ListScrollFlags::SELECT | gtk::ListScrollFlags::FOCUS, None);
        }
    }

    /// Fills the path bar. It starts at the archive: folders on disk above it are not shown.
    fn show_path(self: &Rc<Self>) {
        let (Some(archive), Some(location)) = (self.archive.borrow().as_ref().map(|a| a.path.clone()), self.location())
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
                let (w, path) = (Rc::downgrade(self), path.to_path_buf());
                button.connect_clicked(move |_| {
                    if let Some(w) = w.upgrade() {
                        glib::spawn_future_local(w.go(path.clone()));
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

    /// Opens an archive at the path `inside` it. With `extract_here`, also extracts it next to itself and then closes the
    /// window; with `Some(true)`, each top-level item by itself.
    fn open(self: &Rc<Self>, file: gio::File, inside: PathBuf, extract_here: Option<bool>) {
        let Some(path) = file.path() else { return self.toast("Only local archives can be opened") };
        let this = self.clone();
        glib::spawn_future_local(async move {
            let parent = path.parent().unwrap_or(Path::new("/"));
            let mut extract_here = extract_here;
            if let (Some(archive), Some(each)) = (Archive::unlisted(&path), extract_here) {
                this.stack.set_visible_child_name("extracting");
                let extracted = this.extract_to(&archive, &[], parent, each).await;
                // Unless another archive was opened meanwhile, or is being opened.
                if this.stack.visible_child_name().as_deref() != Some("extracting") {
                    return;
                }
                if extracted {
                    return this.window.close();
                }
                extract_here = None;
            }
            this.loading.set_opacity(0.0);
            this.loading.set_fraction(0.0);
            this.stack.set_visible_child_name("loading");
            let job = Arc::new(Job::default());
            let (j, bar) = (job.clone(), this.loading.clone());
            let progress = glib::timeout_add_local(Duration::from_millis(100), move || {
                // Only tar archives have progress.
                bar.set_opacity(if j.fraction() > 0.0 { 1.0 } else { 0.0 });
                bar.set_fraction(j.fraction());
                glib::ControlFlow::Continue
            });
            let mut password = String::new();
            let opened = loop {
                let (j, p, pw) = (job.clone(), path.clone(), password.clone());
                let opened = gio::spawn_blocking(move || j.open(&p, &pw))
                    .await
                    .unwrap_or_else(|_| Err("Could not read the archive".into()));
                if !opened.as_ref().is_err_and(|e| e == WRONG_PASSWORD) {
                    break opened.map_err(Some);
                }
                match this.ask_password(&path, !password.is_empty()).await {
                    Some(p) => password = p,
                    None => break Err(None),
                }
            };
            progress.remove();
            let opened = opened.and_then(|a| {
                let missing = || Some(format!("Not found: {}", path.join(&inside).display()));
                if exists(&a, &inside) { Ok(a) } else { Err(missing()) }
            });
            match opened {
                Ok(archive) => {
                    this.extract.set_sensitive(true);
                    let archive = Rc::new(archive);
                    *this.archive.borrow_mut() = Some(archive.clone());
                    this.reveal(&inside);
                    this.back.take();
                    this.forward.take();
                    if let Some(each) = extract_here
                        && this.extract_to(&archive, &[], parent, each).await
                    {
                        // Unless another archive was opened meanwhile, or is being opened.
                        let shown = this.archive.borrow().as_ref().is_some_and(|a| Rc::ptr_eq(a, &archive));
                        if shown && this.stack.visible_child_name().as_deref() == Some("list") {
                            this.window.close();
                        }
                    }
                }
                Err(e) => {
                    this.stack.set_visible_child_name(if this.archive.borrow().is_some() { "list" } else { "empty" });
                    if let Some(e) = e {
                        this.toast(&e);
                    }
                }
            }
        });
    }

    /// Shows a folder of the archive, which the back button returns from.
    fn show(self: &Rc<Self>, dir: PathBuf) {
        if self.archive.borrow().is_none() {
            return;
        }
        let from = self.dir.replace(dir.clone());
        if from != dir {
            self.back.borrow_mut().push(from);
            self.forward.take();
        }
        self.fill(dir);
    }

    /// Goes back in the folder history, or forward with `back` false. Does nothing at its end, or while another archive
    /// opens.
    fn step(self: &Rc<Self>, back: bool) {
        if self.stack.visible_child_name().as_deref() != Some("list") {
            return;
        }
        let (source, other) = if back { (&self.back, &self.forward) } else { (&self.forward, &self.back) };
        let Some(dir) = source.borrow_mut().pop() else { return };
        other.borrow_mut().push(self.dir.replace(dir.clone()));
        self.fill(dir);
    }

    /// Lists a folder of the archive.
    fn fill(self: &Rc<Self>, dir: PathBuf) {
        let Some(archive) = self.archive.borrow().clone() else { return };
        let rows: Vec<_> = archive.children(&dir).into_iter().map(|i| glib::BoxedAnyObject::new(Row::new(i))).collect();
        // Each item counts once, however many entries are below it.
        let mut found = BTreeSet::new();
        let mut counts = HashMap::new();
        for e in &archive.entries {
            let Ok(path) = e.item.path.strip_prefix(&dir) else { continue };
            let mut parts = path.components();
            if let (Some(folder), Some(item)) = (parts.next(), parts.next())
                && found.insert((folder, item))
            {
                *counts.entry(dir.join(folder)).or_default() += 1;
            }
        }
        *self.counts.borrow_mut() = counts;
        self.items.splice(0, self.items.n_items(), &rows);
        self.selection.unselect_all();
        self.up.set_sensitive(!dir.as_os_str().is_empty());
        *self.dir.borrow_mut() = dir;
        self.show_path();
        self.stack.set_visible_child_name("list");
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::builder().title(text).use_markup(false).build());
    }

    /// Extracts `paths` (everything when empty) into `parent`: a single item as it is, several in a new folder named
    /// after the archive, or with `each` every item by itself. Returns whether it succeeded.
    async fn extract_to(&self, archive: &Archive, paths: &[PathBuf], parent: &Path, each: bool) -> bool {
        // The tools drop the `/` of absolute names.
        let depth =
            paths.first().map_or(0, |p| p.strip_prefix("/").unwrap_or(p).components().count().saturating_sub(1));
        let tmp = || parent.join(format!(".8zip-{}", glib::uuid_string_random()));
        let Some((tmp, cut_off)) = self.extract(archive, paths, tmp, None).await else { return false };
        let name = folder_name(&archive.path);
        let placed = match each {
            true => place_each(&tmp, depth, name.as_ref()).map(|p| <[_; 1]>::try_from(p).ok().map(|[p]| p)),
            false => place(&tmp, depth, name.as_ref()).map(Some),
        };
        match &placed {
            Ok(dest) => self.toast(&format!("Extracted to {}", dest.as_deref().unwrap_or(parent).display())),
            Err(e) if tmp.exists() => {
                let body = format!(
                    "The extracted files are in the hidden folder “{}”.\n\n{e}",
                    printable(&tmp.to_string_lossy())
                );
                self.warn("Could Not Move Extracted Files", &body).await;
            }
            Err(e) => {
                self.toast(&e.to_string());
                return false;
            }
        }
        if cut_off {
            self.warn_cut_off(&archive.path).await;
        }
        placed.is_ok()
    }

    /// Tells that files may be missing from the archive at `path`, until the user closes the message.
    async fn warn_cut_off(&self, path: &Path) {
        let body = format!(
            "“{}” has no end marker. It may have been cut off, so some files may be missing.",
            printable(&path.file_name().unwrap_or_default().to_string_lossy())
        );
        self.warn("Archive May Be Incomplete", &body).await;
    }

    /// Shows a message until the user closes it.
    async fn warn(&self, heading: &str, body: &str) {
        let dialog = adw::AlertDialog::builder().heading(heading).body(body).build();
        dialog.add_response("close", "_Close");
        // After a drag the window may be closed already: then the dialog gets one of its own.
        let _hold = self.shared.app.hold();
        dialog.choose_future(self.window.is_visible().then_some(&self.window)).await;
    }

    /// Asks whether to keep what was extracted from the archive at `path`, although that failed with `error`.
    async fn confirm_keep(&self, path: &Path, error: &str) -> bool {
        if !self.window.is_visible() {
            return false;
        }
        // The error can hold names from the archive: last, so that they can't push the warning out of view.
        let error: Vec<String> = error.lines().map(printable).collect();
        let body = format!(
            "“{}” could not be extracted completely. Some files may be missing or corrupt.\n\n{}",
            printable(&path.file_name().unwrap_or_default().to_string_lossy()),
            error.join("\n")
        );
        let dialog = adw::AlertDialog::builder()
            .heading("Keep Extracted Files?")
            .body(body)
            .close_response("delete")
            .default_response("delete")
            .build();
        dialog.add_responses(&[("delete", "_Delete"), ("keep", "_Keep")]);
        dialog.choose_future(Some(&self.window)).await == "keep"
    }

    /// Asks for the password of the archive at `path`. `None` when cancelled or the window is closed.
    async fn ask_password(&self, path: &Path, wrong: bool) -> Option<String> {
        if !self.window.is_visible() {
            return None;
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let body = if wrong {
            format!("The password is wrong, or “{name}” is damaged.")
        } else {
            format!("“{name}” is encrypted.")
        };
        let entry = gtk::PasswordEntry::builder().show_peek_icon(true).activates_default(true).build();
        let dialog = adw::AlertDialog::builder()
            .heading("Enter Password")
            .body(body)
            .extra_child(&entry)
            .close_response("cancel")
            .default_response("unlock")
            .focus_widget(&entry)
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("unlock", "_Unlock")]);
        dialog.set_response_appearance("unlock", adw::ResponseAppearance::Suggested);
        (dialog.choose_future(Some(&self.window)).await == "unlock").then(|| entry.text().into())
    }

    /// Extracts `paths` (everything when empty) into the new directory `dest` names, asking for a password when one is
    /// needed. `dest` is called after the prompt, as a name may be taken meanwhile. Returns the directory on success, and
    /// whether the archive may be cut off.
    /// `payload`, when given, holds `dest` and serves each file once it is extracted.
    async fn extract(
        &self,
        archive: &Archive,
        paths: &[PathBuf],
        dest: impl Fn() -> PathBuf,
        payload: Option<&Arc<Payload>>,
    ) -> Option<(PathBuf, bool)> {
        let entries = archive.below(paths);
        let encrypted = entries.iter().any(|e| e.encrypted);
        let entries = Arc::new(entries);
        let mut password = archive.password.borrow().clone();
        let mut wrong = false;
        loop {
            if wrong || encrypted && password.is_empty() {
                match self.ask_password(&archive.path, wrong).await {
                    Some(p) => password = p,
                    None => return None,
                }
            }
            let dest = dest();
            match self.run(archive, paths, entries.clone(), &dest, &password, payload).await {
                Ok(cut_off) => {
                    *archive.password.borrow_mut() = password;
                    return Some((dest, cut_off));
                }
                Err(Some(e)) if e == WRONG_PASSWORD => wrong = true,
                Err(e) => {
                    if let Some(e) = e {
                        self.toast(&e);
                    }
                    return None;
                }
            }
        }
    }

    /// Runs one extraction and shows its progress. When it fails, the user may keep what was extracted, which counts as
    /// success. The error is `None` when there is nothing left to tell the user. Returns whether the archive may be cut off.
    async fn run(
        &self,
        archive: &Archive,
        paths: &[PathBuf],
        entries: Arc<Vec<Entry>>,
        dest: &Path,
        password: &str,
        payload: Option<&Arc<Payload>>,
    ) -> Result<bool, Option<String>> {
        let mut job = payload.cloned().map_or_else(Job::keeping, Job::serving);
        job.listed = entries.clone();
        let job = Arc::new(job);
        let path = archive.path.clone();
        let what = match paths {
            [] => path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            [one] => one.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            many => format!("{} items", many.len()),
        };
        let label = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::Middle).build();
        let bar = gtk::ProgressBar::new();
        let text = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).hexpand(true).build();
        text.append(&label);
        text.append(&bar);
        let cancel = gtk::Button::builder()
            .icon_name("process-stop-symbolic")
            .tooltip_text("Cancel")
            .css_classes(["flat"])
            .valign(gtk::Align::Center)
            .build();
        let row =
            gtk::Box::builder().spacing(12).margin_start(12).margin_end(12).margin_top(8).margin_bottom(8).build();
        row.append(&text);
        row.append(&cancel);
        self.jobs.append(&row);
        let j = job.clone();
        cancel.connect_clicked(move |_| j.cancel());

        self.shared.running.set(self.shared.running.get() + 1);
        let (worker, to, password) = (job.clone(), dest.to_owned(), password.to_owned());
        // 7zz can't select every name, so don't list them when extracting everything. A drop target needs them, and for
        // tar archives the list leaves out device nodes.
        let everything = paths.is_empty() && payload.is_none() && !is_tar(&archive.path);
        std::thread::spawn(move || {
            let selected = if everything { &[][..] } else { &entries[..] };
            worker.extract(&path, selected, &to, &password)
        });
        let result = loop {
            if let Some(result) = job.result() {
                break result;
            }
            let left = job.eta().map_or("estimating time left".into(), |t| format!("{} left", duration(t)));
            label.set_label(&format!("Extracting {what} — {:.0}%, {left}", job.fraction() * 100.0));
            bar.set_fraction(job.fraction());
            glib::timeout_future(Duration::from_millis(100)).await;
        };
        self.jobs.remove(&row);
        let mut result = result.map_err(|e| (!job.is_cancelled()).then_some(e));
        if let Err(error) = &result
            && job.partial()
        {
            // Without an error it was cancelled just after it failed.
            let keep = match error {
                Some(e) => self.confirm_keep(&archive.path, e).await,
                None => false,
            };
            result = if keep {
                Ok(())
            } else {
                let dest = dest.to_owned();
                let _ = gio::spawn_blocking(move || remove_tree(&dest)).await;
                Err(None)
            };
        }
        self.shared.running.set(self.shared.running.get() - 1);
        if let [first, rest @ ..] = &job.missing()[..] {
            let more = if rest.is_empty() { String::new() } else { format!(" and {} more", rest.len()) };
            self.toast(&format!(
                "Not extracted: “{}”{more}. The name has a line break.",
                printable(&first.to_string_lossy())
            ));
        }
        result.map(|()| job.cut_off())
    }
}

/// The main menu: the icon size buttons, as in the view menu of Nautilus.
fn main_menu() -> gtk::PopoverMenu {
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
fn zoom_level(app: &adw::Application) -> usize {
    let level = app.action_state(ZOOM_LEVEL).and_then(|s| s.get::<i32>()).unwrap_or(ZOOM_STANDARD);
    level.clamp(0, ZOOM_CLASSES.len() as i32 - 1) as usize
}

/// The zoom level and the actions that change it, with the keys of Nautilus.
fn add_zoom_actions(app: &adw::Application) {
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

/// How long ago `time` was, worded as in Nautilus. `None` for the future.
fn relative_date(time: &glib::DateTime, now: &glib::DateTime) -> Option<String> {
    let day = |t: &glib::DateTime| {
        let midnight = glib::DateTime::from_utc(t.year(), t.month(), t.day_of_month(), 0, 0, 0.0).ok()?;
        Some(midnight.to_unix() / 86400)
    };
    let ago = |n: i64, unit: &str| if n == 1 { format!("Last {unit}") } else { format!("{n} {unit}s ago") };
    Some(match day(now)? - day(time)? {
        0 => time.format("Today, %H:%M").ok()?.into(),
        1 => time.format("Yesterday, %H:%M").ok()?.into(),
        n @ 2..7 => ago(n, "day"),
        n @ 7..31 => ago(n / 7, "week"),
        n @ 31..365 => ago(n * 10 / 304, "month"),
        n @ 365.. => ago((n * 100 / 36525).max(1), "year"),
        _ => return None,
    })
}

fn duration(t: Duration) -> String {
    match t.as_secs() {
        s @ 0..60 => format!("{} s", s + 1),
        s @ 60..3600 => format!("{} min {} s", s / 60, s % 60),
        s => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

fn main() -> glib::ExitCode {
    let app = adw::Application::new(Some(APP_ID), gio::ApplicationFlags::HANDLES_OPEN);
    let shared = Rc::new(Shared {
        app: app.clone(),
        mount: RefCell::default(),
        drags: Cell::default(),
        running: Cell::default(),
        opened: RefCell::default(),
    });
    let s = shared.clone();
    let error = Rc::new(RefCell::new(None));
    let e = error.clone();
    app.connect_startup(move |app| {
        app.set_accels_for_action("win.edit-location", &["<Control>l"]);
        app.set_accels_for_action("win.back", &["<Alt>Left"]);
        app.set_accels_for_action("win.forward", &["<Alt>Right"]);
        *e.borrow_mut() = s.mount().err();
        let css = gtk::CssProvider::new();
        css.load_from_string(include_str!("style.css"));
        let display = gdk::Display::default().expect("GTK has a display");
        gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        add_zoom_actions(app);
    });
    let s = shared.clone();
    let present = move |file: Option<&gio::File>, extract_here: Option<bool>| {
        let w = Window::new(&s);
        if let Some(e) = &*error.borrow() {
            w.toast(e);
        }
        if let Some(file) = file {
            w.open(file.clone(), PathBuf::new(), extract_here);
        }
        w.window.present();
    };
    let p = present.clone();
    app.connect_activate(move |_| p(None, None));
    app.connect_open(move |_, files, hint| {
        let extract_here = [EXTRACT_HERE, EXTRACT_ALL_HERE].iter().position(|h| hint == *h).map(|i| i == 1);
        files.iter().for_each(|f| present(Some(f), extract_here));
    });
    for (name, short, text) in [
        (EXTRACT_HERE, b'x', "Extract an archive next to itself: one item as it is, several in a new folder"),
        (EXTRACT_ALL_HERE, b'X', "Extract every item of an archive next to the archive, with no new folder"),
    ] {
        let short = glib::Char::from(short);
        app.add_main_option(name, short, glib::OptionFlags::NONE, glib::OptionArg::Filename, text, Some("ARCHIVE"));
    }
    app.connect_handle_local_options(|app, options| {
        let Some((hint, path)) = [EXTRACT_HERE, EXTRACT_ALL_HERE]
            .into_iter()
            .find_map(|h| options.lookup::<PathBuf>(h).ok().flatten().map(|p| (h, p)))
        else {
            return ControlFlow::Continue(());
        };
        if let Err(e) = app.register(gio::Cancellable::NONE) {
            eprintln!("{e}");
            return ControlFlow::Break(glib::ExitCode::FAILURE);
        }
        // The window this opens keeps the application running.
        app.open(&[gio::File::for_path(path)], hint);
        ControlFlow::Break(glib::ExitCode::SUCCESS)
    });
    let code = app.run();
    if shared.mount.take().is_some() {
        let _ = remove_tree(&Shared::cache());
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names() {
        for (archive, name) in [
            ("a.7z", "a"),
            ("a.7z.001", "a"),
            ("a.b.ZIP.001", "a.b"),
            ("a.tar.gz.001", "a"),
            ("a.tgz.001", "a"),
            ("a.b.001", "a.b"),
            (".zip", "archive"),
        ] {
            assert_eq!(folder_name(Path::new(archive)), name, "{archive}");
        }
    }

    #[test]
    fn relative_dates() {
        let date = |s| glib::DateTime::from_iso8601(s, Some(&glib::TimeZone::utc())).unwrap();
        let now = date("2026-03-15T12:00:00Z");
        for (time, text) in [
            ("2026-03-15T00:05:00Z", Some("Today, 00:05")),
            ("2026-03-14T23:55:00Z", Some("Yesterday, 23:55")),
            ("2026-03-09T12:00:00Z", Some("6 days ago")),
            ("2026-03-08T12:00:00Z", Some("Last week")),
            ("2026-03-01T12:00:00Z", Some("2 weeks ago")),
            ("2026-02-12T12:00:00Z", Some("Last month")),
            ("2025-09-10T12:00:00Z", Some("6 months ago")),
            ("2025-03-15T12:00:00Z", Some("Last year")),
            ("2016-01-01T12:00:00Z", Some("10 years ago")),
            ("2026-03-16T00:00:00Z", None),
        ] {
            assert_eq!(relative_date(&date(time), &now).as_deref(), text, "{time}");
        }
    }

    #[test]
    fn names_sort_as_in_nautilus() {
        let sorted = ["file1", "file2", "file10", "file100", "zebra", ".file2", ".file10", "#1"];
        let mut names = sorted;
        names.sort();
        names.sort_by_key(|n| name_key(n));
        assert_eq!(names, sorted);
    }

    #[test]
    fn links_not_copied() {
        let link = |n: &str| Item {
            path: Path::new("d").join(n),
            kind: Kind::Symlink,
            size: None,
            mtime: std::time::SystemTime::now(),
            executable: false,
        };
        let links: Vec<Item> = ["a", "b", "c", "d"].map(link).into();
        assert_eq!(not_copied(&links[..1]), "1 link not copied: a");
        assert_eq!(not_copied(&links[..3]), "3 links not copied: a, b, c");
        assert_eq!(not_copied(&links), "4 links not copied: a, b, c, …");
    }

    #[test]
    fn printable_names() {
        assert_eq!(printable("naïve שלום [x] 日本.exe"), "naïve שלום [x] 日本.exe");
        assert_eq!(printable("holiday-\u{202e}gpj.nur"), "holiday-\u{fffd}gpj.nur");
        for c in "\n\r\t\u{7f}\u{85}\u{61c}\u{200e}\u{200f}\u{2028}\u{2029}\u{202a}\u{202e}\u{2066}\u{2069}".chars() {
            assert_eq!(printable(&format!("a{c}b")), "a\u{fffd}b", "{c:?}");
        }
    }
}
