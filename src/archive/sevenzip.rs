//! Archives other than tar, with `7zz`.
use super::{
    Archive, CANNOT_OPEN, Details, Entry, Job, MAYBE_WRONG, WRONG_PASSWORD,
    bsdtar::compression,
    clean, error_text, has_contents,
    job::{Log, wait},
    mode_bits, selection, set_folders, share, time,
};
use crate::lazyfs::{Item, Kind};
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, ErrorKind, Read, Seek, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, symlink},
    },
    path::{Component, Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, atomic::Ordering::Relaxed},
    time::SystemTime,
};

/// What 7zz reports for a symlink or hard link it refuses, before its name.
const REFUSED: [&str; 2] =
    ["ERROR: Dangerous link path was ignored : ", "ERROR: Dangerous link via another link was ignored : "];

const LATER_PART: &str = "This is a later part of a split archive. All parts must be in the same folder";

/// Where 7zz extracts the file `name`: it drops `..`.
pub(super) fn written(name: &OsString) -> PathBuf {
    clean(name).components().filter(|c| *c != Component::ParentDir).collect()
}

fn run(cmd: &mut Command, password: &str) -> Result<Output, String> {
    let out = output(cmd, password)?;
    if out.status.success() { Ok(out) } else { Err(error_text(&out.stderr)) }
}

/// Like `run`, but also returns the output of a tool that failed.
fn output(cmd: &mut Command, password: &str) -> Result<Output, String> {
    let cmd = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("{:?}: {e}", cmd.get_program()))?;
    send_password(child.stdin.take().unwrap(), password);
    child.wait_with_output().map_err(|e| e.to_string())
}

/// `7zz` reads the password from stdin when it needs one. As an argument, other users could see it.
fn send_password(mut stdin: impl Write, password: &str) {
    // Fails when the tool exits without reading it.
    let _ = writeln!(stdin, "{password}");
}

/// Whether 7zz extracted an encrypted file of `archive` to `dest` intact, or listed encrypted names, so that the password
/// is right and `errors` are from damage.
fn is_right_password(archive: &Path, dest: &Path, errors: &str) -> bool {
    // The password itself failed its check. Files in a zip can have different ones.
    if errors.lines().any(|l| l.starts_with("ERROR: Wrong password : ") || l.ends_with(CANNOT_OPEN)) {
        return false;
    }
    let failed: HashSet<&str> = errors.lines().filter_map(|l| Some(l.split_once(MAYBE_WRONG)?.1)).collect();
    if failed.is_empty() {
        return false;
    }
    let entries = match list_7z(&mut archive.to_path_buf(), "") {
        Ok(entries) => entries,
        Err(e) => return e == WRONG_PASSWORD,
    };
    entries.iter().any(|e| {
        // 7zz changes other names in its errors.
        let name = e.name.to_str().filter(|n| !n.contains(char::is_control));
        e.encrypted
            && has_contents(&e.item)
            && !e.links.contains_key(&e.name)
            && name.is_some_and(|n| !failed.contains(n))
            && fs::symlink_metadata(dest.join(written(&e.name)))
                .is_ok_and(|m| m.is_file() && Some(m.len()) == e.item.size)
    })
}

/// Whether `listing`, the `-slt` listing of an archive, is that of a RAR volume after the first.
fn is_later_part(listing: &[u8]) -> bool {
    let mut first = listing.split(|b| *b == b'\n').take_while(|l| !l.is_empty());
    // Only RAR has `Split Before`. A part can also start with a new file.
    let mut rar = false;
    first.any(|l| {
        rar |= l.starts_with(b"Split Before = ");
        l == b"Split Before = +" || rar && l.strip_prefix(b"Volume Index = ").is_some_and(|n| !matches!(n, b"" | b"0"))
    })
}

/// The existing first volume of the RAR volume at `path`: `a.part1.rar` for `a.part2.rar`, or `a.rar` for `a.r00`.
fn first_part(path: &Path) -> Option<PathBuf> {
    let (stem, ext) = (path.file_stem()?.as_bytes(), path.extension()?.as_bytes());
    if let [letter @ (b'r'..=b'z' | b'R'..=b'Z'), b'0'..=b'9', b'0'..=b'9'] = ext {
        let first = path.with_extension(if letter.is_ascii_uppercase() { "RAR" } else { "rar" });
        return first.exists().then_some(first);
    }
    let (name, number) = stem.split_at(stem.iter().rposition(|b| !b.is_ascii_digit())? + 1);
    if !name.to_ascii_lowercase().ends_with(b".part") {
        return None;
    }
    // `part10` can follow `part01` or `part1`.
    (1..=number.len()).rev().find_map(|width| {
        let first = [name, format!("{:0width$}.", 1).as_bytes(), ext].concat();
        Some(path.with_file_name(OsString::from_vec(first))).filter(|p| p.exists())
    })
}

/// Whether the archive with the listing `first` is the first part of the one with the listing `later`.
fn is_first_part(first: &[u8], later: &[u8]) -> bool {
    let (first, later) = (String::from_utf8_lossy(first), String::from_utf8_lossy(later));
    let file = |block: &str| {
        ["Path = ", "Size = ", "Modified = "].map(|key| block.lines().find(|l| l.starts_with(key)).map(String::from))
    };
    let wanted = later.split("\n\n").next().map(file);
    !is_later_part(first.as_bytes()) && first.split("\n\n").any(|block| Some(file(block)) == wanted)
}

/// The error when a part of the split archive at `path` is missing. 7zz tells only in the archive's properties, which `-ba`
/// leaves out, and names the part only for RAR.
fn missing_part(path: &Path, password: &str) -> Option<String> {
    let mut cmd = Command::new("7zz");
    let out = output(cmd.args(["l", "-spd", "-slt", "-sccUTF-8", "--"]).arg(path), password).ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    // The entries follow.
    let properties: Vec<&str> = text.lines().take_while(|l| *l != "----------").collect();
    let name = properties.iter().find_map(|l| l.strip_prefix("ERROR = Missing volume : "));
    let cut_off = properties.contains(&"Type = Split") && properties.contains(&"Unexpected end of archive");
    let name = name.or(cut_off.then_some("A part"))?;
    Some(format!("{name} is missing. All parts of a split archive must be in the same folder"))
}

/// For a RAR volume after the first, changes `path` to the first one and lists that, if it is there and intact.
pub(super) fn list_7z(path: &mut PathBuf, password: &str) -> Result<Vec<Entry>, String> {
    let list =
        |p: &Path| output(Command::new("7zz").args(["l", "-spd", "-slt", "-ba", "-sccUTF-8", "--"]).arg(p), password);
    let mut out = list(path)?;
    if is_later_part(&out.stdout) {
        if let Some(first) = first_part(path)
            && let Ok(o) = list(&first)
            && o.status.success()
            && is_first_part(&o.stdout, &out.stdout)
        {
            (*path, out) = (first, o);
        } else if !out.status.success() {
            // RAR5. In RAR4, files that start in this part or a later one can still be extracted.
            return Err(LATER_PART.into());
        }
    }
    let path: &Path = path;
    if !out.status.success() {
        return Err(missing_part(path, password).unwrap_or_else(|| error_text(&out.stderr)));
    }
    // Names may not be UTF-8, so each byte becomes a character of its own.
    let decode = |bytes: &[u8]| bytes.iter().map(|b| char::from(*b)).collect::<String>();
    let mut text = decode(&out.stdout);
    // Formats that hold a single file without its name, such as .xz.
    let has = |key: &str| text.lines().any(|l| l.starts_with(key));
    if has("Packed Size = ") && !has("Path = ") {
        let out = run(Command::new("7zz").args(["l", "-spd", "-ba", "-sccUTF-8", "--"]).arg(path), password)?;
        let table = decode(&out.stdout);
        let name = default_name(&text, &table).ok_or("7zz did not name the file in the archive")?;
        text = format!("Path = {name}\n{text}");
    }
    // gzip records the size of its last member only, modulo 4 GiB.
    let gzip = compression(path) == Some("gzip");
    // 7zz gives files without a time the archive's.
    let archive_time = fs::metadata(path).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
    let encode = |name: &str| OsString::from_vec(name.chars().map(|c| c as u8).collect());
    let mut links = HashMap::new();
    // Methods and owners repeat: each is stored once.
    let mut shared = HashMap::new();
    let mut blocks = Vec::new();
    let mut entries: Vec<Entry> = text
        .split("\n\n")
        .filter_map(|block| {
            let f = Fields::parse(block);
            let name = encode(f.path?);
            if let Some(target) = f.hard_link.filter(|t| !t.is_empty()) {
                links.insert(name.clone(), encode(target));
            }
            let attrs = f.attributes.unwrap_or("");
            let mode = attrs.split(' ').next_back().unwrap_or("");
            let target = f.symbolic_link.filter(|t| !t.is_empty());
            // Windows symlinks have no mode, and those to directories are listed as folders.
            let kind = if mode.starts_with('l') || target.is_some() {
                Kind::Symlink
            } else if f.folder == Some("+") || attrs.starts_with('D') || mode.starts_with('d') {
                Kind::Dir
            } else {
                Kind::File
            };
            let mtime = f
                .modified
                .and_then(|m| {
                    let n: Vec<i32> = m.get(..19)?.split(['-', ' ', ':']).map_while(|p| p.parse().ok()).collect();
                    let [y, mo, d, h, mi, s] = n[..] else { return None };
                    gtk::glib::DateTime::from_local(y, mo, d, h, mi, s as f64).ok()
                })
                .map_or(archive_time, |t| time(t.to_unix()));
            // RAR5 lists 0 for symlinks.
            let crc = f.crc.and_then(|c| u32::from_str_radix(c, 16).ok()).filter(|c| *c != 0 || kind != Kind::Symlink);
            blocks.push(f.block.filter(|b| !b.is_empty()));
            Some(Entry {
                item: Item {
                    path: clean(&name),
                    kind,
                    size: f.size.filter(|_| !gzip).and_then(|s| s.parse().ok()),
                    mtime,
                    executable: mode.contains('x'),
                },
                encrypted: f.encrypted == Some("+"),
                links: Arc::default(),
                rewritten: false,
                folders: Arc::default(),
                details: Details {
                    packed: f.packed.and_then(|s| s.parse().ok()),
                    method: shared_value(&mut shared, f.method),
                    crc,
                    mode: mode_bits(mode),
                    user: shared_value(&mut shared, f.user),
                    group: shared_value(&mut shared, f.group),
                    target: target.map(encode),
                },
                name,
            })
        })
        .collect();
    // 7z lists the packed size of a solid block with its first file.
    let mut files = HashMap::new();
    blocks.iter().flatten().for_each(|b| *files.entry(*b).or_insert(0) += 1);
    for (e, block) in entries.iter_mut().zip(&blocks) {
        if block.is_some_and(|b| files[b] > 1) {
            e.details.packed = None;
        }
    }
    set_folders(&mut entries, &[]);
    if !links.is_empty() {
        let mut stored = HashMap::new();
        for e in &entries {
            *stored.entry(written(&e.name)).or_insert(0) += 1;
        }
        // 7zz lists links in tar archives without a size. It writes a repeated file to the same one again, also when
        // that has links, so these have no known size.
        let mut sizes = HashMap::new();
        for e in entries.iter_mut().filter(|e| e.item.kind == Kind::File) {
            let once = stored[&written(&e.name)] == 1;
            if let Some(size) = links.get(&e.name).and_then(|target| sizes.get(target)) {
                e.item.size = *size;
            }
            sizes.insert(e.name.clone(), e.item.size.filter(|_| once));
        }
        links.retain(|_, target| sizes.contains_key(target));
        let (links, rewritten) = (Arc::new(links), stored.values().any(|n| *n > 1));
        entries.iter_mut().for_each(|e| (e.links, e.rewritten) = (links.clone(), rewritten));
    }
    Ok(entries)
}

/// The properties of the archive at `path` itself, such as `Type`, `Method` and `Solid`, as 7zz lists them before its
/// entries. For an archive inside another, such as a split one, those of the inner one. Empty when it fails.
pub(super) fn header(path: &Path, password: &str) -> HashMap<String, String> {
    // Excluding every entry leaves only the archive's properties.
    let mut cmd = Command::new("7zz");
    let Ok(out) = output(cmd.args(["l", "-slt", "-sccUTF-8", "-x!*", "--"]).arg(path), password) else {
        return HashMap::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut header = HashMap::new();
    // The properties start after `--`, and those of the next archive inside after another `--`.
    for line in text.lines().skip_while(|l| *l != "--").take_while(|l| *l != "----------") {
        if let Some((key, value)) = line.split_once(" = ")
            && key != "Path"
        {
            header.insert(key.to_string(), value.to_string());
        }
    }
    header
}

/// `value`, unless empty, as the copy that `cache` shares.
fn shared_value<'a>(cache: &mut HashMap<&'a str, Arc<str>>, value: Option<&'a str>) -> Option<Arc<str>> {
    value.filter(|v| !v.is_empty()).map(|v| share(cache, v, |v| v.to_string()))
}

/// The values of one entry in a `-slt` listing, read in one pass: the first of each key.
#[derive(Default)]
struct Fields<'a> {
    path: Option<&'a str>,
    hard_link: Option<&'a str>,
    symbolic_link: Option<&'a str>,
    attributes: Option<&'a str>,
    folder: Option<&'a str>,
    modified: Option<&'a str>,
    size: Option<&'a str>,
    packed: Option<&'a str>,
    encrypted: Option<&'a str>,
    method: Option<&'a str>,
    crc: Option<&'a str>,
    user: Option<&'a str>,
    group: Option<&'a str>,
    block: Option<&'a str>,
}

impl<'a> Fields<'a> {
    fn parse(block: &'a str) -> Self {
        let mut f = Self::default();
        for (key, value) in block.split('\n').filter_map(|l| l.split_once(" = ")) {
            let field = match key {
                "Path" => &mut f.path,
                "Hard Link" => &mut f.hard_link,
                "Symbolic Link" => &mut f.symbolic_link,
                "Attributes" => &mut f.attributes,
                "Folder" => &mut f.folder,
                "Modified" => &mut f.modified,
                "Size" => &mut f.size,
                "Packed Size" => &mut f.packed,
                "Encrypted" => &mut f.encrypted,
                "Method" => &mut f.method,
                "CRC" => &mut f.crc,
                "User" => &mut f.user,
                "Group" => &mut f.group,
                "Block" => &mut f.block,
                _ => continue,
            };
            field.get_or_insert(value);
        }
        f
    }
}

/// The name 7zz gives a file whose name the archive doesn't store. Only its table shows it, in the last column.
/// `details` is the `-slt` listing of the same archive.
fn default_name<'a>(details: &str, table: &'a str) -> Option<&'a str> {
    // Sizes over 12 digits push the name to the right.
    let sizes = details.lines().filter_map(|l| l.strip_prefix("Size = ").or(l.strip_prefix("Packed Size = ")));
    let column = 53 + sizes.map(|s| s.len().saturating_sub(12)).sum::<usize>();
    table.lines().next()?.get(column..).filter(|n| !n.is_empty())
}

/// 7zz succeeds when no name matches. It lists names with a newline differently.
pub(super) fn check_extracted(dest: &Path) -> Result<(), String> {
    if fs::read_dir(dest).map_err(|e| e.to_string())?.next().is_none() {
        return Err("No files were extracted. Their names may contain unsupported characters.".into());
    }
    Ok(())
}

fn set_times(path: &Path, meta: &fs::Metadata) {
    let time = |tv_sec, tv_nsec| Timespec { tv_sec, tv_nsec };
    let times = Timestamps {
        last_access: time(meta.atime(), meta.atime_nsec()),
        last_modification: time(meta.mtime(), meta.mtime_nsec()),
    };
    // Not every file system can store them.
    let _ = utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW);
}

/// Creates the symlink `path` in `root`, a real path, in place of the empty file 7zz leaves, if `replace`. Never replaces
/// anything else, or goes through another symlink.
fn create_link(root: &Path, path: &Path, target: &[u8], mtime: SystemTime, replace: bool) -> io::Result<()> {
    let parent = root.join(path.parent().unwrap_or(Path::new("")));
    let path = root.join(path);
    let dir_meta = parent.symlink_metadata()?;
    // Windows symlinks have other contents, with zeros.
    let valid = !target.is_empty() && !target.contains(&0);
    // A hard link to the symlink got the empty file instead.
    let placeholder = |m: fs::Metadata| m.is_file() && m.len() == 0 && m.nlink() == 1;
    if !valid || replace && !placeholder(path.symlink_metadata()?) || parent.canonicalize()? != parent {
        return Err(ErrorKind::InvalidInput.into());
    }
    if replace {
        fs::remove_file(&path)?;
    }
    symlink(OsStr::from_bytes(target), &path)?;
    let seconds = mtime.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs();
    let time = Timespec { tv_sec: seconds as i64, tv_nsec: 0 };
    let times = Timestamps { last_access: time, last_modification: time };
    let _ = utimensat(CWD, &path, &times, AtFlags::SYMLINK_NOFOLLOW);
    set_times(&parent, &dir_meta);
    Ok(())
}

/// 7zz puts the path of `dest` before the target of each absolute symlink: removes it again. Keeps the times.
pub(super) fn restore_links(dest: &Path) -> io::Result<()> {
    // 7zz uses the real path.
    let root = dest.canonicalize()?;
    let mut dirs = vec![root.clone()];
    while let Some(dir) = dirs.pop() {
        let dir_meta = dir.symlink_metadata()?;
        let mut changed = false;
        for entry in fs::read_dir(&dir)?.collect::<io::Result<Vec<_>>>()? {
            let (path, kind) = (entry.path(), entry.file_type()?);
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_symlink() {
                let target = fs::read_link(&path)?;
                let original = target.as_os_str().as_bytes().strip_prefix(root.as_os_str().as_bytes());
                if let Some(original) = original.filter(|t| t.starts_with(b"/")) {
                    let meta = path.symlink_metadata()?;
                    fs::remove_file(&path)?;
                    symlink(OsStr::from_bytes(original), &path)?;
                    set_times(&path, &meta);
                    changed = true;
                }
            }
        }
        if changed {
            set_times(&dir, &dir_meta);
        }
    }
    Ok(())
}

/// Removes the files `names`, and the directories only they needed, from `dest`. Keeps the paths `selected`.
pub(super) fn remove_extra(names: &[&OsString], selected: &HashSet<PathBuf>, dest: &Path) -> io::Result<()> {
    let root = dest.canonicalize()?;
    for path in names.iter().map(|n| written(n)) {
        let parent = path.parent().unwrap_or(Path::new(""));
        // Never through an extracted symlink, which can lead out of `dest`.
        if !dest.join(parent).canonicalize().is_ok_and(|p| p == root.join(parent)) {
            continue;
        }
        match fs::remove_file(root.join(&path)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        for dir in path.ancestors().skip(1).take_while(|d| !d.as_os_str().is_empty() && !selected.contains(*d)) {
            // Fails when it has other files.
            if fs::remove_dir(root.join(dir)).is_err() {
                break;
            }
        }
    }
    Ok(())
}

/// The `entries` that were not extracted to `dest`. 7zz lists a newline in a name as `_`, and only some
/// names with `\r` fit in its arguments, so only those can be missing.
pub(super) fn missing(entries: &[Entry], dest: &Path, dragged: bool) -> Vec<PathBuf> {
    let absent = |p: &&PathBuf| {
        let odd = p.as_os_str().as_bytes().iter().any(|b| b"_\r".contains(b))
            && !p.components().any(|c| c == Component::ParentDir);
        odd && fs::symlink_metadata(dest.join(p)).is_err()
    };
    let mut missing: Vec<PathBuf> = entries.iter().map(|e| &e.item.path).filter(absent).cloned().collect();
    // They are extracted when their folder is selected, but a drop target only finds them by their listed name.
    let mut dirs = if missing.is_empty() || dragged { Vec::new() } else { vec![dest.to_owned()] };
    let mut found = HashSet::new();
    while let Some(dir) = dirs.pop() {
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = e.path();
            let name = path.strip_prefix(dest).unwrap().as_os_str().as_bytes();
            found.insert(name.iter().map(|b| if *b == b'\n' { b'_' } else { *b }).collect::<Vec<u8>>());
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(path);
            }
        }
    }
    missing.retain(|p| !found.contains(p.as_os_str().as_bytes()));
    missing
}

impl Job {
    pub(super) fn supervise_7zz(
        &self,
        cmd: &mut Command,
        archive: &Path,
        password: &str,
        log: Option<Log>,
    ) -> Result<(), String> {
        // A file, as its size tells at any time whether 7zz has reported an error.
        let memory = rustix::fs::memfd_create("errors", rustix::fs::MemfdFlags::CLOEXEC);
        let mut reported = File::from(memory.map_err(|e| e.to_string())?);
        let stderr = reported.try_clone().map_err(|e| e.to_string())?;
        let (stdin, stdout, _) = self.start(&self.child, cmd.stderr(stderr))?;
        send_password(stdin.unwrap(), password);
        self.watch(stdout.unwrap(), log.map(|log| (log, &reported)));
        let status = wait(&self.child)?;
        if status.success() {
            return Ok(());
        }
        let mut errors = Vec::new();
        let _ = reported.rewind().and_then(|()| reported.read_to_end(&mut errors));
        if status.code() == Some(2) {
            *self.errors.lock().unwrap() = errors.clone();
        }
        let text = String::from_utf8_lossy(&errors);
        if cmd.get_current_dir().is_some_and(|dest| is_right_password(archive, dest, &text)) {
            return Err(error_text(text.replace(MAYBE_WRONG, " : ").as_bytes()));
        }
        Err(error_text(&errors))
    }

    /// 7zz refuses symlinks that may lead out of `dest`, also many that don't. When nothing else went wrong, creates them
    /// now that all files are written. `None` if that fails for any.
    pub(super) fn create_refused(&self, archive: &Path, entries: &[Entry], dest: &Path, password: &str) -> Option<()> {
        let errors = std::mem::take(&mut *self.errors.lock().unwrap());
        let lines = errors.split(|b| *b == b'\n').filter(|l| !l.is_empty());
        let refusals = lines.map(|l| REFUSED.iter().find_map(|r| l.strip_prefix(r.as_bytes())));
        let refusals = refusals.collect::<Option<Vec<&[u8]>>>()?;
        if refusals.is_empty() {
            return None;
        }
        // Reading the targets can take as long as the extraction did, when the links are at the end of a solid archive.
        self.permille.store(500, Relaxed);
        // Everything was extracted, without a list.
        let listed = if entries.is_empty() { Archive::open(archive, password).ok()?.entries } else { Vec::new() };
        let entries = if entries.is_empty() { &listed } else { entries };
        let symlinks = entries.iter().filter(|e| e.item.kind == Kind::Symlink);
        let names: HashSet<&[u8]> = symlinks.map(|e| e.name.as_bytes()).collect();
        let mut refused = HashSet::new();
        for text in refusals {
            // The name and the target, which can both contain ` : `.
            let ends = (0..text.len()).filter(|i| text[*i..].starts_with(b" : "));
            let found: Vec<&[u8]> = ends.map(|i| &text[..i]).filter(|n| names.contains(n)).collect();
            let [name] = found[..] else { return None };
            refused.insert(written(&OsStr::from_bytes(name).to_owned()));
        }
        // Another entry with the same path may have replaced the symlink.
        let links: Vec<&Entry> = entries.iter().filter(|e| refused.contains(&written(&e.name))).collect();
        if links.is_empty() || links.len() != refused.len() {
            return None;
        }
        let sizes = links.iter().map(|e| e.item.size.map(|s| s as usize)).collect::<Option<Vec<_>>>()?;
        let targets = self.read_targets(archive, &links, sizes.iter().sum(), password)?;
        let root = dest.canonicalize().ok()?;
        let (mut rest, mut created) = (&targets[..], true);
        for (e, size) in links.iter().zip(sizes) {
            let (target, next) = rest.split_at(size);
            rest = next;
            created &= create_link(&root, &written(&e.name), target, e.item.mtime, true).is_ok();
        }
        created.then_some(())
    }

    /// 7zz leaves out symlinks to `/` without an error: creates them.
    pub(super) fn create_root_links(
        &self,
        archive: &Path,
        entries: &[Entry],
        dest: &Path,
        password: &str,
    ) -> Result<(), String> {
        let entries = if entries.is_empty() { &self.listed } else { entries };
        let lost = |e: &&Entry| {
            e.item.kind == Kind::Symlink
                && e.item.size == Some(1)
                && fs::symlink_metadata(dest.join(written(&e.name))).is_err()
        };
        let mut links: Vec<&Entry> = entries.iter().filter(lost).collect();
        if links.is_empty() {
            return Ok(());
        }
        let read = |links: &[&Entry]| {
            // This can take as long as the extraction did, as in `create_refused`.
            self.permille.store(500, Relaxed);
            self.read_targets(archive, links, links.len(), password)
        };
        let targets = read(&links).or_else(|| {
            // 7zz lists a line break in a name as `_`, and can't select such names.
            links.retain(|e| !e.name.as_bytes().contains(&b'_'));
            read(&links)
        });
        let root = dest.canonicalize().map_err(|e| e.to_string())?;
        for (e, _) in links.iter().zip(targets.unwrap_or_default()).filter(|(_, target)| *target == b'/') {
            let path = written(&e.name);
            match create_link(&root, &path, b"/", e.item.mtime, false) {
                // The archive can have it twice.
                Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(format!("{}: {e}", path.display())),
                _ => {}
            }
        }
        Ok(())
    }

    /// The target of the symlink `entry`, which 7z and zip archives store as its contents, unlike those `Details::target`
    /// has. Blocks: in a solid block, 7zz decompresses everything before it. `cancel` stops it.
    pub fn link_target(&self, archive: &Path, entry: &Entry, password: &str) -> Option<OsString> {
        let size = usize::try_from(entry.item.size?).ok().filter(|s| *s > 0 && entry.item.kind == Kind::Symlink)?;
        self.read_targets(archive, &[entry], size, password).map(OsString::from_vec)
    }

    /// The targets of `links` one after another, if they have `total` bytes as listed.
    fn read_targets(&self, archive: &Path, links: &[&Entry], total: usize, password: &str) -> Option<Vec<u8>> {
        let names: Vec<&OsString> = links.iter().map(|e| &e.name).collect();
        let (args, list_path) = selection(archive, &names, &links.first()?.folders).ok()?;
        let mut cmd = Command::new("7zz");
        cmd.args(["x", "-so", "-bsp2", "-scsWIN", "-sccUTF-8"]).args(args).arg("--").arg(archive);
        let targets = self.read_output(&mut cmd, total, password);
        let _ = fs::remove_file(list_path);
        targets.filter(|t| t.len() == total)
    }

    /// What 7zz prints, up to just over `total` bytes. It has to write its progress to stderr.
    fn read_output(&self, cmd: &mut Command, total: usize, password: &str) -> Option<Vec<u8>> {
        let cmd = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let (Some(stdin), Some(stdout), Some(stderr)) = self.start(&self.child, cmd).ok()? else { return None };
        let mut output = Vec::new();
        let read = std::thread::scope(|s| {
            s.spawn(|| self.watch(stderr, None));
            send_password(stdin, password);
            // 7zz ends when it prints more, as the pipe is closed.
            stdout.take(total as u64 + 1).read_to_end(&mut output)
        });
        let status = wait(&self.child).ok()?;
        (read.is_ok() && status.success()).then_some(output)
    }

    /// Reads 7zz's `-bsp1` output, where ` 42%` is redrawn with backspaces, and the names `-bb1` adds: `- name`, before
    /// a file is extracted. 7zz writes to the file in `log` when that fails, before the next name.
    fn watch(&self, mut stdout: impl Read, log: Option<(Log, &File)>) {
        let start = self.permille.load(Relaxed);
        let (mut buf, mut text, mut current) = ([0; 4096], Vec::new(), None);
        while let Ok(n @ 1..) = stdout.read(&mut buf) {
            for b in &buf[..n] {
                match b {
                    b'\x08' => text.clear(),
                    b'\n' => {
                        if let (Some((log, errors)), Some(name)) = (&log, text.strip_prefix(b"- ")) {
                            // Symlinks wait for `restore_links`.
                            if let Some(done) = current.take().filter(|i: &&Item| i.kind != Kind::Symlink)
                                && errors.metadata().is_ok_and(|m| m.len() == 0)
                            {
                                log.payload.complete(done);
                            }
                            current = log.entries.get(&clean(&OsString::from_vec(name.to_vec())));
                        }
                        text.clear();
                    }
                    b'%' => {
                        let number = std::str::from_utf8(&text).ok().and_then(|t| t.trim().parse::<u32>().ok());
                        if let Some(number @ ..=100) = number {
                            self.permille.fetch_max(start + number * (1000 - start) / 100, Relaxed);
                        }
                        text.push(b'%');
                    }
                    b => text.push(*b),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lazyfs::Payload;

    #[test]
    fn name_after_large_size() {
        for (size, packed, line) in [
            ("1073741824000", "263200000", "                    ..... 1073741824000    263200000  disk.img"),
            ("1073741824000", "1073741824001", "                    ..... 1073741824000 1073741824001  disk.img"),
            ("", "", "                    .....                            disk.img"),
        ] {
            let details = format!("Size = {size}\nPacked Size = {packed}\nMethod = LZMA2:18 CRC64\n\n");
            assert_eq!(default_name(&details, line), Some("disk.img"), "{line}");
        }
    }

    #[test]
    fn absolute_symlinks() {
        let tmp = std::env::temp_dir().join(format!("8zip-symlinks-{}", std::process::id()));
        fs::create_dir_all(tmp.join("src/dir")).unwrap();
        fs::create_dir(tmp.join("real")).unwrap();
        symlink("real", tmp.join("alias")).unwrap();
        fs::write(tmp.join("src/dir/file"), "file").unwrap();
        let links = [("a", "/etc/hostname"), ("dir/b", "/tmp/ü/"), ("dir/c", "file")];
        for (name, target) in links {
            symlink(target, tmp.join("src").join(name)).unwrap();
        }
        let pack = "touch -hd 2001-01-01 a dir/b && touch -d 2001-01-01 dir && 7zz a -bso0 -snl ../t.7z . &&
            7zz a -bso0 -snl ../t.zip . && bsdtar -cf ../t.cpio --format newc a dir && bsdtar -cf ../t.xar --format xar a dir";
        assert!(Command::new("sh").arg("-c").arg(pack).current_dir(tmp.join("src")).status().unwrap().success());
        for name in ["t.7z", "t.zip", "t.cpio", "t.xar"] {
            let a = Archive::open(&tmp.join(name), "").unwrap();
            for (entries, out) in [(&a.entries[..], "listed"), (&[], "all")] {
                let dest = tmp.join("alias").join(format!("{name}-{out}"));
                Job::default().extract(&a.path, entries, &dest, "").unwrap();
                for (link, target) in links {
                    assert_eq!(fs::read_link(dest.join(link)).unwrap().as_os_str(), target, "{name} {out}");
                }
                for path in ["a", "dir", "dir/b"] {
                    let time = |dir: &Path| dir.join(path).symlink_metadata().unwrap().mtime();
                    assert_eq!(time(&dest), time(&tmp.join("src")), "{name} {out} {path}");
                }
            }
        }
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn refused_symlinks() {
        let tmp = std::env::temp_dir().join(format!("8zip-refused-{}", std::process::id()));
        let src = tmp.join("src");
        fs::create_dir_all(src.join("dir/sub")).unwrap();
        fs::write(src.join("a"), "a").unwrap();
        fs::write(src.join("z"), "z").unwrap();
        let links = [
            ("dir/b", "../a"),
            ("dir/c", "b"),
            ("dir/sub/d", "../../a"),
            ("dir/sub/e : f", ".. : /a"),
            ("f", "dir/c"),
            ("out", "../../outside"),
            // 7zz accepts these, but can't select the second.
            ("ok", "a"),
            ("dir/line\nbreak", "sub"),
        ];
        for (name, target) in links {
            symlink(target, src.join(name)).unwrap();
        }
        let pack = "touch -hd 2001-01-01 dir/b && touch -d 2001-01-01 dir && 7zz a -bso0 -snl ../t.7z . &&
            7zz a -bso0 -snl ../t.zip . && 7zz a -bso0 -snl -psecret ../secret.7z . && bsdtar -cf ../t.cpio --format newc *";
        assert!(Command::new("sh").arg("-c").arg(pack).current_dir(&src).status().unwrap().success());
        for name in ["t.7z", "t.zip", "secret.7z", "t.cpio"] {
            let a = Archive::open(&tmp.join(name), "").unwrap();
            // For a drop target too, which gets no partial result.
            let payload = Payload::new(tmp.join(format!("{name}-dragged")));
            for (job, entries, dest) in [
                (Job::default(), &a.entries[..], tmp.join(format!("{name}-out"))),
                (Job::default(), &[], tmp.join(format!("{name}-all"))),
                (Job::serving(payload.clone()), &a.entries, payload.data.clone()),
            ] {
                assert_eq!(job.extract(&a.path, entries, &dest, "secret"), Ok(()), "{name}");
                assert!(["a", "z"].iter().all(|f| fs::read_to_string(dest.join(f)).unwrap() == *f));
                for (link, target) in links {
                    assert_eq!(fs::read_link(dest.join(link)).unwrap().as_os_str(), target, "{name} {link}");
                }
                for path in ["dir", "dir/b"] {
                    let time = |dir: &Path| dir.join(path).symlink_metadata().unwrap().mtime();
                    assert_eq!(time(&dest), time(&src), "{name} {path}");
                }
            }
        }
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn many_refused_symlinks() {
        let tmp = std::env::temp_dir().join(format!("8zip-many-refused-{}", std::process::id()));
        let dir = ["d".repeat(250).as_str(); 4].join("/");
        fs::create_dir_all(tmp.join("src").join(&dir)).unwrap();
        // Their names take more than the 2 MiB that the system allows for arguments.
        let names: Vec<String> = (0..2500).map(|n| format!("{dir}/{n}")).collect();
        for name in &names {
            symlink("../a", tmp.join("src").join(name)).unwrap();
        }
        let mut add = Command::new("7zz");
        add.args(["a", "-bso0", "-snl", "../t.7z", "."]).current_dir(tmp.join("src"));
        assert!(add.status().unwrap().success());
        let a = Archive::open(&tmp.join("t.7z"), "").unwrap();
        let dest = tmp.join("out");
        assert_eq!(Job::default().extract(&a.path, &a.entries, &dest, ""), Ok(()));
        assert!(names.iter().all(|n| fs::read_link(dest.join(n)).unwrap().as_os_str() == "../a"));
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn refused_symlinks_replace_nothing() {
        let tmp = std::env::temp_dir().join(format!("8zip-replace-{}", std::process::id()));
        for dir in ["one", "two/dir", "root/real", "outside"] {
            fs::create_dir_all(tmp.join(dir)).unwrap();
        }
        fs::write(tmp.join("one/x"), "").unwrap();
        symlink("../a", tmp.join("two/x")).unwrap();
        symlink("../outside", tmp.join("two/dir/link")).unwrap();
        fs::hard_link(tmp.join("two/dir/link"), tmp.join("two/moved")).unwrap();
        // An empty file after a symlink with the same name, and a hard link that moves a symlink.
        let pack = "bsdtar -cf twice.cpio --format newc -C two x -C ../one x && bsdtar -cf t.ova -C two dir moved";
        assert!(Command::new("sh").arg("-c").arg(pack).current_dir(&tmp).status().unwrap().success());
        for (name, file) in [("twice.cpio", "x"), ("t.ova", "moved")] {
            let a = Archive::open(&tmp.join(name), "").unwrap();
            let dest = tmp.join(format!("{name}-out"));
            assert!(Job::keeping().extract(&a.path, &a.entries, &dest, "").is_err(), "{name}");
            assert!(fs::symlink_metadata(dest.join(file)).unwrap().is_file(), "{name}");
        }

        let root = tmp.join("root").canonicalize().unwrap();
        symlink("../outside", root.join("link")).unwrap();
        for (file, text) in [("outside/empty", ""), ("root/real/empty", ""), ("root/real/full", "text")] {
            fs::write(tmp.join(file), text).unwrap();
        }
        let create = |path: &str, target: &[u8]| create_link(&root, Path::new(path), target, SystemTime::now(), true);
        for path in ["link/empty", "link", "real", "real/full", "real/none"] {
            assert!(create(path, b"target").is_err(), "{path}");
        }
        assert!(create("real/empty", b"a\0").is_err() && create("real/empty", b"target").is_ok());
        assert!(fs::symlink_metadata(tmp.join("outside/empty")).unwrap().is_file());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn symlinks_in_damaged_archive() {
        let tmp = std::env::temp_dir().join(format!("8zip-damaged-links-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("a"), "a").unwrap();
        fs::write(tmp.join("z"), vec![b'z'; 1 << 20]).unwrap();
        symlink("a", tmp.join("link")).unwrap();
        symlink("../a", tmp.join("refused")).unwrap();
        // One solid block, stored.
        let mut add = Command::new("7zz");
        add.args(["a", "-bso0", "-snl", "-mx0", "-ms=on", "t.7z", "a", "link", "refused", "z"]).current_dir(&tmp);
        assert!(add.status().unwrap().success());
        let path = tmp.join("t.7z");
        let mut bytes = fs::read(&path).unwrap();
        bytes[1 << 19] ^= 1;
        fs::write(&path, bytes).unwrap();
        let a = Archive::open(&path, "").unwrap();
        let (job, dest) = (Job::keeping(), tmp.join("out"));
        assert!(job.extract(&a.path, &a.entries, &dest, "").is_err() && job.partial());
        assert_eq!(fs::read_link(dest.join("link")).unwrap().as_os_str(), "a");
        assert_eq!(fs::read_to_string(dest.join("a")).unwrap(), "a");
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn single_file() {
        let tmp = std::env::temp_dir().join(format!("8zip-single-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("f"), "text").unwrap();
        for (name, inside, filter) in [
            ("a.txt.xz", "a.txt", "--xz"),
            ("a.txt.bz2", "a.txt", "--bzip2"),
            ("a.txt.zst", "a.txt", "--zstd"),
            ("a.txt.lzma", "a.txt", "--lzma"),
            ("a.txt.Z", "a.txt", "--compress"),
            ("a.txt.gz", "a.txt", "--gzip"),
            ("no extension", "no extension~", "--xz"),
            ("trail .xz", "trail", "--xz"),
            ("b.xz.001", "b", "--xz"),
            ("foo.001", "foo~", "--xz"),
            (" naïve.xz", " naïve", "--xz"),
        ] {
            let mut pack = Command::new("bsdtar");
            pack.args(["-cf", name, "--format=raw", filter, "f"]).current_dir(&tmp);
            assert!(pack.status().unwrap().success());
            let a = Archive::open(&tmp.join(name), "").unwrap();
            let paths: Vec<_> = a.entries.iter().map(|e| e.item.path.as_path()).collect();
            assert_eq!(paths, [Path::new(inside)], "{name}");
            assert!(a.entries[0].item.mtime > SystemTime::UNIX_EPOCH, "{name}");
            let dest = tmp.join("out").join(name);
            Job::default().extract(&a.path, &a.entries, &dest, "").unwrap();
            assert_eq!(fs::read_to_string(dest.join(inside)).unwrap(), "text", "{name}");
        }
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn nothing_extracted() {
        let tmp = std::env::temp_dir().join(format!("8zip-nothing-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("f"), "text").unwrap();
        for (name, filter) in [("new\nline.xz", "--xz"), ("new\nline.gz", "--gzip")] {
            let path = tmp.join(name);
            let mut pack = Command::new("bsdtar");
            pack.arg("-cf").arg(&path).args(["--format=raw", filter, "f"]).current_dir(&tmp);
            assert!(pack.status().unwrap().success());
            let a = Archive::open(&path, "").unwrap();
            assert_eq!(a.entries.len(), 1, "{path:?}");
            let dest = tmp.join("out");
            let job = Job::serving(Payload::new(dest.clone()));
            job.extract(&a.path, &a.entries, &dest, "").unwrap();
            assert_eq!(job.missing(), [a.entries[0].item.path.clone()], "a drop target can't find it");
            fs::remove_dir_all(dest).unwrap();
        }
        fs::write(tmp.join("new\nline"), "").unwrap();
        let mut pack = Command::new("7zz");
        pack.args(["a", "-bso0", "t.zip", "f", "new\nline"]).current_dir(&tmp);
        assert!(pack.status().unwrap().success());
        let (a, dest) = (Archive::open(&tmp.join("t.zip"), "").unwrap(), tmp.join("out"));
        assert!(Job::default().extract(&a.path, &a.below(&["new_line".into()]), &dest, "").is_err());
        assert!(!dest.exists());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn odd_names() {
        let tmp = std::env::temp_dir().join(format!("8zip-odd-{}", std::process::id()));
        let src = tmp.join("src");
        fs::create_dir_all(&src).unwrap();
        let names = [&b"ok.txt"[..], b"caf\xe9.txt", b"a\rb", b"end\r", "na\u{ef}ve".as_bytes()].map(OsStr::from_bytes);
        for name in names.iter().chain([&OsStr::new("other")]) {
            fs::write(src.join(name), name.as_bytes()).unwrap();
        }
        for archive in ["t.zip", "t.7z"] {
            let mut pack = Command::new("7zz");
            pack.args(["a", "-bso0"]).arg(tmp.join(archive)).arg(".").current_dir(&src);
            assert!(pack.status().unwrap().success());
            let a = Archive::open(&tmp.join(archive), "").unwrap();
            let dest = tmp.join("out").join(archive);
            Job::default().extract(&a.path, &a.below(&names.map(PathBuf::from)), &dest, "").unwrap();
            for name in names {
                assert_eq!(fs::read(dest.join(name)).unwrap(), name.as_bytes(), "{archive} {name:?}");
            }
            assert!(!dest.join("other").exists(), "{archive}");
        }
        for (name, filter) in [("caf\u{e9}.xz", "--xz"), ("caf\u{e9}.gz", "--gzip")] {
            // Latin-1
            let path = tmp.join(OsString::from_vec(name.chars().map(|c| c as u8).collect()));
            let mut pack = Command::new("bsdtar");
            pack.arg("-cf").arg(&path).args(["--format=raw", filter, "ok.txt"]).current_dir(&src);
            assert!(pack.status().unwrap().success());
            let a = Archive::open(&path, "").unwrap();
            let dest = tmp.join("out").join(name);
            Job::default().extract(&a.path, &a.entries, &dest, "").unwrap();
            assert_eq!(fs::read(dest.join(OsStr::from_bytes(b"caf\xe9"))).unwrap(), b"ok.txt", "{name}");
        }
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn names_with_newlines() {
        let tmp = std::env::temp_dir().join(format!("8zip-newline-{}", std::process::id()));
        let src = tmp.join("src");
        fs::create_dir_all(src.join("dir")).unwrap();
        for name in ["ok_1", "new\nline", "dir/new\nline", "other"] {
            fs::write(src.join(name), name).unwrap();
        }
        for archive in ["t.zip", "t.7z"] {
            let mut pack = Command::new("7zz");
            pack.args(["a", "-bso0"]).arg(tmp.join(archive)).arg(".").current_dir(&src);
            assert!(pack.status().unwrap().success());
            let a = Archive::open(&tmp.join(archive), "").unwrap();
            let extract = |entries: &[Entry], dest: &str| {
                let (job, dest) = (Job::default(), tmp.join(format!("{dest}-{archive}")));
                job.extract(&a.path, entries, &dest, "").unwrap();
                (job.missing(), dest)
            };
            let (missing, dest) = extract(&[], "all");
            assert!(missing.is_empty() && dest.join("new\nline").exists() && dest.join("dir/new\nline").exists());
            let (missing, dest) = extract(&a.below(&["ok_1".into(), "new_line".into(), "dir".into()]), "some");
            assert_eq!(missing, [Path::new("new_line")], "{archive}");
            assert!(dest.join("ok_1").exists() && dest.join("dir/new\nline").exists(), "{archive}");
        }
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn many_odd_names() {
        let tmp = std::env::temp_dir().join(format!("8zip-many-{}", std::process::id()));
        let src = tmp.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("ok"), "ok").unwrap();
        fs::write(src.join("not selected"), "").unwrap();
        // Both kinds are too long together for arguments.
        for i in 0..10_000 {
            let name = format!("{i}{:-<220}", "");
            fs::write(src.join(OsString::from_vec([name.as_bytes(), b"\xe9"].concat())), "").unwrap();
            fs::write(src.join(format!("{name}\r")), "").unwrap();
        }
        let mut pack = Command::new("7zz");
        pack.args(["a", "-bso0", "-mx0", "../t.zip", "."]).current_dir(&src);
        assert!(pack.status().unwrap().success());
        let mut a = Archive::open(&tmp.join("t.zip"), "").unwrap();
        a.entries.retain(|e| e.name != "not selected");
        let (job, dest) = (Job::default(), tmp.join("out"));
        job.extract(&a.path, &a.entries, &dest, "").unwrap();
        assert_eq!(fs::read_to_string(dest.join("ok")).unwrap(), "ok");
        let missing = job.missing();
        assert!(!missing.is_empty() && missing.iter().all(|p| p.as_os_str().as_bytes().ends_with(b"\r")));
        assert_eq!(fs::read_dir(&dest).unwrap().count() + missing.len(), a.entries.len());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn gzip_size_is_unknown() {
        let tmp = std::env::temp_dir().join(format!("8zip-gzip-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("f"), "text").unwrap();
        let mut pack = Command::new("bsdtar");
        pack.args(["-cf", "one.gz", "--format=raw", "--gzip", "f"]).current_dir(&tmp);
        assert!(pack.status().unwrap().success());
        fs::write(tmp.join("two.gz"), fs::read(tmp.join("one.gz")).unwrap().repeat(2)).unwrap();
        let a = Archive::open(&tmp.join("two.gz"), "").unwrap();
        assert_eq!(a.entries[0].item.size, None);
        let dest = tmp.join("out");
        Job::default().extract(&a.path, &a.entries, &dest, "").unwrap();
        assert_eq!(fs::read_to_string(dest.join("two")).unwrap(), "texttext");
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn encrypted() {
        let tmp = std::env::temp_dir().join(format!("8zip-encrypted-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("a.txt"), "secret text").unwrap();
        for (name, password, options) in
            [("data.7z", "pässwörd €", "-mhe=off"), ("names.7z", "pässwörd €", "-mhe=on"), ("t.zip", "a b", "-tzip")]
        {
            let mut add = Command::new("7zz");
            add.args(["a", "-bso0", options, &format!("-p{password}"), name, "a.txt"]).current_dir(&tmp);
            assert!(add.status().unwrap().success());
            let path = tmp.join(name);
            if name == "names.7z" {
                for wrong in ["", "wrong"] {
                    assert_eq!(Archive::open(&path, wrong).err().as_deref(), Some(WRONG_PASSWORD));
                }
            }
            let a = Archive::open(&path, if name == "names.7z" { password } else { "" }).unwrap();
            assert!(a.entries.len() == 1 && a.entries[0].encrypted, "{name}");
            let dest = tmp.join("out").join(name);
            for wrong in ["", "wrong"] {
                let result = Job::default().extract(&a.path, &a.entries, &dest, wrong);
                assert_eq!(result.err().as_deref(), Some(WRONG_PASSWORD), "{name}");
                assert!(!dest.exists());
            }
            Job::default().extract(&a.path, &a.entries, &dest, password).unwrap();
            assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "secret text", "{name}");
        }
        fs::remove_dir_all(tmp).unwrap();
    }

    /// Only the unfree RAR can create these, so they are from libarchive's tests.
    #[test]
    fn rar() {
        let tmp = std::env::temp_dir().join(format!("8zip-rar-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let open = |name: &str, hex: &str| {
            let hex: Vec<u8> = hex.bytes().filter(|b| *b != b' ').collect();
            let byte = |h: &[u8]| u8::from_str_radix(std::str::from_utf8(h).unwrap(), 16).unwrap();
            fs::write(tmp.join(name), hex.chunks(2).map(byte).collect::<Vec<_>>()).unwrap();
            Archive::open(&tmp.join(name), "").unwrap()
        };
        // test_read_format_rar4_solid_encrypted.rar: compressed.
        let a = open(
            "t.tar.rar",
            "526172211a07003bd07308000d00000000000000216174c4943200300000001200000002556e5aee645776581d33050020000000 \
            612e747874000000000000000000f0fc4c1bdc4ccb6013d89a1143f1839e01e6e878042e9177e307e10f8b717a13643fc671a01c \
            8b33d87621898ab7191339cd80ce365674d49432001000000012000000028514faa9675776581d33050020000000622e7478748f \
            16d5c84150acf500b072a0348ab5ed06aa09fdafd8afcf2b335ff87bc32374d4943200100000001200000002353d9a946e577658 \
            1d33050020000000632e74787469b2269c812260b600b03e482d907d61f724aefbf9e0441b0da1fd9eacdd3674d4943200100000 \
            00120000000225e1ba264d6476581d33050020000000642e747874a32e1ae4aedb05cd00f0fb618f7ea32c0e078155276d39dc30 \
            8e1aa6a6c43d7b00400700",
        );
        assert!(a.entries.len() == 4 && a.entries.iter().all(|e| e.encrypted));
        let dest = tmp.join("encrypted");
        let wrong = Job::default().extract(&a.path, &a.entries, &dest, "wrong");
        assert_eq!(wrong.err().as_deref(), Some(WRONG_PASSWORD));
        Job::default().extract(&a.path, &a.entries, &dest, "password").unwrap();
        assert_eq!(fs::read_to_string(dest.join("d.txt")).unwrap(), "This is from d.txt");

        // test_read_format_rar5_unicode.rar: a file, a hard link and a Windows symlink.
        let a = open(
            "links.rar",
            "526172211a070100f3e182eb0b01050700060101808080003cfd32102802030b8d00048d0020e6c6e6eb8000000cf09f918bf09f \
            8c8e2e7478740a030246897856f2ebd90148656c6c6f2c20776f726c642123d98b084802031c00040d20000000008000001de292 \
            bde29390e293a1e2939320e29381e29398e2939de2939a2e7478740a030246897856f2ebd901100504000cf09f918bf09f8c8e2e \
            74787490d1ce476102031c000400a0080000000080000035f09d92aef09d938ef09d9382f09d92b7f09d919cf09d9381f09d92be \
            f09d92b820f09d90bff09d92bef09d9383f09d93802e7478740a03021e5c7a9e04ecd901100502000cf09f918bf09f8c8e2e7478 \
            741d77565103050400",
        );
        let kinds: Vec<Kind> = a.entries.iter().map(|e| e.item.kind.clone()).collect();
        assert!(kinds == [Kind::File, Kind::File, Kind::Symlink]);
        let dest = tmp.join("links");
        Job::default().extract(&a.path, &a.entries, &dest, "").unwrap();
        for e in &a.entries {
            assert_eq!(fs::read_to_string(dest.join(&e.item.path)).unwrap(), "Hello, world!");
        }
        // The hard link alone.
        let dest = tmp.join("link");
        Job::default().extract(&a.path, &a.entries[1..2], &dest, "").unwrap();
        assert_eq!(fs::read_to_string(dest.join(&a.entries[1].item.path)).unwrap(), "Hello, world!");
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);

        // Made by hand: `d/e/a`, `d/b`, and the hard links `link` and `d/link` to `d/e/a`.
        let a = open(
            "dirs.rar",
            "526172211a070100c51a3332030100009afae370140202050405a4830286a61036000105642f652f6168656c6c6f7e2cc0c61202 \
             02050405a48302203558d9000103642f626f746865724700568f1e02030a000400a48302000000000001046c696e6b0905040005 \
             642f652f615f24bebd2002030a000400a4830200000000000106642f6c696e6b0905040005642f652f6119b23a3503050000",
        );
        for (n, (selection, files)) in
            [(&["link"][..], &["link"][..]), (&["d/link"], &["d", "d/link"]), (&["link", "d/b"], &["d", "d/b", "link"])]
                .into_iter()
                .enumerate()
        {
            let dest = tmp.join(format!("dirs{n}"));
            let selection: Vec<PathBuf> = selection.iter().map(PathBuf::from).collect();
            Job::default().extract(&a.path, &a.below(&selection), &dest, "").unwrap();
            let found = Command::new("find").arg(&dest).args(["-mindepth", "1", "-printf", "%P\n"]).output().unwrap();
            let mut found: Vec<_> = std::str::from_utf8(&found.stdout).unwrap().lines().collect();
            found.sort();
            assert_eq!(found, files);
            let link = dest.join(&selection[0]);
            assert_eq!(fs::read_to_string(link).unwrap(), "hello");
        }

        // Made by hand: `link` to `x/b`, and `x/../b`, which 7zz writes to `x/b` too, before or after it.
        let collide = [
            "526172211a070100c51a33320301000040839e37150202080408a4830286bfa998000106782f2e2e2f6273656c6563746564c923 \
             2fff120202050405a48302650d3f4d000103782f626578747261121e12831b0201080400a48302000000000001046c696e6b0705 \
             040003782f6219b23a3503050000",
            "526172211a070100c51a333203010000c9232fff120202050405a48302650d3f4d000103782f62657874726140839e3715020208 \
             0408a4830286bfa998000106782f2e2e2f6273656c6563746564121e12831b0201080400a48302000000000001046c696e6b0705 \
             040003782f6219b23a3503050000",
        ];
        for (n, hex) in collide.into_iter().enumerate() {
            let a = open(&format!("collide{n}.rar"), hex);
            let dest = tmp.join(format!("collide{n}"));
            let selection: Vec<Entry> = a.entries.iter().filter(|e| e.name != "x/b").cloned().collect();
            assert_eq!(selection.len(), 2);
            Job::default().extract(&a.path, &selection, &dest, "").unwrap();
            assert_eq!(fs::read_to_string(dest.join("x/b")).unwrap(), "selected");
        }

        // Made by hand: `link` to `../victim/f`.
        let a = open(
            "dotdot.rar",
            "526172211a070100c51a33320301000074aeb79a1a0202040404a483025231fb8d00010b2e2e2f76696374696d2f666576696c06 \
             33fd8a230201100400a48302000000000001046c696e6b0f0504000b2e2e2f76696374696d2f6619b23a3503050000",
        );
        let victim = tmp.join("victim");
        fs::create_dir(&victim).unwrap();
        fs::write(victim.join("f"), "mine").unwrap();
        let dest = tmp.join("dotdot");
        Job::default().extract(&a.path, &a.below(&["link".into()]), &dest, "").unwrap_err();
        assert!(!dest.exists());
        // Nor through a symlink.
        fs::create_dir(&dest).unwrap();
        std::os::unix::fs::symlink(&victim, dest.join("s")).unwrap();
        for name in ["../victim/f", "s/f"] {
            remove_extra(&[&name.into()], &HashSet::new(), &dest).unwrap();
        }
        assert_eq!(fs::read_to_string(victim.join("f")).unwrap(), "mine");
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn missing_part_of_split_zip() {
        let tmp = std::env::temp_dir().join(format!("8zip-split-zip-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("f"), vec![b'a'; 5000]).unwrap();
        let zip = Command::new("7zz").args(["a", "-mx0", "-v3000b", "a.zip", "f"]).current_dir(&tmp).output().unwrap();
        assert!(zip.status.success());
        fs::remove_file(tmp.join("a.zip.002")).unwrap();
        let error = Archive::open(&tmp.join("a.zip.001"), "").err().unwrap();
        assert!(error.starts_with("A part is missing. "), "{error}");
        fs::remove_dir_all(tmp).unwrap();
    }

    /// Made by hand: the file `a` in two volumes.
    #[test]
    fn later_part_of_rar() {
        let tmp = std::env::temp_dir().join(format!("8zip-parts-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let tmp = fs::canonicalize(tmp).unwrap();
        let one =
            b"Rar!\x1a\x07\x01\x00\x53\x2a\x34\x45\x03\x01\x00\x01\xaa\xa6\xa6\xb8\x10\x02\x12\x03\x04\x05\xa4\x83\x02\
            \x1b\xf1\x0b\xe5\x00\x01\x01ahel\x8f\x82\x3d\x42\x03\x05\x00\x01";
        let two =
            b"Rar!\x1a\x07\x01\x00\xed\x55\x34\xd7\x04\x01\x00\x03\x01\xdc\x95\xf1\x5b\x10\x02\x0a\x02\x04\x05\xa4\
            \x83\x02\x86\xa6\x10\x36\x00\x01\x01alo\x19\xb2\x3a\x35\x03\x05\x00\x00";
        fs::write(tmp.join("x.part2.rar"), two).unwrap();
        assert_eq!(Archive::open(&tmp.join("x.part2.rar"), "").err().as_deref(), Some(LATER_PART));
        // Another archive with the name of the first part.
        fs::write(tmp.join("other"), "other").unwrap();
        let zip = Command::new("7zz").args(["a", "-tzip", "x.part1.rar", "other"]).current_dir(&tmp).output().unwrap();
        assert!(zip.status.success());
        assert_eq!(Archive::open(&tmp.join("x.part2.rar"), "").err().as_deref(), Some(LATER_PART));
        fs::write(tmp.join("x.part1.rar"), one).unwrap();
        fs::write(tmp.join("m.part1.rar"), one).unwrap();
        let error = Archive::open(&tmp.join("m.part1.rar"), "").err().unwrap();
        assert!(error.starts_with("m.part2.rar is missing. "), "{error}");
        let a = Archive::open(&tmp.join("x.part2.rar"), "").unwrap();
        assert_eq!(a.path, tmp.join("x.part1.rar"));
        Job::default().extract(&a.path, &a.entries, &tmp.join("out"), "").unwrap();
        assert_eq!(fs::read_to_string(tmp.join("out/a")).unwrap(), "hello");

        // RAR4, where the second part also has all of `b`.
        let two = b"Rar!\x1a\x07\x00\x19\x7a\x73\x11\x00\x0d\x00\x00\x00\x00\x00\x00\x00\xb5\xa0\x74\x01\x80\x21\x00\x02\x00\
            \x00\x00\x05\x00\x00\x00\x03\x86\xa6\x10\x36\x00\x00\x21\x5a\x14\x30\x01\x00\xa4\x81\x00\x00alo\x36\x3d\x74\x00\
            \x80\x21\x00\x05\x00\x00\x00\x05\x00\x00\x00\x03\x4f\x29\x59\xc4\x00\x00\x21\x5a\x14\x30\x01\x00\xa4\x81\x00\x00\
            bwhole\x40\xff\x7b\x08\x40\x09\x00\x01\x00";
        fs::write(tmp.join("v.part2.rar"), two).unwrap();
        let a = Archive::open(&tmp.join("v.part2.rar"), "").unwrap();
        assert_eq!(a.path, tmp.join("v.part2.rar"));
        Job::default().extract(&a.path, &a.below(&["b".into()]), &tmp.join("b"), "").unwrap();
        assert_eq!(fs::read_to_string(tmp.join("b/b")).unwrap(), "whole");

        for (part, first) in
            [("y.part10.rar", "y.part1.rar"), ("z.part10.rar", "z.part01.rar"), ("o.r00", "o.rar"), ("O.S01", "O.RAR")]
        {
            assert_eq!(first_part(&tmp.join(part)), None);
            fs::write(tmp.join(first), "").unwrap();
            assert_eq!(first_part(&tmp.join(part)), Some(tmp.join(first)));
        }
        // Not named like a part.
        fs::write(tmp.join("photos1.rar"), "").unwrap();
        assert_eq!(first_part(&tmp.join("photos2.rar")), None);
        fs::remove_dir_all(tmp).unwrap();
    }

    /// 7zz reads these, and lists hard links without a size.
    #[test]
    fn hard_links_in_ova() {
        let tmp = std::env::temp_dir().join(format!("8zip-ova-{}", std::process::id()));
        fs::create_dir_all(tmp.join("d")).unwrap();
        fs::write(tmp.join("d/a"), "hello").unwrap();
        fs::hard_link(tmp.join("d/a"), tmp.join("link")).unwrap();
        let pack = |name: &str, files: &[&str]| {
            let path = tmp.join(name);
            let tar = Command::new("bsdtar").arg("-C").arg(&tmp).arg("-cf").arg(&path).args(files).status();
            assert!(tar.unwrap().success());
            Archive::open(&path, "").unwrap()
        };
        let a = pack("t.ova", &["d/a", "link"]);
        assert!(a.entries.iter().all(|e| e.item.size == Some(5) && !e.rewritten));
        let dest = tmp.join("out");
        Job::default().extract(&a.path, &a.below(&["link".into()]), &dest, "").unwrap();
        assert_eq!(fs::read_to_string(dest.join("link")).unwrap(), "hello");
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);
        // The second `d/a` is a link to the first.
        let a = pack("twice.ova", &["d/a", "link", "d/a"]);
        let link = a.entries.iter().find(|e| e.name == "link").unwrap();
        assert!(link.item.size.is_none() && link.rewritten);
        fs::remove_dir_all(tmp).unwrap();
    }
}
