//! The properties dialog (properties.ui), as that of Nautilus (`nautilus-properties.c`): of the selected items, or of the
//! archive when nothing is selected.

use super::{pane::Pane, printable};
use adw::prelude::*;
use eightzip::{
    archive::{Archive, Entry, Job, Properties, Totals, is_tar, read_properties},
    lazyfs::{Item, Kind},
};
use gtk::{gio, glib};
use std::{
    fs,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

/// Up to this many names are listed for several items, as in Nautilus.
const MAX_NAMES: usize = 5;

/// `n` with thousands separators: `135,091`.
pub(super) fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A size as Nautilus writes it: `6 bytes`, or `135.1 kB (135,091 bytes)`.
fn size_text(size: u64) -> String {
    let short = glib::format_size(size);
    let bytes = format!("{} byte{}", grouped(size), if size == 1 { "" } else { "s" });
    if short.ends_with("bytes") || short.ends_with("byte") { bytes } else { format!("{short} ({bytes})") }
}

/// The packed size as a share of the unpacked one.
pub(super) fn ratio_text(packed: u64, size: u64) -> Option<String> {
    (size > 0).then(|| format!("{:.0}%", packed as f64 * 100.0 / size as f64))
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", grouped(n as u64), if n == 1 { one } else { many })
}

/// What a selection holds, as Nautilus writes the contents of a folder.
fn contents_text(items: usize, totals: &Totals) -> String {
    if items == 0 {
        return "Empty folder".into();
    }
    let at_least = if totals.size_unknown { "at least " } else { "" };
    let size = glib::format_size(totals.size);
    if items == 1 {
        format!("1 item, with size {at_least}{size}")
    } else {
        format!("{} items, totalling {at_least}{size}", grouped(items as u64))
    }
}

/// The access that permission bits `rwx` give, as Nautilus describes it.
fn access_text(rwx: u32, folder: bool) -> &'static str {
    let (r, w, x) = (rwx & 4 != 0, rwx & 2 != 0, rwx & 1 != 0);
    match (r, w, folder, x) {
        (true, true, false, _) => "Read and Write",
        (true, true, true, true) => "Create and Delete Files",
        (true, true, true, false) => "Read and Write, No Access",
        (true, false, false, _) => "Read-Only",
        (true, false, true, true) => "Access Files",
        (true, false, true, false) => "List Files Only",
        (false, true, false, _) | (false, true, true, true) => "Write-Only",
        (false, true, true, false) => "Write-Only, No Access",
        (false, false, true, true) => "Access-Only",
        (false, false, _, _) => "None",
    }
}

/// `drwxr-xr-x (755)`, as `ls` writes it, and the number.
fn mode_text(mode: u32, kind: &Kind) -> String {
    format!("{} ({:o})", ls_mode(mode, kind), mode & 0o7777)
}

/// `drwxr-xr-x`, as `ls` writes a mode.
pub(super) fn ls_mode(mode: u32, kind: &Kind) -> String {
    let mut text = String::from(match *kind {
        Kind::Dir => 'd',
        Kind::Symlink => 'l',
        Kind::File => '-',
    });
    for (i, c) in "rwxrwxrwx".chars().enumerate() {
        let on = mode & (1 << (8 - i)) != 0;
        let special = [(2, 0o4000, 's'), (5, 0o2000, 's'), (8, 0o1000, 't')].into_iter().find(|s| s.0 == i);
        text.push(match special.filter(|s| mode & s.1 != 0) {
            Some((_, _, s)) if on => s,
            Some((_, _, s)) => s.to_ascii_uppercase(),
            None if on => c,
            None => '-',
        });
    }
    text
}

fn date_text(time: SystemTime) -> Option<String> {
    let secs = time.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    let date = glib::DateTime::from_unix_local(secs).ok()?;
    date.format("%-d %B %Y, %H:%M:%S").ok().map(Into::into)
}

/// The content type of an item, from its name.
pub(super) fn content_type(item: &Item) -> glib::GString {
    match item.kind {
        Kind::Dir => "inode/directory".into(),
        Kind::Symlink => "inode/symlink".into(),
        Kind::File => gio::content_type_guess(Some(&item.path), None::<&[u8]>).0,
    }
}

/// `Plain text document`, as Nautilus writes the type.
fn type_text(mime: &str) -> String {
    gio::content_type_get_description(mime).into()
}

/// The dialog and its widgets.
#[derive(Clone)]
struct Dialog {
    builder: gtk::Builder,
    dialog: adw::Dialog,
}

impl Dialog {
    fn new() -> Self {
        let builder = gtk::Builder::from_string(include_str!("properties.ui"));
        let dialog = builder.object("dialog").expect("properties.ui has the dialog");
        Self { builder, dialog }
    }

    fn get<T: IsA<glib::Object>>(&self, id: &str) -> T {
        self.builder.object(id).unwrap_or_else(|| panic!("properties.ui has {id}"))
    }

    fn label(&self, id: &str, text: &str) {
        let label: gtk::Label = self.get(id);
        label.set_text(&printable(text));
        label.set_visible(true);
    }

    /// Shows the row `id` with `value`, and its group.
    fn row(&self, id: &str, value: Option<String>) {
        let Some(value) = value else { return };
        let row: adw::ActionRow = self.get(id);
        row.set_subtitle(&printable(&value));
        row.set_visible(true);
        if let Some(group) = row.ancestor(adw::PreferencesGroup::static_type()) {
            group.set_visible(true);
        }
    }

    fn icon(&self, icon: &gio::Icon) {
        self.get::<gtk::Image>("icon").set_from_gicon(icon);
    }

    /// The packed size and the ratio, of a file or of all the files of a selection.
    fn packed(&self, packed: Option<u64>, size: Option<u64>) {
        self.row("packed", packed.map(size_text));
        self.row("ratio", packed.zip(size).and_then(|(p, s)| ratio_text(p, s)));
    }

    /// The permissions of one item, on a page of their own.
    fn permissions(&self, entry: &Entry) {
        let (Some(mode), kind) = (entry.details.mode, entry.item.kind.clone()) else { return };
        let folder = kind == Kind::Dir;
        let access = |shift: u32| access_text(mode >> shift & 7, folder).to_string();
        self.get::<gtk::Label>("permissions").set_text(&access(6));
        self.get::<adw::PreferencesGroup>("permissions_group").set_visible(true);
        self.row("owner", entry.details.user.as_deref().map(String::from));
        self.row("group", entry.details.group.as_deref().map(String::from));
        if entry.details.user.is_none() {
            self.get::<adw::ActionRow>("owner").set_visible(false);
        }
        if entry.details.group.is_none() {
            self.get::<adw::ActionRow>("group").set_visible(false);
        }
        self.row("owner_access", Some(access(6)));
        self.row("group_access", Some(access(3)));
        self.row("others_access", Some(access(0)));
        let executable: adw::SwitchRow = self.get("executable");
        executable.set_active(mode & 0o111 != 0);
        executable.set_visible(kind == Kind::File);
        self.row("mode", Some(mode_text(mode, &kind)));
    }
}

impl Pane {
    /// Shows the properties of the selected items, or of the archive when none is selected.
    pub(super) fn show_properties(self: &Rc<Self>) {
        let Some(archive) = self.archive.borrow().clone() else { return };
        let items: Vec<Item> = self.selected_items().collect();
        let dir = self.dir.borrow().clone();
        let dialog = Dialog::new();
        match &items[..] {
            [] => {
                let p = self.clone();
                glib::spawn_future_local(async move {
                    let (path, password) = (archive.path.clone(), archive.password.borrow().clone());
                    let read = gio::spawn_blocking(move || read_properties(&path, &password)).await;
                    let read = archive.properties(read.unwrap_or_default());
                    archive_properties(&dialog, &archive, &read);
                    dialog.dialog.present(Some(&p.window));
                });
                return;
            }
            [item] => item_properties(&dialog, &archive, item),
            _ => items_properties(&dialog, &archive, &items),
        }
        let parent = if dir.as_os_str().is_empty() { archive.path.clone() } else { archive.path.join(&dir) };
        dialog.row("parent_folder", Some(parent.display().to_string()));
        if let [item] = &items[..] {
            read_link_target(&dialog, &archive, item);
        }
        dialog.dialog.present(Some(&self.window));
    }
}

/// The entry of `item`, unless the archive only implies it.
fn entry_of<'a>(archive: &'a Archive, item: &Item) -> Option<&'a Entry> {
    // The last one, which extracting leaves, when the name is there more than once.
    archive.entries.iter().rev().find(|e| e.item.path == item.path)
}

fn item_properties(dialog: &Dialog, archive: &Archive, item: &Item) {
    let mime = content_type(item);
    dialog.icon(&gio::content_type_get_icon(&mime));
    dialog.label("name", &item.path.file_name().unwrap_or_default().to_string_lossy());
    // Not for folders, as in Nautilus.
    if item.kind != Kind::Dir {
        dialog.label("type", &type_text(&mime));
    }
    let entry = entry_of(archive, item);
    let details = entry.map(|e| e.details.clone()).unwrap_or_default();
    if item.kind == Kind::Dir {
        let totals = archive.totals(std::slice::from_ref(&item.path));
        // Not the folder itself.
        dialog.label("contents", &contents_text(totals.files + totals.folders - 1, &totals));
        dialog.packed(totals.packed.filter(|_| totals.files > 0), Some(totals.size).filter(|_| !totals.size_unknown));
    } else {
        // Tar archives list no size for a symlink: that of its target, as in Nautilus.
        let size = item.size.or(details.target.as_ref().map(|t| t.len() as u64));
        dialog.label("size", &size.map_or("Unknown size".into(), size_text));
        if item.kind == Kind::File {
            dialog.packed(details.packed, item.size);
        }
        // Not that of a folder's own entry, which holds nothing.
        dialog.row("method", details.method.as_deref().map(String::from));
        dialog.row("crc", details.crc.map(|c| format!("{c:08X}")));
    }
    let hard_link = entry.and_then(|e| e.links.get(&e.name));
    let target = details.target.as_ref().or(hard_link).map(|t| t.to_string_lossy().into_owned());
    dialog.row("link_target", target);
    dialog.row("modified", date_text(item.mtime));
    if let Some(entry) = entry {
        dialog.permissions(entry);
    }
}

/// Shows the target of a symlink that 7z and zip archives store as its contents, once read.
fn read_link_target(dialog: &Dialog, archive: &Rc<Archive>, item: &Item) {
    let Some(entry) = entry_of(archive, item).filter(|e| e.item.kind == Kind::Symlink && e.details.target.is_none())
    else {
        return;
    };
    if is_tar(&archive.path) {
        return;
    }
    let (entry, path, password) = (entry.clone(), archive.path.clone(), archive.password.borrow().clone());
    let job = Arc::new(Job::default());
    let j = job.clone();
    // A solid archive can take long: stop when the dialog closes.
    dialog.dialog.connect_closed(move |_| j.cancel());
    let dialog = dialog.clone();
    glib::spawn_future_local(async move {
        let target = gio::spawn_blocking(move || job.link_target(&path, &entry, &password)).await.ok().flatten();
        dialog.row("link_target", target.map(|t| t.to_string_lossy().into_owned()));
    });
}

fn items_properties(dialog: &Dialog, archive: &Archive, items: &[Item]) {
    let types: Vec<_> = items.iter().map(content_type).collect();
    let same = types.iter().all(|t| *t == types[0]);
    dialog.icon(&gio::content_type_get_icon(if same { &types[0] } else { "text/plain" }));
    let names: Vec<_> = items.iter().map(|i| i.path.file_name().unwrap_or_default().to_string_lossy()).collect();
    let name = if items.len() > MAX_NAMES { format!("{} Selected Items", items.len()) } else { names.join(", ") };
    dialog.label("name", &name);
    let paths: Vec<PathBuf> = items.iter().map(|i| i.path.clone()).collect();
    let totals = archive.totals(&paths);
    // Not the selected folders themselves, as in Nautilus.
    let dirs = items.iter().filter(|i| i.kind == Kind::Dir).count();
    dialog.label("contents", &contents_text(totals.files + totals.folders - dirs, &totals));
    dialog.packed(totals.packed.filter(|_| totals.files > 0), Some(totals.size).filter(|_| !totals.size_unknown));
}

fn archive_properties(dialog: &Dialog, archive: &Archive, read: &Properties) {
    let path = &archive.path;
    let mime = gio::content_type_guess(Some(path), None::<&[u8]>).0;
    dialog.icon(&gio::content_type_get_icon(&mime));
    dialog.label("name", &path.file_name().unwrap_or_default().to_string_lossy());
    dialog.label("type", &type_text(&mime));
    let meta = fs::metadata(path).ok();
    if let Some(meta) = &meta {
        dialog.label("size", &size_text(meta.len()));
    }
    let totals = archive.totals(&[]);
    let files = plural(totals.files, "file", "files");
    let folders = plural(totals.folders, "folder", "folders");
    dialog.label("contents", &format!("{files} and {folders}"));
    dialog.row("format", Some(read.format.clone()));
    dialog.row("method", read.method.clone());
    dialog.row("solid", read.solid.map(|s| if s { "Yes" } else { "No" }.into()));
    dialog.row("encrypted", Some(if read.encrypted { "Yes" } else { "No" }.into()));
    let at_least = if totals.size_unknown { "At least " } else { "" };
    dialog.row("unpacked", Some(format!("{at_least}{}", size_text(totals.size))));
    if !totals.size_unknown {
        dialog.row("ratio", meta.as_ref().and_then(|m| ratio_text(m.len(), totals.size)));
    }
    dialog.row("parent_folder", path.parent().map(|p| p.display().to_string()));
    dialog.row("modified", meta.and_then(|m| m.modified().ok()).and_then(date_text));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts() {
        assert_eq!(grouped(135091), "135,091");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_000_000), "1,000,000");
        assert_eq!(size_text(6), "6 bytes");
        assert_eq!(size_text(1), "1 byte");
        assert_eq!(size_text(135091), "135.1\u{a0}kB (135,091 bytes)");
        assert_eq!(ratio_text(25, 100).as_deref(), Some("25%"));
        assert_eq!(ratio_text(0, 0), None);
        assert_eq!(mode_text(0o644, &Kind::File), "-rw-r--r-- (644)");
        assert_eq!(mode_text(0o4755, &Kind::File), "-rwsr-xr-x (4755)");
        assert_eq!(mode_text(0o1777, &Kind::Dir), "drwxrwxrwt (1777)");
        assert_eq!(access_text(6, false), "Read and Write");
        assert_eq!(access_text(5, true), "Access Files");
        assert_eq!(access_text(4, false), "Read-Only");
        assert_eq!(access_text(0, true), "None");
        let totals = Totals { size: 2048, ..Totals::default() };
        assert_eq!(contents_text(3, &totals), "3 items, totalling 2.0\u{a0}kB");
        assert_eq!(contents_text(1, &totals), "1 item, with size 2.0\u{a0}kB");
        assert_eq!(contents_text(0, &totals), "Empty folder");
    }
}
