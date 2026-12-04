//! Listing and extraction through external tools: `bsdtar` for tar archives, `7zz` for everything else.
mod bsdtar;
mod job;
mod sevenzip;

pub use job::Job;

use crate::lazyfs::{Item, Kind};
use gtk::prelude::FileExt;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

/// The error when a password is missing or wrong. A damaged encrypted archive can look the same.
pub const WRONG_PASSWORD: &str = "Wrong password";

/// What 7zz reports for a file with a wrong password or damage, before its name.
const MAYBE_WRONG: &str = " in encrypted file. Wrong password? : ";
const CANNOT_OPEN: &str = "Cannot open encrypted archive. Wrong password?";

#[derive(Clone, Debug)]
pub struct Entry {
    /// Name exactly as stored, used to select it for extraction.
    pub name: OsString,
    pub encrypted: bool,
    /// All hard links in the archive, from `name` to the `name` each links to. Shared by its entries.
    pub links: Arc<HashMap<OsString, OsString>>,
    /// Whether an extracted file may still be replaced or written again, as the archive has its contents repeatedly.
    pub rewritten: bool,
    /// How many names the archive has below each folder: see `count_below`. Shared by its entries.
    pub folders: Arc<HashMap<Vec<u8>, usize>>,
    pub item: Item,
}

pub struct Archive {
    pub path: PathBuf,
    pub entries: Vec<Entry>,
    /// The last password that worked, or empty.
    pub password: RefCell<String>,
}

pub fn is_tar(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    // The first part of a split archive.
    let name = name.strip_suffix(".001").unwrap_or(&name);
    let is = |e: &str| name.ends_with(e);
    [".tar", ".tgz", ".tbz", ".tbz2", ".txz", ".tzst", ".tlz", ".taz"].into_iter().any(is)
        || name
            .rsplit_once('.')
            .is_some_and(|(stem, _)| stem.ends_with(".tar") && ![".7z", ".zip", ".rar"].into_iter().any(is))
}

/// `./a//b` → `a/b`, and `/a` → `a`: the tools extract absolute names below the destination too.
fn clean(name: &OsString) -> PathBuf {
    Path::new(name).components().filter(|c| matches!(c, Component::Normal(_) | Component::ParentDir)).collect()
}

impl Archive {
    /// `password` is only needed when the file names are encrypted too.
    pub fn open(path: &Path, password: &str) -> Result<Self, String> {
        Job::default().open(path, password)
    }

    /// A tar archive without its entries, as listing them takes long. Only for extracting everything. `None` for other
    /// archives, which list quickly and may need a password.
    pub fn unlisted(path: &Path) -> Option<Self> {
        let path = fs::canonicalize(path).ok().filter(|p| is_tar(p))?;
        Some(Self { path, entries: Vec::new(), password: RefCell::default() })
    }

    /// Entries that are `selection` or below it; all entries when empty.
    pub fn below(&self, selection: &[PathBuf]) -> Vec<Entry> {
        let selected: HashSet<&Path> = selection.iter().map(PathBuf::as_path).collect();
        let picked = |e: &&Entry| selected.is_empty() || e.item.path.ancestors().any(|p| selected.contains(p));
        self.entries.iter().filter(picked).cloned().collect()
    }

    /// Direct children of `dir`, including directories the archive only implies. Directories first.
    pub fn children(&self, dir: &Path) -> Vec<Item> {
        let mut found = std::collections::BTreeMap::<PathBuf, Item>::new();
        for e in &self.entries {
            let Some(first) = e.item.path.strip_prefix(dir).ok().and_then(|p| p.components().next()) else { continue };
            let path = dir.join(first);
            if path == e.item.path {
                found.insert(path, e.item.clone());
            } else {
                found.entry(path.clone()).or_insert(Item {
                    path,
                    kind: Kind::Dir,
                    size: None,
                    executable: false,
                    ..e.item
                });
            }
        }
        let mut items: Vec<Item> = found.into_values().collect();
        items.sort_by_key(|i| (i.kind != Kind::Dir, i.path.to_string_lossy().to_lowercase()));
        items
    }
}

fn error_text(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let wrong_password = |l: &str| {
        l.starts_with("ERROR: Wrong password : ")
            || l.starts_with("ERROR: ") && l.contains(MAYBE_WRONG)
            || l.ends_with(CANNOT_OPEN)
    };
    if text.lines().any(wrong_password) {
        return WRONG_PASSWORD.into();
    }
    // `a ` starts the entries `list_tar` asks for.
    let lines: Vec<&str> =
        text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("a ")).take(5).collect();
    if lines.is_empty() { "The archive tool failed".into() } else { lines.join("\n") }
}

fn time(unix: i64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(unix.max(0) as u64)
}

/// Whether a target reads the contents: it never does for an empty file.
fn has_contents(item: &Item) -> bool {
    item.kind == Kind::File && item.size != Some(0)
}

/// The folders `name` is in, outermost first: `` (the whole archive), `a` and `a/b` for `a/b/c`.
fn folders(name: &[u8]) -> impl Iterator<Item = &[u8]> {
    let ends = (1..name.len()).filter(|i| name[*i] == b'/' && i + 1 < name.len());
    std::iter::once(0).chain(ends).map(|i| &name[..i])
}

/// How many different `names` are below each folder.
fn count_below<'a>(names: impl Iterator<Item = &'a OsString>) -> HashMap<&'a [u8], usize> {
    let mut count = HashMap::new();
    for name in names.collect::<HashSet<_>>() {
        folders(name.as_bytes()).for_each(|f| *count.entry(f).or_insert(0) += 1);
    }
    count
}

/// Sets `folders` of all `entries` in an archive that also has the names `others`.
fn set_folders(entries: &mut [Entry], others: &[OsString]) {
    let listed = entries.iter().filter(|e| !e.item.path.as_os_str().is_empty()).map(|e| &e.name);
    let count = count_below(listed.chain(others));
    let count = Arc::new(count.into_iter().map(|(f, n)| (f.to_vec(), n)).collect::<HashMap<_, _>>());
    entries.iter_mut().for_each(|e| e.folders = count.clone());
}

/// The arguments that make bsdtar (after `-T`) or 7zz select `names`, and the list file they refer to, to remove after.
/// `below` is `Entry::folders`. Both tools compare each file with the whole list, so this keeps it short.
fn selection(
    archive: &Path,
    names: &[&OsString],
    below: &HashMap<Vec<u8>, usize>,
) -> Result<(Vec<OsString>, PathBuf), String> {
    let tar = is_tar(archive);
    let mut list = Vec::new();
    let (mut args, mut args_size) = (Vec::new(), 0);
    let all: HashSet<&OsStr> = names.iter().map(|n| n.as_os_str()).collect();
    let selected = count_below(names.iter().copied());
    // 7zz takes wildcards in all names or in none.
    let wild = |name: &OsStr| name.as_bytes().iter().any(|b| b"*?".contains(b));
    let patterns = tar || !wild(archive.as_os_str()) && !names.iter().any(|n| wild(n));
    let whole = |folder: &&[u8]| {
        // Without a list, bsdtar would give `dest` the permissions of `./`.
        let usable = if folder.is_empty() { !tar || !below.contains_key(&b"."[..]) } else { patterns };
        usable && below.get(*folder) == selected.get(folder)
    };
    let (mut items, mut contents) = (Vec::new(), HashSet::new());
    for name in names {
        // Both extract everything below a listed name.
        if Path::new(name).ancestors().skip(1).any(|a| all.contains(a.as_os_str())) {
            continue;
        }
        match folders(name.as_bytes()).find(whole) {
            // The whole archive: no list.
            Some(b"") => break,
            Some(folder) => drop(contents.insert(folder)),
            None => items.push((name.as_bytes(), &b""[..])),
        }
    }
    // Not the folder itself, as it may not be selected: that would also set its permissions and time.
    items.extend(contents.iter().map(|f| (*f, if tar { &b"/?*"[..] } else { b"/*" })));
    if !tar && contents.is_empty() {
        args.push("-spd".into());
    }
    for (name, pattern) in items {
        // 7zz also splits the list at `\r`.
        if !tar && name.contains(&b'\r') {
            let mut arg = OsString::from("-i!");
            arg.push(OsStr::from_bytes(name));
            arg.push(OsStr::from_bytes(pattern));
            // The system limits the arguments to 2 MiB. `missing` finds what is left out.
            args_size += arg.len() + 9;
            if args_size < 1 << 20 {
                args.push(arg);
            }
            continue;
        }
        // 7zz trims unquoted names.
        if !tar {
            list.push(b'"');
        }
        for b in name {
            if tar && b"*?[]$\\".contains(b) {
                list.push(b'\\');
            }
            list.push(*b);
        }
        list.extend(pattern);
        list.extend(if tar { &b"\0"[..] } else { b"\"\n" });
    }
    let (list_file, _) = gtk::gio::File::new_tmp(Some("8zip-XXXXXX")).map_err(|e| e.to_string())?;
    let list_path = list_file.path().unwrap();
    let mut arg = OsString::from(if tar { "" } else { "-i@" });
    arg.push(&list_path);
    if !tar {
        // Without a list, 7zz extracts everything; it refuses an empty one.
        args.extend((!list.is_empty()).then_some(arg));
    } else {
        args.push(arg);
    }
    if let Err(e) = fs::write(&list_path, list) {
        let _ = fs::remove_file(list_path);
        return Err(e.to_string());
    }
    Ok((args, list_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lazyfs::{Payload, remove_tree};
    use std::{os::unix::fs::PermissionsExt, process::Command};

    #[test]
    fn list_and_extract_selection() {
        let tmp = std::env::temp_dir().join(format!("8zip-archive-{}", std::process::id()));
        let src = tmp.join("src");
        let odd = "top/sub dir/naïve [x] *.txt";
        fs::create_dir_all(src.join("top/sub dir")).unwrap();
        fs::write(src.join(odd), "odd").unwrap();
        fs::write(src.join("top/other.txt"), "other").unwrap();
        std::os::unix::fs::symlink("other.txt", src.join("top/link")).unwrap();
        let sh =
            |cmd: &str| assert!(Command::new("sh").arg("-c").arg(cmd).current_dir(&src).status().unwrap().success());
        sh(
            "7zz a -bso0 -snl ../t.7z top && 7zz a -bso0 -snl ../t.zip top && bsdtar -czf ../t.tar.gz ./top && bsdtar -cJf ../t.tar.xz --options xz:threads=2 top",
        );
        for name in ["t.7z", "t.zip", "t.tar.gz", "t.tar.xz"] {
            let a = Archive::open(&tmp.join(name), "").unwrap();
            let names = |d: &str| a.children(Path::new(d)).iter().map(|i| i.path.clone()).collect::<Vec<_>>();
            assert_eq!(names(""), [Path::new("top")], "{name}");
            assert_eq!(names("top"), ["top/sub dir", "top/link", "top/other.txt"].map(PathBuf::from), "{name}");
            let dest = tmp.join(format!("out-{name}"));
            let job = Job::default();
            job.extract(&a.path, &a.below(&["top/sub dir".into(), "top/link".into()]), &dest, "").unwrap();
            assert_eq!(fs::read_to_string(dest.join(odd)).unwrap(), "odd", "{name}");
            assert_eq!(fs::read_link(dest.join("top/link")).unwrap(), Path::new("other.txt"), "{name}");
            assert!(!dest.join("top/other.txt").exists(), "{name}");
            assert!(Job::default().extract(&a.path, &a.entries, &dest, "").is_err(), "existing destination");
            assert!(dest.join(odd).exists(), "existing destination must be left alone");
            assert!(job.fraction() > 0.9 || !name.starts_with("t.tar"));
        }
        let mut damaged = fs::read(tmp.join("t.tar.xz")).unwrap();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 0xff;
        fs::write(tmp.join("bad.tar.xz"), damaged).unwrap();
        let a = Archive::open(&tmp.join("t.tar.xz"), "").unwrap();
        assert!(Job::default().extract(&tmp.join("bad.tar.xz"), &a.entries, &tmp.join("bad"), "").is_err());
        assert!(!tmp.join("bad").exists());
        fs::write(tmp.join("bad.zip"), "not an archive").unwrap();
        assert!(Archive::open(&tmp.join("bad.zip"), "").is_err());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn empty_archive() {
        let tmp = std::env::temp_dir().join(format!("8zip-empty-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        // Only the record that ends a zip.
        fs::write(tmp.join("t.zip"), [&b"PK\x05\x06"[..], &[0; 18]].concat()).unwrap();
        fs::write(tmp.join("t.tar"), [0; 1024]).unwrap();
        for name in ["t.zip", "t.tar"] {
            let a = Archive::open(&tmp.join(name), "").unwrap();
            assert!(a.entries.is_empty(), "{name}");
            let dest = tmp.join("out").join(name);
            assert_eq!(Job::default().extract(&a.path, &a.entries, &dest, ""), Ok(()), "{name}");
            assert_eq!(fs::read_dir(&dest).unwrap().count(), 0, "{name}");
        }
        fs::remove_dir_all(tmp).unwrap();
    }

    /// Selecting all of a folder, or of the archive, must be as fast as extracting everything, and no less exact.
    #[test]
    fn whole_folders() {
        let tmp = std::env::temp_dir().join(format!("8zip-whole-{}", std::process::id()));
        let src = tmp.join("src");
        for name in ["d/a", "d/b/c", "x/d/a", "da", "e[1]/a", "e[1]/b", "e1/a", "q/w?", "q/v", "q/wx", "q2/w"] {
            fs::create_dir_all(src.join(name).parent().unwrap()).unwrap();
            fs::write(src.join(name), name).unwrap();
        }
        let mut locked = fs::metadata(src.join("d")).unwrap().permissions();
        locked.set_mode(0o500);
        fs::set_permissions(src.join("d"), locked).unwrap();
        for (archive, tool, args) in [
            ("t.7z", "7zz", &["a", "-bso0", "../t.7z", "."][..]),
            // Without entries for folders.
            (
                "t.zip",
                "7zz",
                &[
                    "a", "-bso0", "-r", "../t.zip", "d/a", "d/b/c", "x/d/a", "da", "e[1]/a", "e[1]/b", "e1/a", "q/w?",
                    "q/v", "q2/w",
                ],
            ),
            ("t.tar", "bsdtar", &["-cf", "../t.tar", "d", "x", "da", "e[1]", "e1", "q", "q2"]),
            ("dot.tar", "bsdtar", &["-cf", "../dot.tar", "."]),
        ] {
            assert!(Command::new(tool).args(args).current_dir(&src).status().unwrap().success());
            let a = Archive::open(&tmp.join(archive), "").unwrap();
            let all: Vec<PathBuf> = a.children(Path::new("")).into_iter().map(|i| i.path).collect();
            let inside = |dir: &str| a.children(Path::new(dir)).into_iter().map(|i| i.path).collect::<Vec<_>>();
            let some = || vec!["d".into(), "e[1]".into()];
            for (n, paths) in [all, inside("d"), inside("e[1]"), inside("q"), some()].into_iter().enumerate() {
                let dest = tmp.join(format!("{archive}-{n}"));
                let entries = a.below(&paths);
                Job::default().extract(&a.path, &entries, &dest, "").unwrap();
                let mut found = Vec::new();
                let mut dirs = vec![dest.clone()];
                while let Some(dir) = dirs.pop() {
                    for e in fs::read_dir(dir).unwrap().map(Result::unwrap) {
                        if e.file_type().unwrap().is_dir() {
                            dirs.push(e.path());
                        } else {
                            found.push(e.path().strip_prefix(&dest).unwrap().to_owned());
                        }
                    }
                }
                found.sort();
                let files = entries.iter().filter(|e| e.item.kind == Kind::File);
                let mut expected: Vec<PathBuf> = files.map(|e| e.item.path.clone()).collect();
                expected.sort();
                assert_eq!(found, expected, "{archive} {n}");
                if n == 1 {
                    let mode = fs::metadata(dest.join("d")).unwrap().permissions().mode();
                    assert_eq!(mode & 0o700, 0o700, "{archive}: the folder itself was not selected");
                }
                remove_tree(&dest).unwrap();
            }
            let names: Vec<&OsString> = a.entries.iter().map(|e| &e.name).collect();
            let (_, list) = selection(&a.path, &names, &a.entries[0].folders).unwrap();
            assert!(fs::read(&list).unwrap().len() < 10, "{archive}");
            fs::remove_file(list).unwrap();
        }
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn other_files_are_left_alone() {
        let tmp = std::env::temp_dir().join(format!("8zip-others-{}", std::process::id()));
        let (src, dir) = (tmp.join("src"), tmp.join("x*"));
        for d in [&src, &dir] {
            fs::create_dir_all(d).unwrap();
        }
        let names = ["f.txt", " spaces ", "\"quoted\"", "dollar$"];
        for name in names {
            fs::write(src.join(name), "new").unwrap();
        }
        let sh =
            |cmd: &str| assert!(Command::new("sh").arg("-c").arg(cmd).current_dir(&src).status().unwrap().success());
        sh(
            "7zz a -bso0 ../t.zip . && bsdtar -czf ../t.tar.gz . && echo > ../other && 7zz a -bso0 ../x\\*/ab.zip ../other",
        );
        for (from, name) in [("t.zip", "a*.zip"), ("t.tar.gz", "a*.tar.gz")] {
            fs::copy(tmp.join(from), dir.join(name)).unwrap();
            // Where 7zz would extract to if it replaced each `*` with the archive's name.
            let mine = [dir.join("a*.list"), tmp.join("xa*/aa*/f.txt"), dir.join("aa*/f.txt")];
            for f in &mine {
                fs::create_dir_all(f.parent().unwrap()).unwrap();
                fs::write(f, "mine").unwrap();
            }
            let a = Archive::open(&dir.join(name), "").unwrap();
            assert!(a.entries.iter().all(|e| e.item.path != Path::new("other")), "{name}: listed another archive");
            let dest = dir.join("a*");
            Job::default().extract(&a.path, &a.entries, &dest, "").unwrap();
            for f in &mine {
                assert_eq!(fs::read_to_string(f).unwrap(), "mine", "{name}: {}", f.display());
            }
            for f in names {
                assert_eq!(fs::read_to_string(dest.join(f)).unwrap(), "new", "{name}: {f}");
            }
            fs::remove_dir_all(dest).unwrap();
        }
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn absolute_names() {
        let tmp = std::env::temp_dir().join(format!("8zip-absolute-{}", std::process::id()));
        let outside = tmp.join("outside");
        fs::create_dir_all(outside.join("sub")).unwrap();
        fs::write(outside.join("a b.txt"), "a").unwrap();
        fs::write(outside.join("sub/c.txt"), "c").unwrap();
        fs::write(tmp.join("relative"), "r").unwrap();
        fs::hard_link(outside.join("a b.txt"), outside.join("hard")).unwrap();
        // 7zz stores full paths with `-spf`.
        let sh = |cmd: &str| {
            assert!(
                Command::new("sh")
                    .arg("-c")
                    .arg(cmd)
                    .arg("sh")
                    .arg(&outside)
                    .current_dir(&tmp)
                    .status()
                    .unwrap()
                    .success()
            )
        };
        sh(r#"bsdtar -cPf t.tar "$1" relative && 7zz a -bso0 -bsp0 -spf t.zip "$1" relative"#);
        remove_tree(&outside).unwrap();
        let inside = outside.strip_prefix("/").unwrap();
        let mount = crate::lazyfs::LazyFs::mount(&tmp.join("mnt")).unwrap();
        for name in ["t.tar", "t.zip"] {
            let a = Archive::open(&tmp.join(name), "").unwrap();
            assert!(a.entries.iter().all(|e| e.item.path.is_relative()), "{name}");
            assert!(a.entries.iter().any(|e| e.name.as_bytes().starts_with(b"/")), "{name} has absolute names");
            let top = a.children(Path::new(""));
            let first = inside.components().next().unwrap();
            assert!(top.iter().any(|i| i.path == Path::new(&first)), "{name}");
            let selections =
                [vec![], vec![inside.join("a b.txt")], vec![inside.join("hard")], vec![inside.join("sub")]];
            for (n, selection) in selections.iter().enumerate() {
                let dest = tmp.join(format!("out-{name}-{n}"));
                let payload = Payload::new(dest.clone());
                payload.set(crate::lazyfs::Phase::Extracting);
                let entries = a.below(selection);
                let items: Vec<Item> = entries.iter().map(|e| e.item.clone()).collect();
                let dragged = mount.publish(&items, &payload);
                Job::serving(payload.clone()).extract(&a.path, &entries, &dest, "").unwrap();
                payload.set(crate::lazyfs::Phase::Ready);
                let files = items.iter().filter(|i| i.kind == Kind::File);
                files.for_each(|i| assert_eq!(fs::read(dragged.join(&i.path)).unwrap().len(), 1, "{name} {i:?}"));
                assert!(entries.iter().all(|e| dest.join(&e.item.path).exists()), "{name} {selection:?}");
                assert!(!outside.exists(), "{name} {selection:?}: written outside the destination");
            }
        }
        drop(mount);
        remove_tree(&tmp).unwrap();
    }
}
