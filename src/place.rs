//! Moves extracted files into place. Knows nothing about archives.
use crate::lazyfs::remove_tree;
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, ErrorKind},
    os::unix::{ffi::OsStringExt, fs::PermissionsExt},
    path::{Path, PathBuf},
};

/// Moves what was extracted into the temporary directory `tmp` next to it, and removes `tmp`. A single item moves as it
/// is, several in a directory called `name`. Both are looked for `depth` directories down. Returns the new path. On
/// failure, `tmp` stays with everything in it.
pub fn place(tmp: &Path, depth: usize, name: &OsStr) -> io::Result<PathBuf> {
    place_with(rename_new, tmp, depth, name)
}

/// `rename` must never replace anything. Some file systems, such as NFS, can't do that: there, a single file stays in a
/// directory called `name`, as does any item that can't be moved.
fn place_with(rename: Rename, tmp: &Path, depth: usize, name: &OsStr) -> io::Result<PathBuf> {
    let root = descend(tmp, depth)?;
    let parent = tmp.parent().unwrap_or(Path::new("/"));
    let single = only_child(&root)?;
    let moved = single.and_then(|i| move_to_free(rename, &i, parent, i.file_name().unwrap_or(name)).ok());
    let placed = moved.map_or_else(|| move_to_free(rename, &root, parent, name), Ok)?;
    let _ = remove_tree(tmp);
    Ok(placed)
}

/// Like `place`, but moves each item out by itself, even when there are several. Items that can't be moved stay in a
/// directory called `name`. Returns the new paths. On failure, the items already moved stay where they are, and `tmp`
/// with the rest.
pub fn place_each(tmp: &Path, depth: usize, name: &OsStr) -> io::Result<Vec<PathBuf>> {
    place_each_with(rename_new, tmp, depth, name)
}

fn place_each_with(rename: Rename, tmp: &Path, depth: usize, name: &OsStr) -> io::Result<Vec<PathBuf>> {
    let root = descend(tmp, depth)?;
    let parent = tmp.parent().unwrap_or(Path::new("/"));
    let mut items = fs::read_dir(&root)?.map(|e| e.map(|e| e.path())).collect::<io::Result<Vec<_>>>()?;
    items.sort();
    let mut placed: Vec<_> =
        items.iter().filter_map(|i| move_to_free(rename, i, parent, i.file_name().unwrap_or(name)).ok()).collect();
    if placed.len() < items.len() {
        placed.push(move_to_free(rename, &root, parent, name)?);
    }
    let _ = remove_tree(tmp);
    Ok(placed)
}

/// Follows single directories `depth` levels down from `tmp`.
fn descend(tmp: &Path, depth: usize) -> io::Result<PathBuf> {
    let mut root = tmp.to_owned();
    for _ in 0..depth {
        match only_child(&root)? {
            Some(dir) if dir.symlink_metadata()?.is_dir() => root = dir,
            _ => break,
        }
    }
    Ok(root)
}

fn only_child(dir: &Path) -> io::Result<Option<PathBuf>> {
    let mut entries = fs::read_dir(dir)?;
    let first = entries.next().transpose()?;
    Ok(first.filter(|_| entries.next().is_none()).map(|e| e.path()))
}

/// Moves `from` into `parent` as `name`, or as `name (2)` and so on when that is taken. Shortens names that get too long.
fn move_to_free(rename: Rename, from: &Path, parent: &Path, name: &OsStr) -> io::Result<PathBuf> {
    let meta = from.symlink_metadata()?;
    let (mut stem, mut extension) = match Path::new(name).extension() {
        Some(e) if !meta.is_dir() => (Path::new(name).file_stem().unwrap_or(name).to_owned(), Some(e.to_owned())),
        _ => (name.to_owned(), None),
    };
    // A read-only directory can't move to another parent. Some file systems refuse to change permissions; the move then
    // shows whether that matters.
    let mode = meta.permissions();
    let locked = meta.is_dir() && mode.mode() & 0o700 != 0o700;
    if locked {
        let _ = fs::set_permissions(from, fs::Permissions::from_mode(mode.mode() | 0o700));
    }
    let mut n = 1;
    loop {
        let mut free = stem.clone();
        if n > 1 {
            free.push(format!(" ({n})"));
        }
        if let Some(e) = &extension {
            free.push(".");
            free.push(e);
        }
        let to = parent.join(free);
        let moved = match rename(from, &to) {
            // A directory can only replace an empty one, and this one is new.
            Err(e) if unsupported(&e) && meta.is_dir() => {
                fs::create_dir(&to).and_then(|()| fs::rename(from, &to).inspect_err(|_| drop(fs::remove_dir(&to))))
            }
            result => result,
        };
        let longest = extension.as_mut().filter(|e| e.len() > stem.len()).unwrap_or(&mut stem);
        match moved {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => n += 1,
            Err(e) if e.kind() == ErrorKind::InvalidFilename && longest.len() > 1 => shorten(longest),
            result => {
                if locked {
                    let _ = fs::set_permissions(if result.is_ok() { &to } else { from }, mode);
                }
                return result.map(|()| to);
            }
        }
    }
}

/// Removes the last character.
fn shorten(name: &mut OsString) {
    let mut bytes = std::mem::take(name).into_vec();
    while bytes.pop().is_some_and(|b| b & 0xc0 == 0x80) {}
    *name = OsString::from_vec(bytes);
}

type Rename = fn(&Path, &Path) -> io::Result<()>;

fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

/// Whether `rename_new` failed because the file system has no such rename.
fn unsupported(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn place_without_replacing() {
        let tmp = std::env::temp_dir().join(format!("8zip-place-{}", std::process::id()));
        let put = |files: &[&str], depth| {
            let part = tmp.join(".part");
            for f in files {
                fs::create_dir_all(part.join(f).parent().unwrap()).unwrap();
                fs::write(part.join(f), "new").unwrap();
            }
            let placed = place(&part, depth, OsStr::new("a.b")).unwrap();
            assert!(!part.exists());
            placed.strip_prefix(&tmp).unwrap().to_owned()
        };
        fs::create_dir_all(tmp.join("top")).unwrap();
        for f in ["f.txt", "a.b", "top/mine"] {
            fs::write(tmp.join(f), "mine").unwrap();
        }
        assert_eq!(put(&["f.txt"], 0), Path::new("f (2).txt"));
        assert_eq!(put(&["f.txt"], 0), Path::new("f (3).txt"));
        assert_eq!(put(&["top/x", "top/y"], 0), Path::new("top (2)"));
        assert_eq!(put(&["x", "y"], 0), Path::new("a.b (2)"));
        assert_eq!(put(&["top/sub/x"], 2), Path::new("x"));
        assert_eq!(put(&["top/sub/x", "top/sub/y"], 2), Path::new("a.b (3)"));
        assert!(tmp.join("a.b (3)/y").exists() && tmp.join("top (2)/x").exists());
        for f in ["f.txt", "a.b", "top/mine"] {
            assert_eq!(fs::read_to_string(tmp.join(f)).unwrap(), "mine", "{f}");
        }
        assert_eq!(fs::read_dir(tmp.join("top")).unwrap().count(), 1);

        let locked = tmp.join(".part/locked");
        fs::create_dir_all(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let placed = place(&tmp.join(".part"), 0, OsStr::new("a")).unwrap();
        assert_eq!(placed, tmp.join("locked"));
        assert_eq!(placed.metadata().unwrap().permissions().mode() & 0o777, 0o555);
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn place_each_without_replacing() {
        let tmp = std::env::temp_dir().join(format!("8zip-each-{}", std::process::id()));
        let part = tmp.join(".part");
        let put = |files: &[&str], depth| {
            for f in files {
                fs::create_dir_all(part.join(f).parent().unwrap()).unwrap();
                fs::write(part.join(f), "new").unwrap();
            }
            let placed = place_each(&part, depth, OsStr::new("a.b")).unwrap();
            assert!(!part.exists());
            placed.iter().map(|p| p.strip_prefix(&tmp).unwrap().to_str().unwrap().to_owned()).collect::<Vec<_>>()
        };
        fs::create_dir_all(tmp.join("top")).unwrap();
        for f in ["f.txt", "a.b", "top/mine"] {
            fs::write(tmp.join(f), "mine").unwrap();
        }
        assert_eq!(put(&["f.txt"], 0), ["f (2).txt"]);
        assert_eq!(put(&["f.txt", "g", "top/x", "d/y"], 0), ["d", "f (3).txt", "g", "top (2)"]);
        assert_eq!(put(&["g", "h"], 0), ["g (2)", "h"]);
        assert_eq!(put(&["top/sub/x", "top/sub/y"], 2), ["x", "y"]);
        assert!(tmp.join("d/y").exists() && tmp.join("top (2)/x").exists());
        for f in ["f.txt", "a.b", "top/mine"] {
            assert_eq!(fs::read_to_string(tmp.join(f)).unwrap(), "mine", "{f}");
        }
        assert_eq!(fs::read_dir(tmp.join("top")).unwrap().count(), 1);
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn place_each_keeps_what_cant_move() {
        let tmp = std::env::temp_dir().join(format!("8zip-each-stuck-{}", std::process::id()));
        let part = tmp.join(".part");
        let write = |files: &[&str]| {
            for f in files {
                fs::create_dir_all(part.join(f).parent().unwrap()).unwrap();
                fs::write(part.join(f), "new").unwrap();
            }
        };
        // The file system can't rename without replacing: files stay in a new folder, folders move.
        write(&["f", "g", "d/x"]);
        let none = |_: &Path, _: &Path| Err(ErrorKind::InvalidInput.into());
        let placed = place_each_with(none, &part, 0, OsStr::new("a")).unwrap();
        assert_eq!(placed, [tmp.join("d"), tmp.join("a")]);
        assert!(tmp.join("a/f").exists() && tmp.join("a/g").exists() && tmp.join("d/x").exists());
        assert!(!part.exists());
        // Nothing can move: what moved before stays, and so does the rest, in `tmp`.
        write(&["h", "i"]);
        let denied = |from: &Path, to: &Path| match from.ends_with("i") || from.ends_with(".part") {
            true => Err(ErrorKind::PermissionDenied.into()),
            false => rename_new(from, to),
        };
        assert!(place_each_with(denied, &part, 0, OsStr::new("a")).is_err());
        assert_eq!(fs::read_to_string(tmp.join("h")).unwrap(), "new");
        assert_eq!(fs::read_to_string(part.join("i")).unwrap(), "new");
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn place_long_names() {
        let tmp = std::env::temp_dir().join(format!("8zip-long-{}", std::process::id()));
        let part = tmp.join(".part");
        let long = "é".repeat(125);
        for (name, expected) in [
            (format!("{long}.txt"), format!("{} (2).txt", "é".repeat(123))),
            (format!("a.{long}"), format!("a (2).{}", "é".repeat(124))),
        ] {
            fs::create_dir_all(&part).unwrap();
            fs::write(tmp.join(&name), "mine").unwrap();
            fs::write(part.join(&name), "new").unwrap();
            assert_eq!(place(&part, 0, OsStr::new("a")).unwrap(), tmp.join(expected));
            assert_eq!(fs::read_to_string(tmp.join(&name)).unwrap(), "mine");
            assert!(!part.exists());
        }
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn place_keeps_files_on_failure() {
        let tmp = std::env::temp_dir().join(format!("8zip-unplaced-{}", std::process::id()));
        let part = tmp.join(".part");
        let locked = part.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("f"), "new").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let denied = |_: &Path, _: &Path| Err(ErrorKind::PermissionDenied.into());
        assert!(place_with(denied, &part, 0, OsStr::new("a")).is_err());
        assert_eq!(fs::read_to_string(locked.join("f")).unwrap(), "new");
        assert_eq!(locked.metadata().unwrap().permissions().mode() & 0o777, 0o555);
        // Only the item itself can't be moved.
        let only_folders = |from: &Path, to: &Path| match from.ends_with("locked") {
            true => Err(ErrorKind::PermissionDenied.into()),
            false => rename_new(from, to),
        };
        assert_eq!(place_with(only_folders, &part, 0, OsStr::new("a")).unwrap(), tmp.join("a"));
        assert_eq!(fs::read_to_string(tmp.join("a/locked/f")).unwrap(), "new");
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn place_without_rename_support() {
        let tmp = std::env::temp_dir().join(format!("8zip-unsupported-{}", std::process::id()));
        let part = tmp.join(".part");
        let put = |files: &[&str]| {
            for f in files {
                fs::create_dir_all(part.join(f).parent().unwrap()).unwrap();
                fs::write(part.join(f), "new").unwrap();
            }
            let placed = place_with(|_, _| Err(ErrorKind::InvalidInput.into()), &part, 0, OsStr::new("a")).unwrap();
            assert!(!part.exists());
            placed.strip_prefix(&tmp).unwrap().to_owned()
        };
        fs::create_dir_all(tmp.join("top")).unwrap();
        fs::write(tmp.join("f"), "mine").unwrap();
        fs::write(tmp.join("a"), "mine").unwrap();
        assert_eq!(put(&["f"]), Path::new("a (2)"));
        assert_eq!(put(&["x", "y"]), Path::new("a (3)"));
        assert_eq!(put(&["top/x"]), Path::new("top (2)"));
        assert!(tmp.join("a (2)/f").exists() && tmp.join("top (2)/x").exists());
        assert_eq!(fs::read_dir(tmp.join("top")).unwrap().count(), 0);
        for f in ["f", "a"] {
            assert_eq!(fs::read_to_string(tmp.join(f)).unwrap(), "mine", "{f}");
        }
        remove_tree(&tmp).unwrap();
    }
}
