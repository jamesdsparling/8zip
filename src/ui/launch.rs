//! Opening a file of the archive in another application.

use super::window::Window;
use adw::prelude::*;
use eightzip::lazyfs::Phase;
use gtk::{gio, glib};
use std::{path::PathBuf, rc::Rc, time::Duration};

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

impl Window {
    /// Opens a file with its default application. It is served read-only from the mount, so the application cannot
    /// save changes that would be lost.
    pub(super) async fn launch(self: Rc<Self>, path: PathBuf) {
        let Some(archive) = self.archive.borrow().clone() else { return };
        let paths = vec![path.clone()];
        let Some((payload, dir)) = self.shared.publish(&archive, &paths) else {
            return self.toast("Opening files is unavailable");
        };
        payload.set(Phase::Extracting);
        self.shared.opened.borrow_mut().push(payload.clone());
        glib::spawn_future_local(self.clone().serve(archive, payload.clone(), paths, OPENED_IDLE));
        while payload.phase() == Phase::Extracting {
            glib::timeout_future(Duration::from_millis(50)).await;
        }
        if payload.phase() != Phase::Ready {
            return;
        }
        let file = gio::File::for_path(dir.join(&path));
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
