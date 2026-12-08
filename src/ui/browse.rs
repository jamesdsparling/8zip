//! Browse in Files: the whole archive as a read-only folder on the mount, shown in the file manager. The first read of
//! a file extracts the whole archive into the cache on disk, with its progress in the pane: file managers read every
//! image in a folder for thumbnails and sniff the type of other files, so a partial extraction would hardly save anything
//! (docs/browse-in-files.md).

use super::{pane::Pane, printable};
use adw::prelude::*;
use eightzip::{
    archive::Archive,
    lazyfs::{IDLE, Payload, Phase, remove_tree},
};
use gtk::{gio, glib};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

/// Above this size, the user is asked first: it is extracted all at once, which takes up to a minute per 3 GB.
const LARGE: u64 = 2_000_000_000;
/// The extracted files are removed after this long without a read, and extracted again on the next.
const KEEP: Duration = Duration::from_secs(600);

/// The archive a pane offers to the file manager.
pub(super) struct Browsed {
    archive: Rc<Archive>,
    payload: Arc<Payload>,
    /// On the mount.
    dir: PathBuf,
}

impl Pane {
    /// Shows the archive in the file manager, mounting it first unless it is already.
    pub(super) fn browse(self: &Rc<Self>) {
        let Some(archive) = self.archive.borrow().clone() else { return };
        let this = self.clone();
        glib::spawn_future_local(async move {
            let mounted = this.browsed.borrow().as_ref().and_then(|b| {
                (Rc::ptr_eq(&b.archive, &archive) && b.payload.phase() != Phase::Failed).then(|| b.dir.clone())
            });
            let dir = match mounted {
                Some(dir) => dir,
                None => {
                    if !this.confirm_large(&archive).await {
                        return;
                    }
                    let Some((payload, dir)) = this.shared.publish_archive(&archive) else {
                        this.toast("Browsing in Files is unavailable");
                        return;
                    };
                    // Extracted on the first read.
                    payload.set(Phase::Evicted);
                    let browsed = Browsed { archive: archive.clone(), payload: payload.clone(), dir: dir.clone() };
                    *this.browsed.borrow_mut() = Some(browsed);
                    glib::spawn_future_local(this.clone().serve_browse(archive, payload));
                    dir
                }
            };
            this.show_folder(&dir).await;
        });
    }

    /// Asks whether to browse an archive that is larger than `LARGE` unpacked.
    async fn confirm_large(&self, archive: &Archive) -> bool {
        let size = archive.totals(&[]).size;
        if size <= LARGE {
            return true;
        }
        // The name comes from the archive: last, so that it can't push the text out of view.
        let body = format!(
            "Opening a folder with files in it extracts the whole archive to a cache on disk, which takes {} of space. \
             Until that is done, the folder may be slow to appear.\n\n{}",
            glib::format_size(size),
            printable(&archive.path.file_name().unwrap_or_default().to_string_lossy())
        );
        let dialog = adw::AlertDialog::builder()
            .heading("Browse Large Archive?")
            .body(body)
            .close_response("cancel")
            .default_response("browse")
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("browse", "_Browse")]);
        dialog.set_response_appearance("browse", adw::ResponseAppearance::Suggested);
        dialog.choose_future(Some(&self.window)).await == "browse"
    }

    /// Opens `dir` in the file manager, through the interface Nautilus and others offer, or else the default application
    /// for folders.
    async fn show_folder(&self, dir: &Path) {
        let uri = gio::File::for_path(dir).uri();
        let context = WidgetExt::display(&self.window).app_launch_context();
        // So that the file manager's window may take the focus.
        let token = context.startup_notify_id(None::<&gio::AppInfo>, &[]).unwrap_or_default();
        let args = (vec![uri.to_string()], token.to_string()).to_variant();
        let shown = match gio::bus_get_future(gio::BusType::Session).await {
            Ok(bus) => bus
                .call_future(
                    Some("org.freedesktop.FileManager1"),
                    "/org/freedesktop/FileManager1",
                    "org.freedesktop.FileManager1",
                    "ShowFolders",
                    Some(&args),
                    None,
                    gio::DBusCallFlags::NONE,
                    -1,
                )
                .await
                .map(|_| ()),
            Err(e) => Err(e),
        };
        if shown.is_err()
            && let Err(e) = gio::AppInfo::launch_default_for_uri_future(&uri, Some(&context)).await
        {
            self.toast(&format!("Could not open the folder: {}", e.message()));
        }
    }

    /// Whether the pane still shows `archive`.
    fn shows(&self, archive: &Rc<Archive>) -> bool {
        self.archive.borrow().as_ref().is_some_and(|a| Rc::ptr_eq(a, archive))
    }

    /// Extracts the archive when it is first read, and again after the files were removed for not being read for `KEEP`.
    /// Ends on Cancel, when the extraction fails, when the application's last window closes, or once the pane no longer
    /// shows the archive and nothing has read it for `IDLE`: then cancels a running extraction, takes the folder off the
    /// mount and removes the files. Says so if the window is still open.
    async fn serve_browse(self: Rc<Self>, archive: Rc<Archive>, payload: Arc<Payload>) {
        let version = || std::fs::metadata(&archive.path).and_then(|m| Ok((m.len(), m.modified()?))).ok();
        let mounted = version();
        // Quitting ends it at once, rather than keeping the application running without a window until the extraction
        // ends (`Shared::linger`).
        let p = payload.clone();
        let quit = self.shared.app.connect_window_removed(move |app, _| {
            if app.windows().is_empty() {
                p.set(Phase::Failed);
            }
        });
        // Ends it by failing reads, which also cancels the extraction (`Pane::run`).
        let (this, a, p) = (self.clone(), archive.clone(), payload.clone());
        glib::spawn_future_local(async move {
            while p.phase() != Phase::Failed {
                if !this.shows(&a) && p.unused(IDLE) {
                    p.set(Phase::Failed);
                }
                glib::timeout_future_seconds(1).await;
            }
        });
        let mut warn = true;
        'serve: loop {
            while payload.phase() == Phase::Evicted {
                glib::timeout_future(Duration::from_millis(100)).await;
            }
            // The file manager was told the old names and sizes.
            if payload.phase() == Phase::Failed || version() != mounted {
                break;
            }
            let extracted = self.extract(&archive, &[], || payload.data.clone(), Some(&payload)).await;
            let Some((_, cut_off)) = extracted.filter(|_| payload.phase() != Phase::Failed) else { break };
            payload.set(Phase::Ready);
            if cut_off && std::mem::take(&mut warn) {
                let (this, archive) = (self.clone(), archive.clone());
                glib::spawn_future_local(async move { this.warn_cut_off(&archive.path).await });
            }
            loop {
                glib::timeout_future_seconds(1).await;
                if payload.phase() == Phase::Failed {
                    break 'serve;
                }
                let p = payload.clone();
                if gio::spawn_blocking(move || p.evict(KEEP)).await.unwrap_or(false) {
                    break;
                }
            }
        }
        payload.set(Phase::Failed);
        if let Some(mount) = self.shared.mount.borrow().as_ref() {
            mount.unpublish(&payload);
        }
        let data = payload.data.clone();
        let _ = gio::spawn_blocking(move || remove_tree(&data)).await;
        self.shared.app.disconnect(quit);
        {
            let mut browsed = self.browsed.borrow_mut();
            if browsed.as_ref().is_some_and(|b| Arc::ptr_eq(&b.payload, &payload)) {
                browsed.take();
            }
        }
        // The file manager may still show the folder, which is gone.
        if self.window.is_visible() {
            let name = archive.path.file_name().unwrap_or_default().to_string_lossy();
            self.toast(&format!("Browsing {} ended", printable(&name)));
        }
    }
}
