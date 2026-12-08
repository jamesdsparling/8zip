//! The dialogs that ask or warn the user.

use super::{printable, window::Window};
use adw::prelude::*;
use gtk::gio;
use std::path::Path;

impl Window {
    /// Asks whether to open the file at `path`, which `app` may run or install.
    pub(super) async fn confirm_run(&self, path: &Path, app: &gio::AppInfo) -> bool {
        if !self.window.is_visible() {
            return false;
        }
        // The name comes from the archive: last, so that it can't push the warning out of view or pose as part of it.
        let body = format!(
            "{} may run this file as a program. Only open it if you trust where it came from.\n\nIf it needs other \
             files from the archive, extract it first.\n\n{}",
            app.display_name(),
            printable(&path.file_name().unwrap_or_default().to_string_lossy())
        );
        let dialog = adw::AlertDialog::builder()
            .heading("Open Program?")
            .body(body)
            .close_response("cancel")
            .default_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("open", "_Open")]);
        dialog.set_response_appearance("open", adw::ResponseAppearance::Destructive);
        dialog.choose_future(Some(&self.window)).await == "open"
    }

    /// Tells that files may be missing from the archive at `path`, until the user closes the message.
    pub(super) async fn warn_cut_off(&self, path: &Path) {
        let body = format!(
            "“{}” has no end marker. It may have been cut off, so some files may be missing.",
            printable(&path.file_name().unwrap_or_default().to_string_lossy())
        );
        self.warn("Archive May Be Incomplete", &body).await;
    }

    /// Shows a message until the user closes it.
    pub(super) async fn warn(&self, heading: &str, body: &str) {
        let dialog = adw::AlertDialog::builder().heading(heading).body(body).build();
        dialog.add_response("close", "_Close");
        // After a drag the window may be closed already: then the dialog gets one of its own.
        let _hold = self.shared.app.hold();
        dialog.choose_future(self.window.is_visible().then_some(&self.window)).await;
    }

    /// Asks whether to keep what was extracted from the archive at `path`, although that failed with `error`.
    pub(super) async fn confirm_keep(&self, path: &Path, error: &str) -> bool {
        if !self.window.is_visible() {
            return false;
        }
        // The error can hold names from the archive: last, so that they can't push the warning out of view.
        let error: Vec<String> = error.lines().map(printable).collect();
        let body = format!(
            "“{}” could not be extracted completely. Some files may be missing or corrupt.\n\n{}",
            printable(&path.file_name().unwrap_or_default().to_string_lossy()),
            error.join("\n")
        );
        let dialog = adw::AlertDialog::builder()
            .heading("Keep Extracted Files?")
            .body(body)
            .close_response("delete")
            .default_response("delete")
            .build();
        dialog.add_responses(&[("delete", "_Delete"), ("keep", "_Keep")]);
        dialog.choose_future(Some(&self.window)).await == "keep"
    }

    /// Asks for the password of the archive at `path`. `None` when cancelled or the window is closed.
    pub(super) async fn ask_password(&self, path: &Path, wrong: bool) -> Option<String> {
        if !self.window.is_visible() {
            return None;
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let body = if wrong {
            format!("The password is wrong, or “{name}” is damaged.")
        } else {
            format!("“{name}” is encrypted.")
        };
        let entry = gtk::PasswordEntry::builder().show_peek_icon(true).activates_default(true).build();
        let dialog = adw::AlertDialog::builder()
            .heading("Enter Password")
            .body(body)
            .extra_child(&entry)
            .close_response("cancel")
            .default_response("unlock")
            .focus_widget(&entry)
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("unlock", "_Unlock")]);
        dialog.set_response_appearance("unlock", adw::ResponseAppearance::Suggested);
        (dialog.choose_future(Some(&self.window)).await == "unlock").then(|| entry.text().into())
    }
}
