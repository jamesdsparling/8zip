//! State shared by all windows: the mount for drags and Browse in Files, its cache and the copied files.

use adw::prelude::*;
use eightzip::{
    archive::Archive,
    lazyfs::{Item, LazyFs, Payload, Phase, remove_tree},
};
use gtk::{gdk, glib};
use std::{
    cell::{Cell, RefCell},
    ffi::OsStr,
    path::PathBuf,
    process::Command,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

/// State shared by all windows. The application is single-instance, so it owns its mount and cache.
pub(crate) struct Shared {
    pub(crate) app: adw::Application,
    pub(crate) mount: RefCell<Option<LazyFs>>,
    pub(crate) drags: Cell<u32>,
    pub(crate) running: Cell<u32>,
    /// Files opened in other applications and not evicted, while they are served.
    pub(crate) opened: RefCell<Vec<Arc<Payload>>>,
    /// What this application last put on the clipboard.
    pub(crate) copied: RefCell<Option<Copied>>,
}

/// Files put on the clipboard. They are served until the clipboard holds something else, then removed once unused.
pub(crate) struct Copied {
    pub(crate) content: gdk::ContentProvider,
    pub(crate) payload: Arc<Payload>,
    /// Set when the clipboard no longer holds `content`.
    pub(crate) released: Rc<Cell<bool>>,
}

impl Shared {
    pub(crate) fn cache() -> PathBuf {
        glib::user_cache_dir().join("8zip/drag")
    }

    /// Mounts the drag filesystem, clearing what a crashed instance left behind.
    pub(crate) fn mount(&self) -> Result<(), String> {
        let point = glib::user_runtime_dir().join("8zip");
        let _ = Command::new("fusermount3").args(["-uzq"]).arg(&point).output();
        let _ = remove_tree(&Self::cache());
        *self.mount.borrow_mut() =
            Some(LazyFs::mount(&point).map_err(|e| format!("Dragging out is unavailable: {e}"))?);
        Ok(())
    }

    /// Publishes `paths` on the mount and returns the directory holding them. `None` without a mount.
    pub(crate) fn publish(&self, archive: &Archive, paths: &[PathBuf]) -> Option<(Arc<Payload>, PathBuf)> {
        self.publish_in(archive, paths, None)
    }

    /// Publishes the whole archive in a directory named after it, and returns that. `None` without a mount.
    pub(crate) fn publish_archive(&self, archive: &Archive) -> Option<(Arc<Payload>, PathBuf)> {
        let name = archive.path.file_name().unwrap_or("archive".as_ref());
        self.publish_in(archive, &[], Some(name))
    }

    fn publish_in(
        &self,
        archive: &Archive,
        paths: &[PathBuf],
        name: Option<&OsStr>,
    ) -> Option<(Arc<Payload>, PathBuf)> {
        let mount = self.mount.borrow();
        let mount = mount.as_ref()?;
        let n = self.drags.replace(self.drags.get() + 1);
        // On disk: the user's cache directory, not the runtime directory, which is in memory.
        let payload = Payload::new(Self::cache().join(n.to_string()));
        // Directories the archive only implies appear through their contents.
        let items: Vec<Item> = archive.below(paths).into_iter().map(|e| e.item).collect();
        let dir = match name {
            Some(name) => mount.publish_as(name, &items, &payload),
            None => mount.publish(&items, &payload),
        };
        Some((payload, dir))
    }

    /// Unmounts and removes the cache when the application ends, without waiting for file managers that still show a
    /// folder on the mount.
    pub(crate) fn shut_down(&self) {
        if let Some(mount) = self.mount.take() {
            mount.detach();
            let _ = remove_tree(&Self::cache());
        }
    }

    /// Releases the copied files once the clipboard holds something else. Files never pasted are removed at once,
    /// others once the targets have stopped reading them (`Pane::serve`).
    pub(crate) fn watch_clipboard(self: &Rc<Self>, clipboard: &gdk::Clipboard) {
        let shared = Rc::downgrade(self);
        clipboard.connect_changed(move |clipboard| {
            let Some(shared) = shared.upgrade() else { return };
            let held = |c: &Copied| clipboard.content().is_some_and(|content| content == c.content);
            if shared.copied.borrow().as_ref().is_none_or(held) {
                return;
            }
            shared.release();
        });
    }

    /// Stops offering the copied files.
    pub(crate) fn release(&self) {
        let Some(copied) = self.copied.take() else { return };
        copied.released.set(true);
        if copied.payload.phase() == Phase::Failed
            && let Some(mount) = self.mount.borrow().as_ref()
        {
            mount.unpublish(&copied.payload);
        }
    }

    /// Forgets an opened file, which is no longer busy.
    pub(crate) fn close(&self, payload: &Arc<Payload>) {
        self.opened.borrow_mut().retain(|p| !Arc::ptr_eq(p, payload));
    }

    pub(crate) fn busy(&self) -> bool {
        // Contents are not evicted while an application has the file open.
        let open = |p: &Arc<Payload>| matches!(p.phase(), Phase::Extracting | Phase::Ready);
        self.running.get() > 0
            || self.mount.borrow().as_ref().is_some_and(LazyFs::in_use)
            || self.opened.borrow().iter().any(open)
    }

    /// Keeps serving files after the last window closes, until other applications have finished with them.
    pub(crate) fn linger(self: &Rc<Self>) {
        if self.busy() {
            let (shared, hold) = (self.clone(), RefCell::new(Some(self.app.hold())));
            // Often, so that quitting during an extraction for Browse in Files ends soon after cancelling it.
            glib::timeout_add_local(Duration::from_millis(100), move || {
                if shared.busy() {
                    return glib::ControlFlow::Continue;
                }
                hold.take();
                glib::ControlFlow::Break
            });
        }
    }
}
