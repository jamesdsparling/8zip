//! Opening archives and moving between their folders, with the history of the back and forward buttons.

use super::{list::item_of, pane::Pane};
use adw::prelude::*;
use eightzip::{
    archive::{Archive, Job, WRONG_PASSWORD},
    lazyfs::Kind,
};
use gtk::{gio, glib};
use std::{
    cell::Cell,
    collections::HashSet,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

fn exists(archive: &Archive, path: &Path) -> bool {
    path.as_os_str().is_empty() || archive.item(path).is_some()
}

impl Pane {
    /// The path of the archive followed by the folder shown in it.
    pub(super) fn location(&self) -> Option<PathBuf> {
        Some(self.archive.borrow().as_ref()?.path.components().chain(self.dir.borrow().components()).collect())
    }

    /// Goes to a path in this archive or another one. A folder on disk opens in the file manager.
    pub(super) async fn go(self: Rc<Self>, path: PathBuf) {
        let missing = || self.toast(&format!("Not found: {}", path.display()));
        let archive = self.archive.borrow().clone();
        if let Some(archive) = archive
            && let Ok(inside) = path.strip_prefix(&archive.path)
        {
            return if exists(&archive, inside) { self.reveal(inside) } else { missing() };
        }
        if path.is_dir() {
            let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(&path)));
            if let Err(e) = launcher.launch_future(Some(&self.window)).await
                && !e.matches(gtk::DialogError::Dismissed)
            {
                self.toast(e.message());
            }
            return;
        }
        match path.ancestors().find(|p| p.is_file()) {
            Some(file) => {
                let inside = path.strip_prefix(file).unwrap_or(Path::new("")).to_path_buf();
                self.open(gio::File::for_path(file), inside, None);
            }
            None => missing(),
        }
    }

    /// Shows the folder at `path` in the archive. A file is selected in its folder instead.
    pub(super) fn reveal(self: &Rc<Self>, path: &Path) {
        let Some(archive) = self.archive.borrow().clone() else { return };
        let Some(parent) = path.parent().filter(|_| archive.item(path).is_some_and(|i| i.kind != Kind::Dir)) else {
            return self.show(path.into());
        };
        self.show(parent.into());
        let position =
            (0..self.selection.n_items()).find(|n| item_of(self.selection.item(*n)).is_some_and(|i| i.path == path));
        if let Some(n) = position {
            self.view.scroll_to(n, None, gtk::ListScrollFlags::SELECT | gtk::ListScrollFlags::FOCUS, None);
        }
    }

    /// Opens an archive at the path `inside` it. With `extract_here`, also extracts it next to itself and then closes the
    /// window; with `Some(true)`, each top-level item by itself.
    pub(crate) fn open(self: &Rc<Self>, file: gio::File, inside: PathBuf, extract_here: Option<bool>) {
        self.load(file, inside, extract_here, None);
    }

    /// Lists the archive shown again, as F5 reloads a folder in Nautilus: the folder stays, or the nearest one above it
    /// that is still there, with its selection and, if it stayed, its scroll position. The history stays too.
    pub(super) fn reload(self: &Rc<Self>) {
        if self.stack.visible_child_name().as_deref() != Some("list") {
            return;
        }
        let Some(archive) = self.archive.borrow().clone() else { return };
        let visit = self.visit();
        self.load(gio::File::for_path(&archive.path), visit.dir.clone(), None, Some(visit));
    }

    /// `open`, or with `reload`, `reload` from the folder left. Cancels the archive still being opened, if any: it neither
    /// replaces this one nor resets the history once it is listed.
    fn load(self: &Rc<Self>, file: gio::File, inside: PathBuf, extract_here: Option<bool>, reload: Option<Visit>) {
        let Some(path) = file.path() else { return self.toast("Only local archives can be opened") };
        let job = Arc::new(Job::default());
        if let Some(older) = self.opening.replace(Some(job.clone())) {
            older.cancel();
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let parent = path.parent().unwrap_or(Path::new("/"));
            let mut extract_here = extract_here;
            if let (Some(archive), Some(each)) = (Archive::unlisted(&path), extract_here) {
                this.stack.set_visible_child_name("extracting");
                let extracted = this.extract_to(&archive, &[], parent, each).await;
                // Unless another archive was opened meanwhile, or is being opened.
                if job.is_cancelled() || this.stack.visible_child_name().as_deref() != Some("extracting") {
                    return;
                }
                if extracted {
                    return this.window.close();
                }
                extract_here = None;
            }
            this.loading.set_opacity(0.0);
            this.loading.set_fraction(0.0);
            this.stack.set_visible_child_name("loading");
            let (j, bar) = (job.clone(), this.loading.clone());
            let progress = glib::timeout_add_local(Duration::from_millis(100), move || {
                // The bar is the later archive's.
                if j.is_cancelled() {
                    return glib::ControlFlow::Continue;
                }
                // Only tar archives have progress.
                bar.set_opacity(if j.fraction() > 0.0 { 1.0 } else { 0.0 });
                bar.set_fraction(j.fraction());
                glib::ControlFlow::Continue
            });
            let mut password = String::new();
            let opened = loop {
                let (j, p, pw) = (job.clone(), path.clone(), password.clone());
                let opened = gio::spawn_blocking(move || j.open(&p, &pw))
                    .await
                    .unwrap_or_else(|_| Err("Could not read the archive".into()));
                if job.is_cancelled() {
                    break Err(None);
                }
                if !opened.as_ref().is_err_and(|e| e == WRONG_PASSWORD) {
                    break opened.map_err(Some);
                }
                match this.ask_password(&path, !password.is_empty()).await {
                    Some(_) if job.is_cancelled() => break Err(None),
                    Some(p) => password = p,
                    None => break Err(None),
                }
            };
            progress.remove();
            // Another archive is being opened, or was: this one leaves the window to it.
            if job.is_cancelled() {
                return;
            }
            this.opening.take();
            let mut inside = inside;
            if let (Ok(a), Some(_)) = (&opened, &reload) {
                inside = inside.ancestors().find(|p| exists(a, p)).unwrap_or(Path::new("")).to_path_buf();
            }
            let opened = opened.and_then(|a| {
                let missing = || Some(format!("Not found: {}", path.join(&inside).display()));
                if exists(&a, &inside) { Ok(a) } else { Err(missing()) }
            });
            match opened {
                Ok(archive) => {
                    let archive = Rc::new(archive);
                    *this.archive.borrow_mut() = Some(archive.clone());
                    if let Some(visit) = reload {
                        let scroll = (inside == visit.dir).then_some(visit.scroll);
                        // The history keeps only the folders still in the archive, and none twice in a row; after
                        // falling back to a folder above, it must not lead to the folder shown either.
                        let empty = this.back.borrow().is_empty() && this.forward.borrow().is_empty();
                        let present = if empty { HashSet::new() } else { archive.paths() };
                        for history in [&this.back, &this.forward] {
                            let mut history = history.borrow_mut();
                            history.retain(|v| v.dir.as_os_str().is_empty() || present.contains(v.dir.as_path()));
                            history.dedup_by(|a, b| a.dir == b.dir);
                            while history.last().is_some_and(|v| v.dir == inside) {
                                history.pop();
                            }
                        }
                        this.fill(inside);
                        // The loading page took the focus away; as in Nautilus, the list has it after a reload.
                        this.view.grab_focus();
                        return this.restore(visit.selected, scroll);
                    }
                    // A folder of the archive shown before is none of this one's.
                    this.dir.take();
                    this.reveal(&inside);
                    this.back.take();
                    this.forward.take();
                    // Again, as the window shows the state of the history.
                    (this.shown.borrow())(&this);
                    if let Some(each) = extract_here
                        && this.extract_to(&archive, &[], parent, each).await
                    {
                        // Unless another archive was opened meanwhile, or is being opened.
                        let shown = this.archive.borrow().as_ref().is_some_and(|a| Rc::ptr_eq(a, &archive));
                        if shown && this.stack.visible_child_name().as_deref() == Some("list") {
                            this.window.close();
                        }
                    }
                }
                Err(e) => {
                    this.stack.set_visible_child_name(if this.archive.borrow().is_some() { "list" } else { "empty" });
                    if let Some(e) = e {
                        this.toast(&e);
                    }
                    // A failed or cancelled reload leaves the list as it was, with the focus.
                    if reload.is_some() {
                        this.view.grab_focus();
                    }
                }
            }
        });
    }

    /// Shows a folder of the archive, which the back button returns from. As in Nautilus (`determine_new_selection` in
    /// `nautilus-window-slot.c`), going up selects the folder it came from. Nautilus 50 also gives the folder back the
    /// scroll position it had when it was last left, if the back button can return to it; otherwise it scrolls to the
    /// folder it came from.
    pub(super) fn show(self: &Rc<Self>, dir: PathBuf) {
        if self.archive.borrow().is_none() {
            return;
        }
        let from = self.dir.borrow().clone();
        let came_from = came_from(&from, &dir);
        let scroll =
            came_from.as_ref().and_then(|_| self.back.borrow().iter().rev().find(|v| v.dir == dir).map(|v| v.scroll));
        if from != dir {
            let visit = self.visit();
            self.back.borrow_mut().push(visit);
            self.forward.take();
        }
        self.fill(dir.clone());
        self.restore(came_from.into_iter().collect(), scroll);
    }

    /// Goes back in the folder history, or forward with `back` false. Does nothing at its end, or while another archive
    /// opens. As in Nautilus, the folder gets back its scroll position and the selection it had when it was left; going
    /// back up selects the folder it came from instead.
    pub(super) fn step(self: &Rc<Self>, back: bool) {
        if self.stack.visible_child_name().as_deref() != Some("list") {
            return;
        }
        let (source, other) = if back { (&self.back, &self.forward) } else { (&self.forward, &self.back) };
        let Some(visit) = source.borrow_mut().pop() else { return };
        let left = self.visit();
        let came_from = came_from(&left.dir, &visit.dir).filter(|_| back || visit.selected.is_empty());
        other.borrow_mut().push(left);
        self.fill(visit.dir);
        self.restore(came_from.map_or(visit.selected, |c| vec![c]), Some(visit.scroll));
    }

    /// The folder shown, with its selection and scroll position, to come back to.
    fn visit(&self) -> Visit {
        // Before a pending restore, the list is still where the previous folder left it.
        let pending = self.restoring.borrow().as_ref().map(|(_, scroll)| *scroll);
        let scroll = pending.unwrap_or_else(|| self.view.vadjustment().map_or(0.0, |a| a.value()));
        Visit { dir: self.dir.borrow().clone(), selected: self.selected(), scroll }
    }

    /// Selects the items at `paths` that are in the list and puts the list's cursor on the first of them, focusing it
    /// only if a row had the focus. With `scroll`, scrolls the list there; otherwise to that first item if it is out of
    /// view.
    fn restore(self: &Rc<Self>, paths: Vec<PathBuf>, scroll: Option<f64>) {
        if let Some((id, _)) = self.restoring.take() {
            id.remove();
        }
        let set = gtk::Bitset::new_empty();
        let wanted: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
        for n in 0..self.selection.n_items() {
            if item_of(self.selection.item(n)).is_some_and(|i| wanted.contains(i.path.as_path())) {
                set.add(n);
            }
        }
        if let Some(scroll) = scroll {
            // Until the list has laid out the new rows, its height and their positions are the old folder's. The next
            // frame lays them out; the one after starts with them in place, and scrolls before its own layout.
            let frames = Cell::new(0);
            let id = self.view.add_tick_callback(glib::clone!(
                #[weak(rename_to = p)]
                self,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move |view, _| {
                    frames.set(frames.get() + 1);
                    if frames.get() < 2 {
                        return glib::ControlFlow::Continue;
                    }
                    if let Some(adjustment) = view.vadjustment() {
                        adjustment.set_value(scroll);
                    }
                    p.restoring.take();
                    glib::ControlFlow::Break
                }
            ));
            *self.restoring.borrow_mut() = Some((id, scroll));
        }
        if !set.is_empty() {
            let keep = gtk::ScrollInfo::new();
            keep.set_enable_vertical(false);
            keep.set_enable_horizontal(false);
            let info = scroll.map(|_| keep);
            // After `fill`, the list itself has the focus, as in Nautilus, where no row shows the focus ring in the
            // folder it goes to, but the next key goes on from the row selected. GTK 4.22 also focuses that row here
            // when the list itself has the focus (newer GTK doesn't): the list gets it back, keeping its cursor there.
            let root = self.view.root();
            let list = root
                .as_ref()
                .and_then(|r| r.focus())
                .filter(|f| f.css_name() == "listview" && f.is_ancestor(&self.view));
            self.view.scroll_to(set.minimum(), None, gtk::ListScrollFlags::FOCUS, info);
            if let (Some(root), Some(list)) = (root, list) {
                root.set_focus(Some(&list));
            }
        }
        self.selection.set_selection(&set, &gtk::Bitset::new_range(0, self.selection.n_items()));
    }
}

/// A folder of the history, with what the list showed when it was left.
pub(super) struct Visit {
    dir: PathBuf,
    selected: Vec<PathBuf>,
    scroll: f64,
}

/// The folder in `to` that holds `from`, when going from `from` up to `to`.
fn came_from(from: &Path, to: &Path) -> Option<PathBuf> {
    let inside = from.strip_prefix(to).ok()?;
    Some(to.join(inside.components().next()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn came_from_the_folder_below() {
        let p = |s: &str| PathBuf::from(s);
        assert_eq!(came_from(&p("a/b/c"), &p("a")), Some(p("a/b")));
        assert_eq!(came_from(&p("a/b"), &p("")), Some(p("a")));
        assert_eq!(came_from(&p("a"), &p("a")), None);
        assert_eq!(came_from(&p("a"), &p("a/b")), None);
        assert_eq!(came_from(&p("ab"), &p("a")), None);
    }
}
