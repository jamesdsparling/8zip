//! Extracting to a folder on disk or to the mount, and the progress rows with the time left.

use super::{pane::Pane, printable};
use adw::prelude::*;
use eightzip::{
    archive::{Archive, Entry, Job, WRONG_PASSWORD, is_tar},
    lazyfs::{Payload, Phase, remove_tree},
    place::{place, place_each},
};
use gtk::{gio, glib};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

/// What to call the folder for the files from `archive`: its name without the extensions.
fn folder_name(archive: &Path) -> String {
    let name = archive.file_name().unwrap_or_default().to_string_lossy();
    let is_split = |n: &&str| is_tar(archive) || [".7z", ".zip"].iter().any(|e| n.to_lowercase().ends_with(e));
    let name = name.strip_suffix(".001").filter(is_split).unwrap_or(&name);
    let stem = name.split_once(".tar").map_or_else(|| name.rsplit_once('.').map_or(name, |s| s.0), |s| s.0);
    if stem.is_empty() { "archive".into() } else { stem.into() }
}

impl Pane {
    /// Asks for a folder and extracts the selection there (everything when nothing is selected; see `extract_to`).
    pub(super) fn extract_to_chosen(self: &Rc<Self>) {
        // The window may close before the dialog does.
        let (Some(archive), paths) = (self.archive.borrow().clone(), self.selected()) else { return };
        let p = self.clone();
        glib::spawn_future_local(async move {
            let dialog = gtk::FileDialog::builder().title("Extract To").accept_label("Extract").build();
            if let Some(parent) = dialog.select_folder_future(Some(&p.window)).await.ok().and_then(|f| f.path()) {
                p.extract_to(&archive, &paths, &parent, false).await;
            }
        });
    }

    /// Extracts `paths` (everything when empty) into `parent`: a single item as it is, several in a new folder named
    /// after the archive, or with `each` every item by itself. Returns whether it succeeded.
    pub(super) async fn extract_to(&self, archive: &Archive, paths: &[PathBuf], parent: &Path, each: bool) -> bool {
        // The tools drop the `/` of absolute names.
        let depth =
            paths.first().map_or(0, |p| p.strip_prefix("/").unwrap_or(p).components().count().saturating_sub(1));
        let tmp = || parent.join(format!(".8zip-{}", glib::uuid_string_random()));
        let Some((tmp, cut_off)) = self.extract(archive, paths, tmp, None).await else { return false };
        let name = folder_name(&archive.path);
        let placed = match each {
            true => place_each(&tmp, depth, name.as_ref()).map(|p| <[_; 1]>::try_from(p).ok().map(|[p]| p)),
            false => place(&tmp, depth, name.as_ref()).map(Some),
        };
        match &placed {
            Ok(dest) => self.toast(&format!("Extracted to {}", dest.as_deref().unwrap_or(parent).display())),
            Err(e) if tmp.exists() => {
                let body = format!(
                    "The extracted files are in the hidden folder “{}”.\n\n{e}",
                    printable(&tmp.to_string_lossy())
                );
                self.warn("Could Not Move Extracted Files", &body).await;
            }
            Err(e) => {
                self.toast(&e.to_string());
                return false;
            }
        }
        if cut_off {
            self.warn_cut_off(&archive.path).await;
        }
        placed.is_ok()
    }

    /// Extracts `paths` (everything when empty) into the new directory `dest` names, asking for a password when one is
    /// needed. `dest` is called after the prompt, as a name may be taken meanwhile. Returns the directory on success, and
    /// whether the archive may be cut off.
    /// `payload`, when given, holds `dest` and serves each file once it is extracted.
    pub(super) async fn extract(
        &self,
        archive: &Archive,
        paths: &[PathBuf],
        dest: impl Fn() -> PathBuf,
        payload: Option<&Arc<Payload>>,
    ) -> Option<(PathBuf, bool)> {
        let entries = archive.below(paths);
        let encrypted = entries.iter().any(|e| e.encrypted);
        let entries = Arc::new(entries);
        let mut password = archive.password.borrow().clone();
        let mut wrong = false;
        loop {
            if wrong || encrypted && password.is_empty() {
                match self.ask_password(&archive.path, wrong).await {
                    Some(p) => password = p,
                    None => return None,
                }
            }
            let dest = dest();
            match self.run(archive, paths, entries.clone(), &dest, &password, payload).await {
                Ok(cut_off) => {
                    *archive.password.borrow_mut() = password;
                    return Some((dest, cut_off));
                }
                Err(Some(e)) if e == WRONG_PASSWORD => wrong = true,
                Err(e) => {
                    if let Some(e) = e {
                        self.toast(&e);
                    }
                    return None;
                }
            }
        }
    }

    /// Runs one extraction and shows its progress. When it fails, the user may keep what was extracted, which counts as
    /// success. The error is `None` when there is nothing left to tell the user. Returns whether the archive may be cut off.
    pub(super) async fn run(
        &self,
        archive: &Archive,
        paths: &[PathBuf],
        entries: Arc<Vec<Entry>>,
        dest: &Path,
        password: &str,
        payload: Option<&Arc<Payload>>,
    ) -> Result<bool, Option<String>> {
        let mut job = payload.cloned().map_or_else(Job::keeping, Job::serving);
        job.listed = entries.clone();
        let job = Arc::new(job);
        let path = archive.path.clone();
        let what = match paths {
            [] => path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            [one] => one.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            many => format!("{} items", many.len()),
        };
        let label = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::Middle).build();
        let bar = gtk::ProgressBar::new();
        let text = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).hexpand(true).build();
        text.append(&label);
        text.append(&bar);
        let cancel = gtk::Button::builder()
            .icon_name("process-stop-symbolic")
            .tooltip_text("Cancel")
            .css_classes(["flat"])
            .valign(gtk::Align::Center)
            .build();
        let row =
            gtk::Box::builder().spacing(12).margin_start(12).margin_end(12).margin_top(8).margin_bottom(8).build();
        row.append(&text);
        row.append(&cancel);
        self.jobs.append(&row);
        let j = job.clone();
        cancel.connect_clicked(move |_| j.cancel());

        self.shared.running.set(self.shared.running.get() + 1);
        let (worker, to, password) = (job.clone(), dest.to_owned(), password.to_owned());
        // 7zz can't select every name, so don't list them when extracting everything. A drop target needs them, and for
        // tar archives the list leaves out device nodes.
        let everything = paths.is_empty() && payload.is_none() && !is_tar(&archive.path);
        std::thread::spawn(move || {
            let selected = if everything { &[][..] } else { &entries[..] };
            worker.extract(&path, selected, &to, &password)
        });
        let result = loop {
            if let Some(result) = job.result() {
                break result;
            }
            // Browse in Files ended (`Pane::serve_browse`).
            if payload.is_some_and(|p| p.phase() == Phase::Failed) {
                job.cancel();
            }
            let left = job.eta().map_or("estimating time left".into(), |t| format!("{} left", duration(t)));
            label.set_label(&format!("Extracting {what} — {:.0}%, {left}", job.fraction() * 100.0));
            bar.set_fraction(job.fraction());
            glib::timeout_future(Duration::from_millis(100)).await;
        };
        self.jobs.remove(&row);
        let mut result = result.map_err(|e| (!job.is_cancelled()).then_some(e));
        if let Err(error) = &result
            && job.partial()
        {
            // Without an error it was cancelled just after it failed.
            let keep = match error {
                Some(e) => self.confirm_keep(&archive.path, e).await,
                None => false,
            };
            result = if keep {
                Ok(())
            } else {
                let dest = dest.to_owned();
                let _ = gio::spawn_blocking(move || remove_tree(&dest)).await;
                Err(None)
            };
        }
        self.shared.running.set(self.shared.running.get() - 1);
        if let [first, rest @ ..] = &job.missing()[..] {
            let more = if rest.is_empty() { String::new() } else { format!(" and {} more", rest.len()) };
            self.toast(&format!(
                "Not extracted: “{}”{more}. The name has a line break.",
                printable(&first.to_string_lossy())
            ));
        }
        result.map(|()| job.cut_off())
    }
}

fn duration(t: Duration) -> String {
    match t.as_secs() {
        s @ 0..60 => format!("{} s", s + 1),
        s @ 60..3600 => format!("{} min {} s", s / 60, s % 60),
        s => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names() {
        for (archive, name) in [
            ("a.7z", "a"),
            ("a.7z.001", "a"),
            ("a.b.ZIP.001", "a.b"),
            ("a.tar.gz.001", "a"),
            ("a.tgz.001", "a"),
            ("a.b.001", "a.b"),
            (".zip", "archive"),
        ] {
            assert_eq!(folder_name(Path::new(archive)), name, "{archive}");
        }
    }
}
