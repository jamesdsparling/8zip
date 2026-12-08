//! The list of the folder shown: its model, columns, cells, sorting, zoom and selection.

use super::{
    menu::{ZOOM_CLASSES, ZOOM_LEVEL, zoom_level},
    window::Window,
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

/// Sorts names as Nautilus does: by number where they have one, and those that start with `.` or `#` last.
pub(super) type NameKey = (bool, glib::FilenameCollationKey);

pub(super) fn name_key(name: &str) -> NameKey {
    (name.starts_with(['.', '#']), name.into())
}

/// An item of the list.
pub(super) struct Row {
    item: Item,
    name: NameKey,
}

impl Row {
    pub(super) fn new(item: Item) -> Self {
        let name = name_key(&item.path.file_name().unwrap_or_default().to_string_lossy());
        Self { item, name }
    }
}

pub(super) fn item_of(object: Option<glib::Object>) -> Option<Item> {
    Some(object?.downcast::<glib::BoxedAnyObject>().ok()?.borrow::<Row>().item.clone())
}

pub(super) fn sorter(compare: impl Fn(&Row, &Row) -> Ordering + 'static) -> gtk::CustomSorter {
    gtk::CustomSorter::new(move |a, b| {
        let row = |o: &glib::Object| o.downcast_ref::<glib::BoxedAnyObject>().unwrap().clone();
        compare(&row(a).borrow(), &row(b).borrow()).into()
    })
}

/// The model of the list, sorted with folders first, its selection and the view.
pub(super) fn list() -> (gio::ListStore, gtk::MultiSelection, gtk::ColumnView) {
    let items = gio::ListStore::new::<glib::BoxedAnyObject>();
    let view = gtk::ColumnView::builder().enable_rubberband(true).build();
    // Folders stay first when the order of a column is reversed.
    let order = gtk::MultiSorter::new();
    order.append(sorter(|a, b| (a.item.kind != Kind::Dir).cmp(&(b.item.kind != Kind::Dir))));
    order.append(view.sorter().unwrap());
    let selection = gtk::MultiSelection::new(Some(gtk::SortListModel::new(Some(items.clone()), Some(order))));
    view.set_model(Some(&selection));
    (items, selection, view)
}

impl Window {
    /// Adds the columns, and follows the zoom level and the activation of rows.
    pub(super) fn connect_list(self: &Rc<Self>) {
        let view = self.view.clone();
        self.column(
            &view,
            "Name",
            true,
            0.0,
            |_, a, b| a.name.cmp(&b.name),
            |_, i| i.path.file_name().unwrap_or_default().to_string_lossy().into(),
        );
        view.sort_by_column(view.columns().item(0).and_downcast_ref(), gtk::SortType::Ascending);
        self.column(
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
        self.column(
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
        let (w, v) = (Rc::downgrade(self), view.downgrade());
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
        self.shared.app.connect_action_state_changed(Some(ZOOM_LEVEL), move |_, _, _| zoom());
        // GTK would keep the row at the top in view, wherever it moves to.
        let v = view.downgrade();
        view.sorter().unwrap().connect_changed(move |_, _| {
            if let Some(view) = v.upgrade().filter(|v| v.model().is_some_and(|m| m.n_items() > 0)) {
                view.scroll_to(0, None, gtk::ListScrollFlags::NONE, None);
            }
        });
        let w = Rc::downgrade(self);
        view.connect_activate(move |_, n| {
            let Some(w) = w.upgrade() else { return };
            match item_of(w.selection.item(n)) {
                Some(i) if i.kind == Kind::Dir => w.show(i.path),
                Some(i) if i.kind == Kind::File => _ = glib::spawn_future_local(w.launch(i.path)),
                _ => {}
            }
        });
    }

    pub(super) fn column(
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
    pub(super) fn size(&self, item: &Item) -> u64 {
        match item.kind {
            Kind::Dir => self.counts.borrow().get(&item.path).copied().unwrap_or(0),
            _ => item.size.unwrap_or(0),
        }
    }

    pub(super) fn selected_items(&self) -> impl Iterator<Item = Item> {
        let set = self.selection.selection();
        (0..set.size()).filter_map(move |n| item_of(self.selection.item(set.nth(n as u32))))
    }

    pub(super) fn selected(&self) -> Vec<PathBuf> {
        self.selected_items().map(|i| i.path).collect()
    }

    /// Lists a folder of the archive.
    pub(super) fn fill(self: &Rc<Self>, dir: PathBuf) {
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

    #[test]
    fn names_sort_as_in_nautilus() {
        let sorted = ["file1", "file2", "file10", "file100", "zebra", ".file2", ".file10", "#1"];
        let mut names = sorted;
        names.sort();
        names.sort_by_key(|n| name_key(n));
        assert_eq!(names, sorted);
    }
}
