//! Opening a file of the archive in another application.

use super::pane::Pane;
use adw::prelude::*;
use eightzip::lazyfs::Phase;
use gtk::{gio, glib};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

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

impl Pane {
    /// Serves `path` read-only from the mount, so that an application cannot save changes that would be lost, and
    /// returns it once it is extracted.
    async fn served(self: &Rc<Self>, path: &Path) -> Option<gio::File> {
        let archive = self.archive.borrow().clone()?;
        let paths = vec![path.to_path_buf()];
        let Some((payload, dir)) = self.shared.publish(&archive, &paths) else {
            self.toast("Opening files is unavailable");
            return None;
        };
        payload.set(Phase::Extracting);
        self.shared.opened.borrow_mut().push(payload.clone());
        glib::spawn_future_local(self.clone().serve(archive, payload.clone(), paths, OPENED_IDLE));
        while payload.phase() == Phase::Extracting {
            glib::timeout_future(Duration::from_millis(50)).await;
        }
        (payload.phase() == Phase::Ready).then(|| gio::File::for_path(dir.join(path)))
    }

    /// Opens a file in the application the user chooses, as Open With… in Nautilus: the portal's app chooser.
    pub(super) async fn launch_with(self: Rc<Self>, path: PathBuf) {
        let Some(file) = self.served(&path).await else { return };
        let launcher = gtk::FileLauncher::new(Some(&file));
        launcher.set_always_ask(true);
        if let Err(e) = launcher.launch_future(Some(&self.window)).await
            && !e.matches(gtk::DialogError::Dismissed)
        {
            self.toast(e.message());
        }
    }

    /// Opens a file with its default application (see `served`).
    pub(super) async fn launch(self: Rc<Self>, path: PathBuf) {
        let Some(file) = self.served(&path).await else { return };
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
}
