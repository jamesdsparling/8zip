//! Dragging files out of the list, and serving them from the mount once dropped.

use super::{printable, window::Window};
use adw::prelude::*;
use eightzip::{
    archive::Archive,
    lazyfs::{IDLE, Item, Kind, Payload, Phase},
};
use gtk::{gdk, gio, glib, subclass::prelude::ObjectSubclassIsExt};
use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc, time::Duration};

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

impl Window {
    /// Drags out the selection from anywhere in a selected row, and from the icon and name (in the `main` column) of
    /// other rows. Drags from elsewhere select.
    pub(super) fn add_drag(self: &Rc<Self>, widget: &gtk::Box, cell: &gtk::ListItem, main: bool) {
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

    /// Extracts dropped or opened files, removes them once unused for `idle`, and again if they are read later.
    pub(super) async fn serve(
        self: Rc<Self>,
        archive: Rc<Archive>,
        payload: Arc<Payload>,
        paths: Vec<PathBuf>,
        idle: Duration,
    ) {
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
}
