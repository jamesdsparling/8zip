//! State shared by all windows: the drag mount and its cache.

use adw::prelude::*;
use eightzip::{
    archive::Archive,
    lazyfs::{Item, LazyFs, Payload, Phase, remove_tree},
};
use gtk::glib;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    process::Command,
    rc::Rc,
    sync::Arc,
};

/// State shared by all windows. The application is single-instance, so it owns its mount and cache.
pub(crate) struct Shared {
    pub(crate) app: adw::Application,
    pub(crate) mount: RefCell<Option<LazyFs>>,
    pub(crate) drags: Cell<u32>,
    pub(crate) running: Cell<u32>,
    /// Files opened in other applications.
    pub(crate) opened: RefCell<Vec<Arc<Payload>>>,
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
        let mount = self.mount.borrow();
        let n = self.drags.replace(self.drags.get() + 1);
        let payload = Payload::new(Self::cache().join(n.to_string()));
        // Directories the archive only implies appear through their contents.
        let items: Vec<Item> = archive.below(paths).into_iter().map(|e| e.item).collect();
        let dir = mount.as_ref()?.publish(&items, &payload);
        Some((payload, dir))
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
