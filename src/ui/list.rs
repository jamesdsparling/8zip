//! The list of the folder shown: its model, columns, cells, sorting, zoom and selection.

use super::{
    cell::NameCell,
    entry::Entry,
    keys::{add_list_keys, is_hidden},
    menu::{SHOW_HIDDEN, ZOOM_CLASSES, ZOOM_LEVEL, show_hidden, zoom_level},
    pane::Pane,
    properties::{grouped, ls_mode, ratio_text},
};
use adw::prelude::*;
use eightzip::{
    archive,
    lazyfs::{Item, Kind},
};
use gtk::{gdk, gio, glib};
use std::{
    cell::RefCell,
    cmp::Ordering,
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    rc::Rc,
};

pub(super) fn item_of(object: Option<glib::Object>) -> Option<Item> {
    Some(object?.downcast::<Entry>().ok()?.item().clone())
}

/// `compare`, with ties broken by name, as Nautilus breaks them by path (`nautilus_file_compare_for_sort` in
/// `nautilus-file.c`): the order then never depends on the order before, the archive's or another column's.
fn by_then_name(compare: fn(&Entry, &Entry) -> Ordering, a: &Entry, b: &Entry) -> Ordering {
    compare(a, b).then_with(|| a.name_key().cmp(b.name_key()))
}

fn sorter(compare: fn(&Entry, &Entry) -> Ordering) -> gtk::Sorter {
    gtk::CustomSorter::new(move |a, b| {
        by_then_name(compare, a.downcast_ref().unwrap(), b.downcast_ref().unwrap()).into()
    })
    .upcast()
}

/// The model of the list, the filter that hides hidden files unless `app` shows them, the selection of the sorted and
/// filtered rows, with folders first, and the view.
pub(super) fn list(
    app: &adw::Application,
) -> (gio::ListStore, gtk::CustomFilter, gtk::MultiSelection, gtk::ColumnView) {
    let items = gio::ListStore::new::<Entry>();
    let a = app.downgrade();
    let filter = gtk::CustomFilter::new(move |e| {
        a.upgrade().is_some_and(|a| show_hidden(&a)) || !is_hidden(&e.downcast_ref::<Entry>().unwrap().name())
    });
    let shown = gtk::FilterListModel::new(Some(items.clone()), Some(filter.clone()));
    let view = gtk::ColumnView::builder().enable_rubberband(true).build();
    // Folders stay first when the order of a column is reversed.
    let order = gtk::MultiSorter::new();
    let folders = gtk::NumericSorter::new(Some(gtk::PropertyExpression::new(
        Entry::static_type(),
        gtk::Expression::NONE,
        "is-dir",
    )));
    folders.set_sort_order(gtk::SortType::Descending);
    order.append(folders);
    order.append(view.sorter().unwrap());
    let selection = gtk::MultiSelection::new(Some(gtk::SortListModel::new(Some(shown), Some(order))));
    view.set_model(Some(&selection));
    (items, filter, selection, view)
}

/// The setting, and the application action that holds it, for the columns shown besides Name: the `id`s of `COLUMNS`.
pub(super) const VISIBLE_COLUMNS: &str = "visible-columns";

/// A column that can be hidden.
struct Column {
    /// Its name in `VISIBLE_COLUMNS`.
    id: &'static str,
    title: &'static str,
    xalign: f32,
    compare: fn(&Entry, &Entry) -> Ordering,
    text: fn(&Entry) -> String,
}

/// The columns besides Name, in their order.
const COLUMNS: [Column; 10] = [
    Column { id: "size", title: "Size", xalign: 0.0, compare: |a, b| a.size().cmp(&b.size()), text: size_text },
    Column {
        id: "packed-size",
        title: "Packed Size",
        xalign: 0.0,
        compare: |a, b| a.details().packed.cmp(&b.details().packed),
        text: |e| {
            e.details()
                .packed
                .filter(|_| e.item().kind == Kind::File)
                .map(glib::format_size)
                .map(Into::into)
                .unwrap_or_default()
        },
    },
    Column {
        id: "ratio",
        title: "Ratio",
        xalign: 0.0,
        compare: |a, b| ratio(a).partial_cmp(&ratio(b)).unwrap_or(Ordering::Equal),
        text: |e| ratio(e).and_then(|_| ratio_text(e.details().packed?, e.item().size?)).unwrap_or_default(),
    },
    Column {
        id: "type",
        title: "Type",
        xalign: 0.0,
        compare: |a, b| a.type_text().cmp(b.type_text()),
        text: |e| e.type_text().into(),
    },
    Column {
        id: "owner",
        title: "Owner",
        xalign: 0.0,
        compare: |a, b| a.details().user.cmp(&b.details().user),
        text: |e| e.details().user.as_deref().unwrap_or_default().into(),
    },
    Column {
        id: "group",
        title: "Group",
        xalign: 0.0,
        compare: |a, b| a.details().group.cmp(&b.details().group),
        text: |e| e.details().group.as_deref().unwrap_or_default().into(),
    },
    Column {
        id: "permissions",
        title: "Permissions",
        xalign: 0.0,
        compare: |a, b| a.details().mode.cmp(&b.details().mode),
        text: |e| e.details().mode.map(|m| ls_mode(m, &e.item().kind)).unwrap_or_default(),
    },
    Column {
        id: "method",
        title: "Method",
        xalign: 0.0,
        compare: |a, b| a.details().method.cmp(&b.details().method),
        text: |e| e.details().method.as_deref().unwrap_or_default().into(),
    },
    Column {
        id: "crc",
        title: "CRC",
        xalign: 0.0,
        compare: |a, b| a.details().crc.cmp(&b.details().crc),
        text: |e| e.details().crc.map(|c| format!("{c:08X}")).unwrap_or_default(),
    },
    Column {
        id: "modified",
        title: "Modified",
        xalign: 1.0,
        compare: |a, b| a.item().mtime.cmp(&b.item().mtime),
        text: modified_text,
    },
];

/// The columns shown by default, as in Nautilus.
pub(super) const DEFAULT_COLUMNS: [&str; 2] = ["size", "modified"];

fn size_text(e: &Entry) -> String {
    match (&e.item().kind, e.item().size) {
        (Kind::File, Some(size)) => glib::format_size(size).into(),
        (Kind::Dir, _) => match e.size() {
            1 => "1 item".into(),
            n => format!("{} items", grouped(n)),
        },
        _ => String::new(),
    }
}

/// What the floating bar says of the selected entries, worded as in Nautilus (`nautilus_files_view_display_selection_info`
/// in `nautilus-files-view.c`): its primary and details labels, the details empty when they have no text. `None` when
/// nothing is selected.
pub(super) fn selection_status(selected: &[Entry]) -> Option<(String, String)> {
    let plural = |n: usize, one: &str, many: &str| format!("{} {}", grouped(n as u64), if n == 1 { one } else { many });
    let (folders, others): (Vec<_>, Vec<_>) = selected.iter().partition(|e| e.item().kind == Kind::Dir);
    let first = || format!("“{}” selected", selected[0].name());
    let folder_items: usize = folders.iter().map(|e| e.size() as usize).sum();
    let sizes: Vec<_> = others.iter().filter_map(|e| e.item().size).collect();
    let size = (!sizes.is_empty()).then(|| format!("({})", glib::format_size(sizes.iter().sum())));
    let (folder_count, folder_details) = match folders.len() {
        1 => (
            if others.is_empty() { first() } else { plural(1, "folder selected", "") },
            format!("(containing {})", plural(folder_items, "item", "items")),
        ),
        n => (
            plural(n, "folder selected", "folders selected"),
            format!("(containing a total of {})", plural(folder_items, "item", "items")),
        ),
    };
    let other_count = match (folders.len(), others.len()) {
        (0, 1) => first(),
        (0, n) => plural(n, "item selected", "items selected"),
        (_, n) => plural(n, "other item selected", "other items selected"),
    };
    match (folders.len(), others.len()) {
        (0, 0) => None,
        (0, _) => Some((other_count, size.unwrap_or_default())),
        (_, 0) => Some((folder_count, folder_details)),
        _ => {
            let others = match size {
                Some(size) => format!("{other_count} {size}"),
                None => other_count,
            };
            Some((format!("{folder_count} {folder_details}, {others}"), String::new()))
        }
    }
}

fn modified_text(e: &Entry) -> String {
    let Ok(time) = glib::DateTime::from_unix_local(e.mtime()) else { return String::new() };
    let relative = glib::DateTime::now_local().ok().and_then(|now| relative_date(&time, &now));
    relative.or_else(|| Some(time.format("%x %H:%M").ok()?.into())).unwrap_or_default()
}

/// The packed size of a file as a share of its size.
fn ratio(e: &Entry) -> Option<f64> {
    let (packed, size) = (e.details().packed?, e.item().size.filter(|&s| s > 0)?);
    (e.item().kind == Kind::File).then(|| packed as f64 / size as f64)
}

/// The id of the Name column.
const NAME: &str = "name";

/// The window action of the sort options of the main menu (see `Pane::add_sort_action`).
const SORT: &str = "sort";

/// The state of `SORT`: the id of the column that orders `view` and whether its order is reversed.
fn sort_state(view: &gtk::ColumnView) -> glib::Variant {
    let sorter = view.sorter().and_downcast::<gtk::ColumnViewSorter>();
    let primary = sorter.as_ref().and_then(|s| s.primary_sort_column());
    let id = primary.and_then(|c| c.id()).map_or_else(String::new, Into::into);
    let reversed = sorter.is_some_and(|s| s.primary_sort_order() == gtk::SortType::Descending);
    (id, reversed).to_variant()
}

/// The ids of the columns shown besides Name.
pub(super) fn visible_columns(app: &adw::Application) -> Vec<String> {
    app.action_state(VISIBLE_COLUMNS).and_then(|s| s.get()).unwrap_or_else(|| DEFAULT_COLUMNS.map(Into::into).into())
}

impl Pane {
    /// Adds the columns and the keys of the list, and follows the zoom level, hidden files, the visible columns and the
    /// activation of rows.
    pub(super) fn connect_list(self: &Rc<Self>) {
        let view = self.view.clone();
        // As in Nautilus, right-clicking a header offers the dialog that chooses the columns.
        let menu = gio::Menu::new();
        menu.append(Some("_Visible Columns…"), Some("list.visible-columns"));
        let name = self.column("Name", true, 0.0, sorter(|a, b| a.name_key().cmp(b.name_key())), |e| e.name(), &menu);
        // The ids name the columns in the state of the sort action.
        name.set_id(Some(NAME));
        view.sort_by_column(Some(&name), gtk::SortType::Ascending);
        let columns: Vec<_> = COLUMNS
            .iter()
            .map(|c| {
                let column = self.column(c.title, false, c.xalign, sorter(c.compare), c.text, &menu);
                column.set_id(Some(c.id));
                (c.id, column.downgrade())
            })
            .collect();
        let v = view.downgrade();
        let name = name.downgrade();
        let show = move |app: &adw::Application| {
            let ids = visible_columns(app);
            for (id, column) in &columns {
                if let Some(column) = column.upgrade() {
                    column.set_visible(ids.iter().any(|i| i == id));
                }
            }
            // A hidden column no longer orders the list.
            let Some(view) = v.upgrade() else { return };
            let primary = view.sorter().and_downcast::<gtk::ColumnViewSorter>().and_then(|s| s.primary_sort_column());
            if primary.is_none_or(|c| !c.is_visible()) {
                view.sort_by_column(name.upgrade().as_ref(), gtk::SortType::Ascending);
            }
        };
        show(&self.shared.app);
        let columns = self.shared.app.connect_action_state_changed(Some(VISIBLE_COLUMNS), move |app, _, _| show(app));
        let choose = gio::SimpleAction::new("visible-columns", None);
        choose.connect_activate(glib::clone!(
            #[weak(rename_to = p)]
            self,
            move |_, _| p.choose_columns()
        ));
        let actions = gio::SimpleActionGroup::new();
        actions.add_action(&choose);
        view.insert_action_group("list", Some(&actions));
        let v = view.downgrade();
        let zoom = move |app: &adw::Application| {
            let Some(view) = v.upgrade() else { return };
            let level = zoom_level(app);
            for (n, class) in ZOOM_CLASSES.iter().enumerate() {
                if n == level {
                    view.add_css_class(class);
                } else {
                    view.remove_css_class(class);
                }
            }
        };
        zoom(&self.shared.app);
        let zoom = self.shared.app.connect_action_state_changed(Some(ZOOM_LEVEL), move |app, _, _| zoom(app));
        let p = Rc::downgrade(self);
        let hidden = self.shared.app.connect_action_state_changed(Some(SHOW_HIDDEN), move |_, _, _| {
            if let Some(p) = p.upgrade() {
                p.recount();
                p.filter.changed(gtk::FilterChange::Different);
            }
        });
        // The application outlives the window: its handlers go when the window closes.
        let app = self.shared.app.clone();
        let handlers = RefCell::new(vec![columns, zoom, hidden]);
        self.window.connect_unrealize(move |_| {
            for handler in handlers.take() {
                app.disconnect(handler);
            }
        });
        self.add_sort_action();
        add_list_keys(&view);
        self.add_space_key();
        self.add_context_menus();
        self.add_background_click();
        // As in Nautilus, the first selected row stays in view wherever it moves to; without a selection the list starts
        // at the top. GTK would keep the row at the top in view instead. The list is sorted again before this runs: the
        // sorter of its model was connected first, in `list`.
        let v = view.downgrade();
        let s = self.selection.downgrade();
        view.sorter().unwrap().connect_changed(move |_, _| {
            let (Some(view), Some(selection)) = (v.upgrade(), s.upgrade()) else { return };
            if selection.n_items() > 0 {
                let first = selection.selection().minimum();
                let row = if first < selection.n_items() { first } else { 0 };
                view.scroll_to(row, None, gtk::ListScrollFlags::NONE, None);
            }
        });
        // As in Nautilus, a row of the selection opens the whole selection.
        view.connect_activate(glib::clone!(
            #[weak(rename_to = p)]
            self,
            move |_, n| match p.selection.is_selected(n) {
                true => p.open_selection(),
                false => p.open_items(item_of(p.selection.item(n)).into_iter().collect()),
            }
        ));
    }

    /// The window action `SORT` of the sort options of the main menu (see menu.ui). Its state is the column that orders
    /// the list and whether the order is reversed, as `view.sort` in Nautilus (`real_get_sort_state` and
    /// `real_set_sort_state` in `nautilus-list-view.c`): choosing an option sorts by that column, even a hidden one, and
    /// clicking a header changes the option checked.
    fn add_sort_action(self: &Rc<Self>) {
        let view = &self.view;
        let action =
            gio::SimpleAction::new_stateful(SORT, Some(glib::VariantTy::new("(sb)").unwrap()), &sort_state(view));
        let v = view.downgrade();
        action.connect_change_state(move |_, state| {
            let (Some(view), Some((id, reversed))) = (v.upgrade(), state.and_then(|s| s.get::<(String, bool)>()))
            else {
                return;
            };
            let columns = view.columns();
            let column = (0..columns.n_items())
                .filter_map(|n| columns.item(n).and_downcast::<gtk::ColumnViewColumn>())
                .find(|c| c.id().is_some_and(|i| i == id));
            let Some(column) = column else { return };
            let order = if reversed { gtk::SortType::Descending } else { gtk::SortType::Ascending };
            // Clearing it first leaves the arrow on one header only, as in Nautilus (`real_set_sort_state`). That drops
            // the earlier columns as later keys, which changes nothing: each column breaks its ties by name.
            view.sort_by_column(None, gtk::SortType::Ascending);
            view.sort_by_column(Some(&column), order);
        });
        let (v, a) = (view.downgrade(), action.downgrade());
        view.sorter().unwrap().connect_changed(move |_, _| {
            if let (Some(view), Some(action)) = (v.upgrade(), a.upgrade()) {
                action.set_state(&sort_state(&view));
            }
        });
        self.window.add_action(&action);
    }

    /// As in Nautilus (`on_view_click_pressed` in `nautilus-list-base.c`), pressing blank space among the rows, below
    /// them or beside them, unselects everything at once, before any rubber band, and gives the list the focus. Ctrl
    /// and Shift keep the selection, for GTK's own handling; the right button is `add_context_menus`'s; the column
    /// headers are not blank space.
    fn add_background_click(self: &Rc<Self>) {
        let click = gtk::GestureClick::builder().button(0).build();
        click.connect_pressed(glib::clone!(
            #[weak(rename_to = p)]
            self,
            move |click, _, x, y| {
                if click.current_button() == gdk::BUTTON_SECONDARY {
                    return;
                }
                let Some(target) = p.view.pick(x, y, gtk::PickFlags::DEFAULT) else { return };
                // The rows' list is the column view's child named "listview"; the headers are another.
                let mut on = Some(target);
                let in_rows = loop {
                    match on {
                        Some(w) if w.is::<NameCell>() => break false,
                        Some(w) if w.css_name() == "listview" => break true,
                        Some(w) if w == *p.view.upcast_ref::<gtk::Widget>() => break false,
                        Some(w) => on = w.parent(),
                        None => break false,
                    }
                };
                if !in_rows {
                    return;
                }
                p.view.grab_focus();
                let modifiers = click.current_event_state();
                if !modifiers.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK) {
                    p.selection.unselect_all();
                }
            }
        ));
        self.view.add_controller(click);
    }

    /// Space as in Nautilus (`nautilus_files_view_init` in `nautilus-files-view.c`): with a selection it previews it,
    /// which does nothing without Sushi and nothing in 8zip; without one it falls through to GTK, which selects the
    /// focused row. Ctrl+Space toggles the focused row, as GTK does. Keys in the context menus, which are children of
    /// the list, stay theirs.
    fn add_space_key(self: &Rc<Self>) {
        let p = Rc::downgrade(self);
        let space = gtk::CallbackAction::new(move |list, _| {
            let Some(p) = p.upgrade() else { return glib::Propagation::Proceed };
            let in_menu =
                list.root().and_then(|r| r.focus()).is_some_and(|f| f.ancestor(gtk::Popover::static_type()).is_some());
            (!in_menu && !p.selection.selection().is_empty()).into()
        });
        let keys = gtk::ShortcutController::new();
        // Before the rows, which bind Space to selecting themselves.
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.add_shortcut(gtk::Shortcut::new(
            Some(gtk::KeyvalTrigger::new(gdk::Key::space, gdk::ModifierType::empty())),
            Some(space),
        ));
        self.view.add_controller(keys);
    }

    /// Adds a column showing `text` at `xalign`, with the header `menu`. The `main` one has the icons and expands.
    fn column(
        self: &Rc<Self>,
        title: &str,
        main: bool,
        xalign: f32,
        sorter: gtk::Sorter,
        text: fn(&Entry) -> String,
        menu: &gio::Menu,
    ) -> gtk::ColumnViewColumn {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(glib::clone!(
            #[weak(rename_to = p)]
            self,
            move |_, cell| {
                let cell = cell.downcast_ref::<gtk::ListItem>().unwrap();
                let row = NameCell::new(main);
                p.add_drag(&row, cell);
                p.add_context_click(&row, cell);
                cell.set_child(Some(&row));
                // A folder's count changes when hidden files are shown or hidden (see `recount`): the cell follows the
                // size of the entry it shows.
                let watched: RefCell<Option<(Entry, glib::SignalHandlerId)>> = RefCell::default();
                let r = row.downgrade();
                cell.connect_item_notify(move |cell| {
                    if let Some((entry, handler)) = watched.take() {
                        entry.disconnect(handler);
                    }
                    let Some(entry) = cell.item().and_downcast::<Entry>() else { return };
                    let r = r.clone();
                    let handler = entry.connect_size_notify(move |entry| {
                        if let Some(row) = r.upgrade() {
                            row.bind(entry, &text(entry), xalign);
                        }
                    });
                    watched.replace(Some((entry, handler)));
                });
            }
        ));
        factory.connect_bind(move |_, cell| {
            let cell = cell.downcast_ref::<gtk::ListItem>().unwrap();
            let (Some(entry), Some(row)) =
                (cell.item().and_downcast::<Entry>(), cell.child().and_downcast::<NameCell>())
            else {
                return;
            };
            row.bind(&entry, &text(&entry), xalign);
        });
        let column = gtk::ColumnViewColumn::builder()
            .title(title)
            .factory(&factory)
            .sorter(&sorter)
            .expand(main)
            .resizable(true)
            .header_menu(menu)
            .build();
        self.view.append_column(&column);
        column
    }

    /// The dialog that shows or hides each column, as the Visible Columns dialog of Nautilus. Name is always shown.
    fn choose_columns(&self) {
        let rows = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        rows.append(&adw::ActionRow::builder().title("Name").build());
        let shown = visible_columns(&self.shared.app);
        for column in &COLUMNS {
            let row =
                adw::SwitchRow::builder().title(column.title).active(shown.iter().any(|i| i == column.id)).build();
            let id = column.id;
            row.connect_active_notify(glib::clone!(
                #[weak(rename_to = app)]
                self.shared.app,
                move |row| {
                    let mut ids = visible_columns(&app);
                    ids.retain(|i| i != id);
                    if row.is_active() {
                        ids.push(id.into());
                    }
                    // In the order of the columns.
                    let ids: Vec<_> = COLUMNS.iter().map(|c| c.id).filter(|c| ids.iter().any(|i| i == c)).collect();
                    app.change_action_state(VISIBLE_COLUMNS, &ids.to_variant());
                }
            ));
            rows.append(&row);
        }
        let group = adw::PreferencesGroup::new();
        group.add(&rows);
        let page = adw::PreferencesPage::new();
        page.add(&group);
        let content = adw::ToolbarView::builder().content(&page).build();
        content.add_top_bar(&adw::HeaderBar::new());
        adw::Dialog::builder()
            .title("Visible Columns")
            .content_width(360)
            .content_height(480)
            .child(&content)
            .build()
            .present(Some(&self.window));
    }

    pub(super) fn selected_items(&self) -> impl Iterator<Item = Item> {
        let set = self.selection.selection();
        (0..set.size()).filter_map(move |n| item_of(self.selection.item(set.nth(n as u32))))
    }

    pub(super) fn selected(&self) -> Vec<PathBuf> {
        self.selected_items().map(|i| i.path).collect()
    }

    /// Opens the selected items (see `open_items`).
    pub(super) fn open_selection(self: &Rc<Self>) {
        self.open_items(self.selected_items().collect());
    }

    /// Shows a folder, if it is the only item; otherwise opens each file in its application, one after the other.
    fn open_items(self: &Rc<Self>, items: Vec<Item>) {
        if let [i] = &items[..]
            && i.kind == Kind::Dir
        {
            return self.show(i.path.clone());
        }
        let files: Vec<_> = items.into_iter().filter(|i| i.kind == Kind::File).map(|i| i.path).collect();
        let p = self.clone();
        glib::spawn_future_local(async move {
            for path in files {
                p.clone().launch(path).await;
            }
        });
    }

    /// Selects the items that are not selected, and unselects the others.
    pub(super) fn invert_selection(&self) {
        let n = self.selection.n_items();
        let selected = self.selection.selection();
        let all = gtk::Bitset::new_range(0, n);
        all.subtract(&selected);
        self.selection.set_selection(&all, &gtk::Bitset::new_range(0, n));
    }

    /// Lists a folder of the archive.
    pub(super) fn fill(self: &Rc<Self>, dir: PathBuf) {
        let Some(archive) = self.archive.borrow().clone() else { return };
        let counts = folder_counts(&archive.entries, &dir, show_hidden(&self.shared.app));
        // The last entry of a name, which extracting leaves, when it is there more than once.
        let mut details = HashMap::new();
        for e in &archive.entries {
            if e.item.path.strip_prefix(&dir).is_ok_and(|p| p.components().count() == 1) {
                details.insert(&e.item.path, &e.details);
            }
        }
        let count = |i: &Item| counts.get(&i.path).copied().unwrap_or(0);
        let rows: Vec<_> = archive
            .children(&dir)
            .into_iter()
            .map(|i| {
                let details = details.get(&i.path).map(|&d| d.clone()).unwrap_or_default();
                Entry::new(i.clone(), count(&i), details)
            })
            .collect();
        // As in Nautilus, which empties the list before it fills it, no row has the focus in the new folder until a key
        // moves it there, so none shows the focus ring: with the last row gone, the list itself takes the focus (see
        // `Pane::new`). Replacing the rows at once would keep it on the first row.
        self.items.remove_all();
        self.items.splice(0, 0, &rows);
        self.selection.unselect_all();
        *self.dir.borrow_mut() = dir;
        (self.shown.borrow())(self);
        self.stack.set_visible_child_name("list");
    }

    /// Counts the items of the folders shown again, after hidden files were shown or hidden. The rows stay as they are, so
    /// the selection and the scroll position do too: each changed folder notifies its new count to its cells, the list is
    /// sorted again if it is sorted by size, and the floating bar tells the new counts of the selection.
    fn recount(&self) {
        let Some(archive) = self.archive.borrow().clone() else { return };
        let counts = folder_counts(&archive.entries, &self.dir.borrow(), show_hidden(&self.shared.app));
        let mut changed = false;
        for n in 0..self.items.n_items() {
            let Some(e) = self.items.item(n).and_downcast::<Entry>() else { continue };
            let count = counts.get(&e.item().path).copied().unwrap_or(0);
            if e.is_dir() && e.size() != count {
                e.set_count(count);
                changed = true;
            }
        }
        if !changed {
            return;
        }
        let sorter = self.view.sorter().and_downcast::<gtk::ColumnViewSorter>();
        if let Some(column) = sorter.and_then(|s| s.primary_sort_column())
            && column.id().as_deref() == Some("size")
            && let Some(sorter) = column.sorter()
        {
            sorter.changed(gtk::SorterChange::Different);
        }
        let selected = self.selection.selection();
        if !selected.is_empty() {
            let first = selected.minimum();
            self.selection.selection_changed(first, selected.maximum() - first + 1);
        }
    }
}

/// How many items each folder right below `dir` holds, as Nautilus counts them (`count_non_skipped_files` in
/// `nautilus-directory-async.c`): each item once, however many entries are below it, and hidden ones only when `hidden`
/// files are shown.
fn folder_counts(entries: &[archive::Entry], dir: &Path, hidden: bool) -> HashMap<PathBuf, u64> {
    let mut found = BTreeSet::new();
    let mut counts = HashMap::new();
    for e in entries {
        let Ok(path) = e.item.path.strip_prefix(dir) else { continue };
        let mut parts = path.components();
        if let (Some(folder), Some(item)) = (parts.next(), parts.next())
            && (hidden || !is_hidden(&item.as_os_str().to_string_lossy()))
            && found.insert((folder, item))
        {
            *counts.entry(dir.join(folder)).or_default() += 1;
        }
    }
    counts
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
#[cfg(test)]
mod tests {
    use super::*;
    use eightzip::archive::Details;
    use std::time::{Duration, UNIX_EPOCH};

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

    fn entry(path: &str, size: u64, secs: u64) -> Entry {
        let mtime = UNIX_EPOCH + Duration::from_secs(secs);
        Entry::new(
            Item { path: path.into(), kind: Kind::File, size: Some(size), mtime, executable: false },
            0,
            Details::default(),
        )
    }

    fn folder(path: &str, count: u64) -> Entry {
        let item = Item { path: path.into(), kind: Kind::Dir, size: None, mtime: UNIX_EPOCH, executable: false };
        Entry::new(item, count, Details::default())
    }

    /// The floating bar words each case as Nautilus does.
    #[test]
    fn selection_statuses() {
        let status = |entries: Vec<Entry>| selection_status(&entries);
        let s = |a: &str, b: &str| Some((a.to_string(), b.to_string()));
        assert_eq!(status(vec![]), None);
        assert_eq!(status(vec![entry("a.txt", 12, 0)]), s("“a.txt” selected", "(12 bytes)"));
        let files = (0..3).map(|n| entry(&format!("{n}.txt"), 8, 0)).collect();
        assert_eq!(status(files), s("3 items selected", "(24 bytes)"));
        let many = (0..1234).map(|n| entry(&format!("{n}.txt"), 1000, 0)).collect();
        assert_eq!(status(many), s("1,234 items selected", "(1.2\u{a0}MB)"));
        assert_eq!(status(vec![folder("Music", 1)]), s("“Music” selected", "(containing 1 item)"));
        assert_eq!(status(vec![folder("empty", 0)]), s("“empty” selected", "(containing 0 items)"));
        assert_eq!(
            status(vec![folder("empty", 0), folder("Music", 1)]),
            s("2 folders selected", "(containing a total of 1 item)")
        );
        assert_eq!(
            status(vec![folder("empty", 0), folder("Music", 1), entry("file01.txt", 8, 0)]),
            s("2 folders selected (containing a total of 1 item), 1 other item selected (8 bytes)", "")
        );
        assert_eq!(
            status(vec![folder("Documents", 2), entry("a", 1, 0), entry("b", 2, 0)]),
            s("1 folder selected (containing 2 items), 2 other items selected (3 bytes)", "")
        );
        let link = Item { path: "l".into(), kind: Kind::Symlink, size: None, mtime: UNIX_EPOCH, executable: false };
        assert_eq!(status(vec![Entry::new(link, 0, Details::default())]), s("“l” selected", ""));
    }

    /// A folder's count skips hidden items unless they are shown, counts each item once, and is grouped by thousands.
    #[test]
    fn folder_counts_skip_hidden() {
        let entry = |path: &str, kind| archive::Entry {
            name: path.into(),
            encrypted: false,
            links: Default::default(),
            rewritten: false,
            folders: Default::default(),
            item: Item { path: path.into(), kind, size: None, mtime: UNIX_EPOCH, executable: false },
            details: Details::default(),
        };
        let mut entries: Vec<_> = (0..1234).map(|n| entry(&format!("top/big/{n}.txt"), Kind::File)).collect();
        entries.extend([
            entry("top/big/.hidden", Kind::File),
            entry("top/big/backup~", Kind::File),
            entry("top/big/sub/deep.txt", Kind::File),
            entry("top/big/sub/more.txt", Kind::File),
            entry("top/.cache/a", Kind::File),
            entry("top/empty", Kind::Dir),
            entry("other/x", Kind::File),
        ]);
        let dir = Path::new("top");
        let shown = folder_counts(&entries, dir, true);
        let hidden = folder_counts(&entries, dir, false);
        assert_eq!(shown.get(Path::new("top/big")), Some(&1237));
        assert_eq!(hidden.get(Path::new("top/big")), Some(&1235));
        assert_eq!(shown.get(Path::new("top/.cache")), Some(&1));
        assert_eq!(hidden.get(Path::new("top/.cache")), Some(&1));
        assert_eq!((shown.get(Path::new("top/empty")), shown.get(Path::new("other"))), (None, None));
        assert_eq!(size_text(&folder("big", 1234)), "1,234 items");
        assert_eq!(size_text(&folder("big", 1)), "1 item");
        assert_eq!(size_text(&folder("big", 0)), "0 items");
    }

    fn names(mut entries: Vec<Entry>, compare: fn(&Entry, &Entry) -> Ordering) -> Vec<String> {
        entries.sort_by(|a, b| by_then_name(compare, a, b));
        entries.iter().map(|e| e.name().to_string()).collect()
    }

    /// Each column orders files that tie on it by name, whatever order they come in.
    #[test]
    fn ties_sort_by_name() {
        let tied = || vec![entry("c.txt", 3, 10), entry("a.txt", 3, 10), entry("b.txt", 3, 10)];
        for column in &COLUMNS {
            assert_eq!(names(tied(), column.compare), ["a.txt", "b.txt", "c.txt"], "{}", column.id);
        }
        let mixed = vec![entry("c.txt", 3, 30), entry("z.txt", 9, 10), entry("a.txt", 3, 20), entry("b.txt", 1, 40)];
        let size = COLUMNS.iter().find(|c| c.id == "size").unwrap().compare;
        assert_eq!(names(mixed.clone(), size), ["b.txt", "a.txt", "c.txt", "z.txt"]);
        let modified = COLUMNS.iter().find(|c| c.id == "modified").unwrap().compare;
        assert_eq!(names(mixed, modified), ["z.txt", "a.txt", "c.txt", "b.txt"]);
    }
}
