//! `Entry`, an item of the archive as a row of the list, with its columns as properties.

use eightzip::{
    archive::Details,
    lazyfs::{Item, Kind},
};
use gtk::{gio, glib, subclass::prelude::*};
use std::time::UNIX_EPOCH;

/// Sorts names as Nautilus does: by number where they have one, and those that start with `.` or `#` last.
pub(super) type NameKey = (bool, glib::FilenameCollationKey);

pub(super) fn name_key(name: &str) -> NameKey {
    (name.starts_with(['.', '#']), name.into())
}

glib::wrapper! {
    /// An item of the folder shown.
    pub struct Entry(ObjectSubclass<imp::Entry>);
}

impl Entry {
    /// `count` is how many items a folder holds; `details` are those of its entry, if the archive has one.
    pub(super) fn new(item: Item, count: u64, details: Details) -> Self {
        let entry: Self = glib::Object::new();
        let imp = entry.imp();
        let name = item.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let _ = imp.key.set(name_key(&name));
        imp.name.replace(name);
        imp.is_dir.set(item.kind == Kind::Dir);
        imp.size.set(if item.kind == Kind::Dir { count } else { item.size.unwrap_or(0) });
        imp.mtime.set(item.mtime.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64));
        let _ = imp.item.set(item);
        let _ = imp.details.set(details);
        entry
    }

    /// Sets how many items a folder holds, notifying `size` when it changes.
    pub(super) fn set_count(&self, count: u64) {
        let imp = self.imp();
        if imp.is_dir.get() && imp.size.get() != count {
            imp.size.set(count);
            self.notify_size();
        }
    }

    pub(super) fn details(&self) -> &Details {
        self.imp().details.get().expect("set in new")
    }

    /// The description of its type, such as `Plain text document`, found when first asked for.
    pub(super) fn type_text(&self) -> &str {
        self.imp()
            .type_text
            .get_or_init(|| gio::content_type_get_description(&super::properties::content_type(self.item())).into())
    }

    pub(super) fn item(&self) -> &Item {
        self.imp().item.get().expect("set in new")
    }

    pub(super) fn name_key(&self) -> &NameKey {
        self.imp().key.get().expect("set in new")
    }
}

mod imp {
    use super::NameKey;
    use eightzip::{
        archive::Details,
        lazyfs::{Item, Kind},
    };
    use gtk::{gio, glib, prelude::*, subclass::prelude::*};
    use std::cell::{Cell, OnceCell, RefCell};

    #[derive(glib::Properties, Default)]
    #[properties(wrapper_type = super::Entry)]
    pub struct Entry {
        pub item: OnceCell<Item>,
        pub key: OnceCell<NameKey>,
        pub details: OnceCell<Details>,
        pub type_text: OnceCell<String>,
        /// The last part of the path, as text.
        #[property(get)]
        pub name: RefCell<String>,
        #[property(get)]
        pub is_dir: Cell<bool>,
        /// The size of a file, or how many items a folder holds.
        #[property(get)]
        pub size: Cell<u64>,
        /// Seconds since 1970.
        #[property(get)]
        pub mtime: Cell<i64>,
        /// The icon of its type, found when first asked for.
        #[property(get = Self::icon, type = gio::Icon)]
        pub icon: OnceCell<gio::Icon>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Entry {
        const NAME: &'static str = "EightZipEntry";
        type Type = super::Entry;
    }

    #[glib::derived_properties]
    impl ObjectImpl for Entry {}

    impl Entry {
        fn icon(&self) -> gio::Icon {
            self.icon
                .get_or_init(|| {
                    let item = self.item.get().expect("set in new");
                    let mime = if item.kind == Kind::Dir {
                        "inode/directory".into()
                    } else {
                        gio::content_type_guess(Some(&item.path), None::<&[u8]>).0
                    };
                    gio::content_type_get_icon(&mime)
                })
                .clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::prelude::*;
    use std::path::PathBuf;

    #[test]
    fn names_sort_as_in_nautilus() {
        let sorted = ["file1", "file2", "file10", "file100", "zebra", ".file2", ".file10", "#1"];
        let mut names = sorted;
        names.sort();
        names.sort_by_key(|n| name_key(n));
        assert_eq!(names, sorted);
    }

    #[test]
    fn properties() {
        let item = |path: &str, kind, size| Item {
            path: PathBuf::from(path),
            kind,
            size,
            mtime: UNIX_EPOCH + std::time::Duration::from_millis(5_500),
            executable: false,
        };
        let file = Entry::new(item("d/a.txt", Kind::File, Some(7)), 3, Details::default());
        assert_eq!((file.name(), file.is_dir(), file.size(), file.mtime()), ("a.txt".into(), false, 7, 5));
        assert_eq!(file.property::<u64>("size"), 7);
        let dir = Entry::new(item("d/e", Kind::Dir, None), 3, Details::default());
        assert_eq!((dir.is_dir(), dir.size()), (true, 3));
        assert_eq!(Entry::new(item("l", Kind::Symlink, None), 3, Details::default()).size(), 0);
    }
}
