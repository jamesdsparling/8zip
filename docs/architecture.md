# Architecture decisions

Decided 2026-12-03, from spikes run against real file managers (`tools/e2e/`).

## Drag-out: a lazy FUSE mount

Dragged entries are published on a read-only FUSE mount (`$XDG_RUNTIME_DIR/8zip`). Names and sizes exist at once;
reading a file blocks until the extraction started by the drop has finished that file (`src/lazyfs.rs`).

Dragged items whose names aren't UTF-8 are published a second time under substitute names, because the document portal,
which GTK targets use, leaves such names out.

The portal takes no symlinks either: GTK follows them when it hands over the files, and if one can't be read yet (any link
before the drop), the target gets nothing. So the portal's list has the other dragged items only, and a message names the
links a drop left out. `text/uri-list`, which Thunar and Nemo read, has everything. Links dragged without anything else
are offered only there, so that Nautilus gets them, but a sandboxed one doesn't.

The tools' output tells which files are complete (`Log` in `src/archive/job.rs`). These wait for the whole extraction:

- the last file in a tar archive that isn't empty, so that an archive whose damage only shows at its end can't be
  served completely;
- everything, when a tool may touch a finished file again: the archive stores a file more than once, has hard links with
  their own copy of the contents (bsdtar writes them to the linked file again), or has names with `..` (7zz drops it);
- hard links and the files they link to;
- files whose extracted size differs from the listed one, and names the tool prints differently.

When the extraction fails, files the target has already copied stay there, and reading any other gives an I/O error:
Nautilus shows "Error while copying" for that file (empty in the destination at that point; tested with a truncated
`.tar.gz`, and with one damaged file in a `.7z` and a `.zip`). Damage that only a checksum shows is found after the
files before it were served, so those can be corrupt.

| Approach | Nautilus 50 | Thunar 4.20 | Nemo 6.6 | Dolphin 26.04 |
|---|---|---|---|---|
| Answer the data request late, after extracting | works, 45 s delay too | drop refused | drop refused | nothing copied |
| **Lazy FUSE files** (chosen) | works, 45 s delay too | works | works | inconclusive |

- Targets ask for the file list while hovering (Nautilus: `gtk_drop_target_set_preload`), so extracting "on request"
  would extract on hover. GTK3 refuses the drop without that answer.
- Dolphin is inconclusive: in the headless harness it does not copy ordinary existing files either (issue 2).
- XDS (`XdndDirectSave0`, where the target names the destination) is in Thunar, Nemo and xarchiver but not in GTK4
  Nautilus, and is built on X11 window properties. Ark → Dolphin uses a private D-Bus call
  (`application/x-kde-ark-dndextract-*`); we could offer it as well.
- Reads before the drop fail after 500 ms, so a file manager sniffing types on hover never triggers extraction.
- Costs: a drop is written twice (cache, then destination), and FUSE (`fusermount3`) is required.

## Copy and paste: the same mount

Ctrl+C in the list publishes the selection on the mount as a drag does and puts the same offer on the clipboard, plus
`x-special/gnome-copied-files`, which Nemo needs (Nautilus prefers it too). Nothing is extracted until a target first
reads a file: the payload starts as `Evicted`, as if extracted and removed after a drop. Once the clipboard holds
something else (`Shared::watch_clipboard`), files never pasted are removed at once, and pasted ones once the targets
have stopped reading them. On Wayland the clipboard dies with the application, so it doesn't linger for it.
Ctrl+C acts only while the list has the focus: application shortcuts come first, and would take it from text fields.

`tools/e2e/copy.sh` pastes into Nautilus and Dolphin. Thunar and Nemo (GTK 3) never enable Paste in the headless sway,
not even for files copied in Nautilus.

## Browse in Files: the same mount, the whole archive

Browse in Files (header bar and main menu, `src/ui/browse.rs`) publishes the whole archive on the mount, in a folder
named after it (`<n>/<archive name>`), and opens that with `org.freedesktop.FileManager1.ShowFolders`, or the default
application for folders without it. Nautilus then brings search, tree and grid views, thumbnails and tabs; 8zip's own
window keeps what is specific to archives. Measured in `docs/browse-in-files.md`.

- As for a copy, the payload starts as `Evicted`: the first read extracts the whole archive in one pass into the cache
  (`~/.cache/8zip/drag/<n>`, on disk, not the runtime directory, which is in memory), with the progress, the time left
  and Cancel in 8zip's window. Nautilus reads every image in a folder for thumbnails and sniffs the type of other files,
  so a partial extraction would rarely save anything. Above 2 GB unpacked it asks first, with the size.
- It ends on Cancel, when the extraction fails, and once the window no longer shows the archive (closed, or another one
  opened) and nothing has read the folder for 10 s (`lazyfs::IDLE`): a running extraction is cancelled (setting the
  payload `Failed` makes `Pane::run` cancel the job), the folder is taken off the mount and the cache removed, partial or
  not. While it lasts, the files are removed after 10 minutes without a read and extracted again on the next.
- Reads keep the application running after its last window closes, as drops do (`Shared::linger`). When it ends, the mount
  is unmounted lazily without waiting (`LazyFs::detach`): dropping the session waits up to 5 s for the connection to end,
  which a file manager showing a folder on the mount delays for the whole 5 s. The cache goes with it.
- After a crash the mount is left ("Transport endpoint is not connected") and so is the cache: the next start unmounts
  and removes both, as for drags (`Shared::mount`).

`tools/e2e/browse.sh` covers the folder, thumbnails, a drag out of Nautilus, Cancel, closing, the idle end, a crash and
the question above 2 GB.

## Backends: the right tool per format, two of them

`7zz` for everything except tar, `bsdtar` (libarchive) for `.tar` and `.tar.*` (`src/archive/`). `7zz` lists a
`.tar.gz` as one inner `.tar`. For gzip, bzip2, xz and zstd, `7zz` decompresses the tar archive and `bsdtar` reads its
output: `bsdtar` doesn't check the gzip checksum, and can stop reading before the last checksum of the others. Both run
as subprocesses: cancelling is a kill, and a crash in a decoder cannot take the GUI down. Progress is `7zz`'s
percentage, or the share of a tar archive read so far.

After extracting an uncompressed tar archive, GNU `tar` lists it once more: `bsdtar` reports success when it stops early,
at a block of zeros or where the archive is cut off between two files. Zeros with data after them are an error. A missing
end marker is only a warning, as a complete archive from some tools looks the same.

Extraction always goes to a new directory and refuses an existing one, so it never overwrites anything.
The result is then moved into place with a rename that can't replace anything (`src/place.rs`): a single top-level item
by itself and several in a new folder named after the archive (`8z -x`), or each item by itself (`8z -X`). A taken
name gets the next free one, `a (2)`. Items that can't be moved stay in the new folder.

## Language: Rust, gtk4-rs, libadwaita

`fuser` and the GTK bindings cover everything needed; nothing found so far needs another language.

## GUI: a `Window` with a `Pane`, their methods split by area

`src/main.rs` only starts the application and handles the command-line options. The GUI is in `src/ui/`. `window.rs`
defines `Window`: the window, its header bar (open, up, extract, the menu, the path bar) and one `Pane`. `pane.rs`
defines `Pane`, one archive and its view, as Nautilus's `NautilusWindowSlot`: the archive, the folder shown and its
history, the list, its toasts and the progress rows of its jobs. After listing a folder the pane calls `Pane::shown`,
through which the window updates its header. Each other module adds the `Pane` or `Window` methods of one area, so that
a feature touches few files:

- `entry.rs`: `Entry`, a row of the list, a `glib::Object` with the columns as properties (`name`, `is-dir`, `size`,
  `mtime`, `icon`). `cell.rs`: `NameCell`, the widget of a cell (icon and label), which drags start from.
- `list.rs`: the list model, columns, sorting, zoom classes, selection and filling a folder.
- `navigate.rs`: opening an archive (with its password) and moving between folders, with the back and forward history.
- `path_bar.rs` (`Window`): the path bar, the location entry and their actions.
- `menu.rs` and `menu.ui`: the main menu and the application actions (zoom, hidden files, quit). `keys.rs`: the
  keyboard shortcuts, one table that sets the keys of the actions and fills the shortcuts dialog. Actions are declared
  with `gio::ActionEntry` lists; menus are GtkBuilder `.ui` files. `mod.rs`: what the application sets up once it starts.
- `drag.rs`: drag-out, copying to the clipboard, and serving dropped or pasted files from the mount. `launch.rs`:
  opening a file in another application.
- `extract.rs`: extraction and its progress rows. `dialogs.rs`: the dialogs that ask or warn.
- `properties.rs` and `properties.ui`: the properties dialog (Ctrl+I), laid out as that of Nautilus, of the selected
  items or of the archive. The per-entry fields (packed size, method, CRC, permissions, owner, link target) are
  `Details` in `src/archive.rs`, filled by each listing; what only the archive file states (format, solid, methods)
  is read when the dialog opens, with `7zz l -x!*`, which lists no entries.
- `shared.rs`: the state all windows share, such as the mount and the copied files.
