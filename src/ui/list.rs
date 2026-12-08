//! The list of the folder shown: its model, columns, cells, sorting, zoom and selection.

use super::{
    cell::NameCell,
    entry::Entry,
    keys::{add_list_keys, is_hidden},
    menu::{SHOW_HIDDEN, ZOOM_CLASSES, ZOOM_LEVEL, show_hidden, zoom_level},
    pane::Pane,
};
use adw::prelude::*;
use eightzip::lazyfs::{Item, Kind};
use gtk::{gio, glib};
use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    rc::Rc,
};

pub(super) fn item_of(object: Option<glib::Object>) -> Option<Item> {
    Some(object?.downcast::<Entry>().ok()?.item().clone())
}

fn sorter(compare: fn(&Entry, &Entry) -> Ordering) -> gtk::Sorter {
    gtk::CustomSorter::new(move |a, b| compare(a.downcast_ref().unwrap(), b.downcast_ref().unwrap()).into()).upcast()
}

/// Sorts by a number property of `Entry`.
fn by(property: &str) -> gtk::Sorter {
    gtk::NumericSorter::new(Some(gtk::PropertyExpression::new(Entry::static_type(), gtk::Expression::NONE, property)))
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

impl Pane {
    /// Adds the columns and the keys of the list, and follows the zoom level, hidden files and the activation of rows.
    pub(super) fn connect_list(self: &Rc<Self>) {
        let view = self.view.clone();
        self.column("Name", true, 0.0, sorter(|a, b| a.name_key().cmp(b.name_key())), |e| e.name());
        view.sort_by_column(view.columns().item(0).and_downcast_ref(), gtk::SortType::Ascending);
        self.column("Size", false, 0.0, by("size"), |e| match (&e.item().kind, e.item().size) {
            (Kind::File, Some(size)) => glib::format_size(size).into(),
            (Kind::Dir, _) => match e.size() {
                1 => "1 item".into(),
                n => format!("{n} items"),
            },
            _ => String::new(),
        });
        self.column("Modified", false, 1.0, sorter(|a, b| a.item().mtime.cmp(&b.item().mtime)), |e| {
            let Ok(time) = glib::DateTime::from_unix_local(e.mtime()) else { return String::new() };
            let relative = glib::DateTime::now_local().ok().and_then(|now| relative_date(&time, &now));
            relative.or_else(|| Some(time.format("%x %H:%M").ok()?.into())).unwrap_or_default()
        });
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
        self.shared.app.connect_action_state_changed(Some(ZOOM_LEVEL), move |app, _, _| zoom(app));
        let f = self.filter.downgrade();
        self.shared.app.connect_action_state_changed(Some(SHOW_HIDDEN), move |_, _, _| {
            if let Some(f) = f.upgrade() {
                f.changed(gtk::FilterChange::Different);
            }
        });
        add_list_keys(&view);
        // GTK would keep the row at the top in view, wherever it moves to.
        let v = view.downgrade();
        view.sorter().unwrap().connect_changed(move |_, _| {
            if let Some(view) = v.upgrade().filter(|v| v.model().is_some_and(|m| m.n_items() > 0)) {
                view.scroll_to(0, None, gtk::ListScrollFlags::NONE, None);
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

    /// Adds a column showing `text` at `xalign`. The `main` one has the icons and expands.
    fn column(self: &Rc<Self>, title: &str, main: bool, xalign: f32, sorter: gtk::Sorter, text: fn(&Entry) -> String) {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(glib::clone!(
            #[weak(rename_to = p)]
            self,
            move |_, cell| {
                let cell = cell.downcast_ref::<gtk::ListItem>().unwrap();
                let row = NameCell::new(main);
                p.add_drag(&row, cell, main);
                cell.set_child(Some(&row));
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
        self.view.append_column(
            &gtk::ColumnViewColumn::builder()
                .title(title)
                .factory(&factory)
                .sorter(&sorter)
                .expand(main)
                .resizable(true)
                .build(),
        );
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
        let count = |i: &Item| counts.get(&i.path).copied().unwrap_or(0);
        let rows: Vec<_> = archive.children(&dir).into_iter().map(|i| Entry::new(i.clone(), count(&i))).collect();
        self.items.splice(0, self.items.n_items(), &rows);
        self.selection.unselect_all();
        *self.dir.borrow_mut() = dir;
        (self.shown.borrow())(self);
        self.stack.set_visible_child_name("list");
    }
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
}
