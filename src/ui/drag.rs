//! Dragging or copying files out of the list, and serving them from the mount once dropped or pasted.

use super::{cell::NameCell, pane::Pane, printable, shared::Copied};
use adw::prelude::*;
use eightzip::{
    archive::Archive,
    lazyfs::{IDLE, Item, Kind, Payload, Phase},
};
use gtk::{gdk, gio, glib, subclass::prelude::ObjectSubclassIsExt};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

/// Tells that `links` were left out of a drop. Short, as a narrow window cuts off the end.
fn not_copied(links: &[Item]) -> String {
    let name = |i: &Item| printable(&i.path.file_name().unwrap_or_default().to_string_lossy());
    let names: Vec<String> = links.iter().take(3).map(name).collect();
    let (s, more) = (if links.len() == 1 { "" } else { "s" }, if links.len() > names.len() { ", …" } else { "" });
    format!("{} link{s} not copied: {}{more}", links.len(), names.join(", "))
}

/// The payload offered by the current drag and the archive paths it holds.
type Dragged = Rc<RefCell<Option<(Arc<Payload>, Vec<PathBuf>)>>>;

/// The selection, published on the mount.
struct Published {
    payload: Arc<Payload>,
    /// In the archive.
    paths: Vec<PathBuf>,
    /// What a target gets.
    offer: gdk::ContentProvider,
    uris: Vec<String>,
}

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

impl Pane {
    /// Publishes the selection on the mount.
    fn offer(&self) -> Option<Published> {
        let archive = self.archive.borrow().clone()?;
        let items: Vec<Item> = self.selected_items().collect();
        if items.is_empty() {
            return None;
        }
        let paths: Vec<PathBuf> = items.iter().map(|i| i.path.clone()).collect();
        let (payload, dir) = self.shared.publish(&archive, &paths)?;
        let files: Vec<gio::File> = paths.iter().map(|p| gio::File::for_path(dir.join(p))).collect();
        let uris: Vec<String> = files.iter().map(|f| f.uri().into()).collect();
        let list = |files: &[gio::File]| gdk::ContentProvider::for_value(&gdk::FileList::from_array(files).to_value());
        // GTK targets get the files through the document portal, which leaves out names that aren't UTF-8 and takes
        // no links: GTK would follow them, and offer nothing at all if one can't be read yet.
        let (links, others): (Vec<Item>, Vec<Item>) = items.into_iter().partition(|i| i.kind == Kind::Symlink);
        let others: Vec<PathBuf> = others.into_iter().map(|i| i.path).collect();
        let copies = if others.iter().all(|p| p.to_str().is_some()) {
            None
        } else {
            self.shared.mount.borrow().as_ref()?.publish_utf8(&dir, &others)
        };
        let offer = if links.is_empty() && copies.is_none() {
            list(&files)
        } else {
            let text: String = uris.iter().map(|u| format!("{u}\r\n")).collect();
            let text = gdk::ContentProvider::for_bytes("text/uri-list", &glib::Bytes::from_owned(text));
            if others.is_empty() {
                text
            } else {
                let others = copies.unwrap_or_else(|| others.iter().map(|p| dir.join(p)).collect());
                let others: Vec<gio::File> = others.iter().map(gio::File::for_path).collect();
                Offer::new(
                    gdk::ContentProvider::new_union(&[text, list(&others)]),
                    if links.is_empty() { String::new() } else { not_copied(&links) },
                )
                .upcast()
            }
        };
        Some(Published { payload, paths, offer, uris })
    }

    /// Adds the `copy` action, which puts the selection on the clipboard. The files are extracted when a target first
    /// reads them. It acts only while the list has the focus, so that text fields keep their own Ctrl+C.
    pub(super) fn add_copy(self: &Rc<Self>) {
        let action = gio::SimpleAction::new("copy", None);
        let this = Rc::downgrade(self);
        action.connect_activate(move |_, _| {
            if let Some(this) = this.upgrade() {
                this.copy();
            }
        });
        let (a, view) = (action.clone(), self.view.downgrade());
        let in_list = move |window: &adw::ApplicationWindow| {
            let focus = gtk::prelude::GtkWindowExt::focus(window);
            a.set_enabled(view.upgrade().is_some_and(|v| focus.is_some_and(|f| f.is_ancestor(&v) || f == v)));
        };
        in_list(&self.window);
        self.window.connect_focus_widget_notify(in_list);
        self.window.add_action(&action);
    }

    fn copy(self: &Rc<Self>) {
        let (Some(archive), Some(Published { payload, paths, offer, uris })) =
            (self.archive.borrow().clone(), self.offer())
        else {
            return;
        };
        // Thunar and Nemo paste only this.
        let nautilus = format!("copy\n{}", uris.join("\n"));
        let nautilus =
            gdk::ContentProvider::for_bytes("x-special/gnome-copied-files", &glib::Bytes::from_owned(nautilus));
        let content = gdk::ContentProvider::new_union(&[offer, nautilus]);
        // Not extracted yet: the first read starts it, as for files evicted after a drop.
        payload.set(Phase::Evicted);
        let released = Rc::new(Cell::new(false));
        self.shared.release();
        WidgetExt::display(&self.window).clipboard().set_content(Some(&content)).ok();
        let copied = Copied { content, payload: payload.clone(), released: released.clone() };
        *self.shared.copied.borrow_mut() = Some(copied);
        let this = self.clone();
        // Nothing is extracted until a paste, which may never come.
        let archive = only(&archive, &paths);
        glib::spawn_future_local(async move {
            if wanted(&payload, Some(&released)).await {
                this.serve_while(archive, payload, paths, IDLE, Some(released)).await;
            } else {
                this.unpublish(&payload);
            }
        });
    }

    fn unpublish(&self, payload: &Arc<Payload>) {
        if let Some(mount) = self.shared.mount.borrow().as_ref() {
            mount.unpublish(payload);
        }
    }

    /// Drags out the selection from anywhere in a row, after selecting the row if it isn't, as in Nautilus. A press on a
    /// row turns the selection rectangle off until it ends, so that rectangles start only beside and below the rows.
    pub(super) fn add_drag(self: &Rc<Self>, widget: &NameCell, cell: &gtk::ListItem) {
        let source = gtk::DragSource::builder().actions(gdk::DragAction::COPY).build();
        let view = self.view.downgrade();
        source.connect_begin(move |_, _| {
            if let Some(view) = view.upgrade() {
                // GTK starts no drag just after the press, so a quick one would draw a selection rectangle instead.
                view.set_enable_rubberband(false);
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
            let Published { payload, paths, offer, .. } = this.offer()?;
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

    /// Extracts dropped or opened files, removes them once unused for `idle`, and again if they are read later.
    pub(super) async fn serve(
        self: Rc<Self>,
        archive: Rc<Archive>,
        payload: Arc<Payload>,
        paths: Vec<PathBuf>,
        idle: Duration,
    ) {
        self.serve_while(archive, payload, paths, idle, None).await;
    }

    /// `serve`, which also ends once `released` is set and the files are unused, and then removes them.
    async fn serve_while(
        self: Rc<Self>,
        mut archive: Rc<Archive>,
        payload: Arc<Payload>,
        paths: Vec<PathBuf>,
        idle: Duration,
        released: Option<Rc<Cell<bool>>>,
    ) {
        let file = archive.path.clone();
        let version = || std::fs::metadata(&file).and_then(|m| Ok((m.len(), m.modified()?))).ok();
        let dropped = version();
        let opened = self.shared.opened.borrow().iter().any(|p| Arc::ptr_eq(p, &payload));
        // A single file that is opened can't lack any.
        let mut warn = !opened;
        let mut whole = true;
        'serve: loop {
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
                    break 'serve;
                }
                if gio::spawn_blocking(move || p.evict(idle)).await.unwrap_or(false) {
                    break;
                }
            }
            // They may never be read again: keep only their entries, not the whole listing for as long as the
            // application runs.
            if std::mem::take(&mut whole) {
                archive = only(&archive, &paths);
            }
            if opened {
                self.shared.close(&payload);
            }
            if !wanted(&payload, released.as_ref()).await {
                break;
            }
            if opened {
                self.shared.opened.borrow_mut().push(payload.clone());
            }
            // The target was told the old names and sizes: other contents would be cut off.
            if version() != dropped {
                payload.set(Phase::Failed);
                break;
            }
        }
        if opened {
            self.shared.close(&payload);
        }
        // Failed files still on the clipboard are removed once it holds something else (`Shared::watch_clipboard`).
        if released.is_some_and(|r| r.get()) {
            self.unpublish(&payload);
        }
    }
}

/// The entries of `paths` only, which is all that serving them needs.
fn only(archive: &Archive, paths: &[PathBuf]) -> Rc<Archive> {
    let mut entries = archive.below(paths);
    // The count of names below each folder of the archive (`Entry::folders`), shared by all its entries: only the
    // folders of these names are looked up, which are the start of one.
    if let Some(all) = entries.first().map(|e| e.folders.clone()) {
        let mut names: Vec<&[u8]> = entries.iter().map(|e| e.name.as_bytes()).collect();
        names.sort_unstable();
        let starts =
            |folder: &[u8]| names.get(names.partition_point(|n| *n < folder)).is_some_and(|n| n.starts_with(folder));
        let some: HashMap<Vec<u8>, usize> =
            all.iter().filter(|(f, _)| starts(f)).map(|(f, n)| (f.clone(), *n)).collect();
        let some = Arc::new(some);
        entries.iter_mut().for_each(|e| e.folders = some.clone());
    }
    Rc::new(Archive { path: archive.path.clone(), entries, password: archive.password.clone() })
}

/// Waits until evicted contents are read again. Returns false instead if `released` is set first.
async fn wanted(payload: &Payload, released: Option<&Rc<Cell<bool>>>) -> bool {
    let Some(released) = released else {
        payload.wanted().await;
        return true;
    };
    while payload.phase() == Phase::Evicted {
        if released.get() {
            return false;
        }
        glib::timeout_future(Duration::from_millis(500)).await;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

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
    fn only_dropped_entries() {
        let names = ["a/x", "a/y", "b/z"];
        let folders: HashMap<Vec<u8>, usize> = [("", 3), ("a", 2), ("b", 1)].map(|(f, n)| (f.into(), n)).into();
        let folders = Arc::new(folders);
        let entry = |n: &str| eightzip::archive::Entry {
            name: n.into(),
            encrypted: false,
            links: Arc::default(),
            rewritten: false,
            folders: folders.clone(),
            item: Item {
                path: n.into(),
                kind: Kind::File,
                size: Some(1),
                mtime: std::time::SystemTime::now(),
                executable: false,
            },
            details: Default::default(),
        };
        let archive =
            Archive { path: "t.7z".into(), entries: names.map(entry).into(), password: "p".to_owned().into() };
        let only = only(&archive, &["a".into()]);
        assert_eq!(only.entries.iter().map(|e| e.name.to_str().unwrap()).collect::<Vec<_>>(), ["a/x", "a/y"]);
        let kept: HashMap<Vec<u8>, usize> = [("", 3), ("a", 2)].map(|(f, n)| (f.into(), n)).into();
        assert!(only.entries.iter().all(|e| *e.folders == kept));
        assert_eq!((only.path.as_path(), only.password.borrow().as_str()), (Path::new("t.7z"), "p"));
    }
}
