//! Listing and extraction through external tools: `bsdtar` for tar archives, `7zz` for everything else.
use crate::lazyfs::{Item, Kind, Payload, remove_tree};
use gtk::prelude::FileExt;
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, BufRead, BufReader, ErrorKind, Read, Seek, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, PermissionsExt, symlink},
    },
    path::{Component, Path, PathBuf},
    process::{Child, ChildStdin, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime},
};

/// The error when a password is missing or wrong. A damaged encrypted archive can look the same.
pub const WRONG_PASSWORD: &str = "Wrong password";

/// What 7zz reports for a file with a wrong password or damage, before its name.
const MAYBE_WRONG: &str = " in encrypted file. Wrong password? : ";
const CANNOT_OPEN: &str = "Cannot open encrypted archive. Wrong password?";

/// What 7zz reports for a symlink or hard link it refuses, before its name.
const REFUSED: [&str; 2] =
    ["ERROR: Dangerous link path was ignored : ", "ERROR: Dangerous link via another link was ignored : "];

const DAMAGED: &str = "The archive is damaged";
const DAMAGED_SPLIT: &str =
    "The archive is damaged or a part is missing. All parts of a split archive must be in the same folder";
const LATER_PART: &str = "This is a later part of a split archive. All parts must be in the same folder";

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

/// The files that hold the tar archive at `path`: for the first part of a split one (`.tar.001`, `.tar.gz.001`), all
/// parts up to a missing one.
fn parts(path: &Path) -> Vec<PathBuf> {
    let mut parts = vec![path.to_owned()];
    if path.extension().is_some_and(|e| e == "001") {
        parts.extend((2..).map(|n| path.with_extension(format!("{n:03}"))).take_while(|p| p.exists()));
    }
    parts
}

fn total_size(parts: &[PathBuf]) -> Result<u64, String> {
    parts.iter().map(|p| fs::metadata(p).map(|m| m.len())).sum::<io::Result<u64>>().map_err(|e| e.to_string())
}

/// `error` from reading the tar archive at `path`, or that a part can be missing when that is split and damaged.
fn tar_error(path: &Path, error: String, listing: bool) -> String {
    let split = is_tar(path) && path.extension().is_some_and(|e| e == "001");
    // Also when the program that bsdtar needs for some compressions is not installed.
    let program_failed =
        error.contains("bsdtar: Child process exited") || error.contains("archive: Child process exited");
    // Extracting also fails for other reasons, such as a full disk.
    let damage = listing
        || error == DAMAGED
        || error.starts_with("bsdtar: Error opening archive: ")
        || error.contains(": Truncated tar archive")
        || error.contains(": Damaged tar archive");
    if split && damage && !program_failed { DAMAGED_SPLIT.into() } else { error }
}

fn ends_with_zero(path: &Path) -> bool {
    let mut last = [1];
    let read = File::open(path).and_then(|mut f| f.seek(io::SeekFrom::End(-1)).and_then(|_| f.read_exact(&mut last)));
    read.is_ok() && last == [0]
}

/// The type of a compressed tar archive that 7zz has to decompress, as bsdtar doesn't check the gzip checksum, and can
/// miss the last one of the others: it stops reading at the end-of-archive marker.
fn compression(path: &Path) -> Option<&'static str> {
    let mut head = [0; 4];
    File::open(path).and_then(|mut f| f.read_exact(&mut head)).ok()?;
    match head {
        [0x1f, 0x8b, ..] => Some("gzip"),
        [b'B', b'Z', b'h', _] => Some("bzip2"),
        [0xfd, b'7', b'z', b'X'] => Some("xz"),
        // The second is a skippable frame, which pzstd starts with.
        [0x28, 0xb5, 0x2f, 0xfd] | [0x50..=0x5f, 0x2a, 0x4d, 0x18] => Some("zstd"),
        _ => None,
    }
}

/// How many threads 7zz gets to decompress an xz file, at least 1. Each thread reads a block ahead, which costs memory
/// and makes the progress too optimistic, so large blocks get fewer threads.
fn xz_threads(path: &Path) -> u64 {
    let mut head = Vec::new();
    let read = File::open(path).and_then(|f| f.take(32).read_to_end(&mut head));
    // Only blocks that state both their sizes can be decompressed in parallel.
    if read.is_err() || !head.starts_with(b"\xfd7zXZ\0") || head.get(13).is_none_or(|flags| flags & 0xc0 != 0xc0) {
        return 1;
    }
    // The compressed and the uncompressed size: 7 bits per byte, lowest first, the last byte without the top bit.
    let size = head[14..].split_inclusive(|b| b & 0x80 == 0).nth(1);
    let size = size.map_or(u64::MAX, |n| n.iter().rev().fold(0, |v, b| v << 7 | (b & 0x7f) as u64));
    ((150 << 20) / size.max(1)).clamp(1, 6)
}

/// `./a//b` → `a/b`, and `/a` → `a`: the tools extract absolute names below the destination too.
fn clean(name: &OsString) -> PathBuf {
    Path::new(name).components().filter(|c| matches!(c, Component::Normal(_) | Component::ParentDir)).collect()
}

/// Where 7zz extracts the file `name`: it drops `..`.
fn written(name: &OsString) -> PathBuf {
    clean(name).components().filter(|c| *c != Component::ParentDir).collect()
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
fn list_7z(path: &mut PathBuf, password: &str) -> Result<Vec<Entry>, String> {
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
    let mut magic = [0; 2];
    let gzip = File::open(path).and_then(|mut f| f.read_exact(&mut magic)).is_ok() && magic == [0x1f, 0x8b];
    // 7zz gives files without a time the archive's.
    let archive_time = fs::metadata(path).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
    let encode = |name: &str| OsString::from_vec(name.chars().map(|c| c as u8).collect());
    let mut links = HashMap::new();
    let mut entries: Vec<Entry> = text
        .split("\n\n")
        .filter_map(|block| {
            let get = |key: &str| block.split('\n').find_map(|l| l.strip_prefix(key)?.strip_prefix(" = "));
            let name = encode(get("Path")?);
            if let Some(target) = get("Hard Link").filter(|t| !t.is_empty()) {
                links.insert(name.clone(), encode(target));
            }
            let attrs = get("Attributes").unwrap_or("");
            let mode = attrs.split(' ').next_back().unwrap_or("");
            // Windows symlinks have no mode, and those to directories are listed as folders.
            let symlink = mode.starts_with('l') || get("Symbolic Link").is_some_and(|target| !target.is_empty());
            let kind = if symlink {
                Kind::Symlink
            } else if get("Folder") == Some("+") || attrs.starts_with('D') || mode.starts_with('d') {
                Kind::Dir
            } else {
                Kind::File
            };
            let mtime = get("Modified")
                .and_then(|m| {
                    let n: Vec<i32> = m.get(..19)?.split(['-', ' ', ':']).map_while(|p| p.parse().ok()).collect();
                    let [y, mo, d, h, mi, s] = n[..] else { return None };
                    gtk::glib::DateTime::from_local(y, mo, d, h, mi, s as f64).ok()
                })
                .map_or(archive_time, |t| time(t.to_unix()));
            Some(Entry {
                item: Item {
                    path: clean(&name),
                    kind,
                    size: get("Size").filter(|_| !gzip).and_then(|s| s.parse().ok()),
                    mtime,
                    executable: mode.contains('x'),
                },
                encrypted: get("Encrypted") == Some("+"),
                links: Arc::default(),
                rewritten: false,
                folders: Arc::default(),
                name,
            })
        })
        .collect();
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

/// The name 7zz gives a file whose name the archive doesn't store. Only its table shows it, in the last column.
/// `details` is the `-slt` listing of the same archive.
fn default_name<'a>(details: &str, table: &'a str) -> Option<&'a str> {
    // Sizes over 12 digits push the name to the right.
    let sizes = details.lines().filter_map(|l| l.strip_prefix("Size = ").or(l.strip_prefix("Packed Size = ")));
    let column = 53 + sizes.map(|s| s.len().saturating_sub(12)).sum::<usize>();
    table.lines().next()?.get(column..).filter(|n| !n.is_empty())
}

fn time(unix: i64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(unix.max(0) as u64)
}

fn list_tar(path: &Path, job: &Job) -> Result<Vec<Entry>, String> {
    // mtree does not tell hard links from empty files, `-vv` lists them on stderr. With `-P` also the leading `/` of
    // absolute names, which mtree drops.
    let out = job.read_tar(Command::new("bsdtar").args(["-cPvvf", "-", "--format=mtree", "@-"]), path)?;
    let mut entries: Vec<Entry> = out
        .stdout
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty() && !l.starts_with(b"#"))
        .filter_map(|line| {
            let mut words = line.split(|b| *b == b' ');
            let name = unescape(words.next()?);
            let words: Vec<_> = words.map(String::from_utf8_lossy).collect();
            let get = |key: &str| words.iter().find_map(|w| w.strip_prefix(key));
            let kind = match get("type=")? {
                "dir" => Kind::Dir,
                "link" => Kind::Symlink,
                "file" => Kind::File,
                _ => return None,
            };
            let mtime = get("time=").and_then(|t| t.split('.').next()?.parse().ok()).unwrap_or(0);
            let mode = get("mode=").and_then(|m| u32::from_str_radix(m, 8).ok()).unwrap_or(0);
            Some(Entry {
                item: Item {
                    path: clean(&name),
                    kind,
                    size: get("size=").and_then(|s| s.parse().ok()),
                    mtime: time(mtime),
                    executable: mode & 0o100 != 0,
                },
                encrypted: false,
                links: Arc::default(),
                rewritten: false,
                folders: Arc::default(),
                name,
            })
        })
        .collect();
    // Not in `entries`, such as device nodes: selecting the rest must not extract them.
    let known = [&b"type=dir"[..], b"type=link", b"type=file"];
    let lines = out.stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty() && !l.starts_with(b"#"));
    let others = lines.filter(|l| !l.split(|b| *b == b' ').any(|w| known.contains(&w)));
    let others: Vec<OsString> = others.map(|l| unescape(l.split(|b| *b == b' ').next().unwrap_or_default())).collect();
    let mut names = HashMap::new();
    // An absolute name, not the target of a symlink.
    if out.stderr.windows(4).any(|w| w.ends_with(b" /") && !w.starts_with(b"->")) {
        // bsdtar only finds these with their `/`, and lists them unambiguously with `-t`.
        let listed = job.read_tar(Command::new("bsdtar").args(["-tPf", "-"]), path)?.stdout;
        names.extend(
            listed.split(|b| *b == b'\n').map(|l| unescape(l.strip_suffix(b"/").unwrap_or(l))).map(|n| (clean(&n), n)),
        );
    }
    for e in &mut entries {
        if let Some(name) = names.remove(&e.item.path) {
            e.name = name;
        }
    }
    let others: Vec<OsString> = others.into_iter().map(|o| names.remove(&clean(&o)).unwrap_or(o)).collect();
    set_folders(&mut entries, &others);
    let index: HashMap<PathBuf, usize> = entries.iter().enumerate().map(|(i, e)| (e.item.path.clone(), i)).collect();
    let find = |name: &[u8]| index.get(&clean(&unescape(name))).copied();
    // mtree lists a file once, also when the archive has several versions of it. A link can be to any of them, which only
    // bsdtar can tell, so then the size is unknown and the link can't be extracted without its target.
    let listed = out.stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty() && !l.starts_with(b"#"));
    let listed = listed.filter(|l| !l.split(|b| *b == b' ').any(|w| w == b"type=dir")).count();
    let stored = || out.stderr.split(|b| *b == b'\n').filter(|l| l.starts_with(b"a ") && !l.starts_with(b"a d"));
    let (mut seen, mut unsure) = (HashSet::new(), HashSet::new());
    let repeated = stored().count() != listed;
    if repeated {
        unsure.extend(stored().filter_map(|l| stored_file(l, find)).filter(|i| !seen.insert(*i)));
    }
    // A hard link with its own copy of the contents is listed as a file. bsdtar writes them to the linked file again, so
    // that file must exist, but any version of it will do.
    let (mut links, mut all_found, mut rewritten) = (HashMap::new(), true, repeated);
    for line in stored().filter(|l| l.starts_with(b"a h") || l.starts_with(b"a -")) {
        let found = hard_link(line, find);
        if line[2] == b'-' {
            rewritten |= found.is_some();
            // Not a file with a name like `a link to b`.
            if let Some((link, target)) = found.filter(|(_, target)| last_name(line, find) == Some(*target)) {
                links.insert(entries[link].name.clone(), entries[target].name.clone());
            }
        } else if let Some((link, target)) = found {
            let Entry { name, item: Item { kind, size, .. }, .. } = entries[target].clone();
            if unsure.contains(&target) {
                unsure.insert(link);
                links.remove(&entries[link].name);
            } else {
                links.insert(entries[link].name.clone(), name);
            }
            (entries[link].item.kind, entries[link].item.size) = (kind, size.filter(|_| !unsure.contains(&link)));
        } else {
            all_found = false;
        }
    }
    let links = Arc::new(links);
    rewritten |= !all_found;
    entries.iter_mut().for_each(|e| (e.links, e.rewritten) = (links.clone(), rewritten));
    if !all_found {
        // Any of these may be a hard link with contents.
        entries.iter_mut().filter(|e| e.item.size == Some(0)).for_each(|e| e.item.size = None);
    }
    Ok(entries)
}

/// The link and its target in `a hrw-r--r--  0 user group  0 Dec  3 20:36 link link to target`. Any part can contain
/// spaces, so `find` decides what is a name.
fn hard_link(line: &[u8], find: impl Fn(&[u8]) -> Option<usize>) -> Option<(usize, usize)> {
    let to = b" link to ";
    (0..line.len())
        .filter(|i| line[*i..].starts_with(to))
        .find_map(|i| Some((last_name(&line[..i], &find)?, find(&line[i + to.len()..])?)))
}

fn last_name(line: &[u8], find: impl Fn(&[u8]) -> Option<usize>) -> Option<usize> {
    (0..line.len()).filter(|i| line[*i] == b' ').find_map(|i| find(&line[i + 1..]))
}

/// The file in any line like that of `hard_link`.
fn stored_file(line: &[u8], find: impl Fn(&[u8]) -> Option<usize>) -> Option<usize> {
    match line[2] {
        b'h' => hard_link(line, find).map(|(link, _)| link),
        b'l' => (0..line.len()).filter(|i| line[*i..].starts_with(b" -> ")).find_map(|i| last_name(&line[..i], &find)),
        _ => last_name(line, find),
    }
}

/// bsdtar writes special bytes as `\ooo`, and in `-vv` some like in C, such as `\n`.
fn unescape(s: &[u8]) -> OsString {
    let (mut out, mut i) = (Vec::new(), 0);
    while i < s.len() {
        let escape = |len| s.get(i + 1..i + len).filter(|_| s[i] == b'\\');
        let octal = escape(4).and_then(|o| u8::from_str_radix(std::str::from_utf8(o).ok()?, 8).ok());
        let letter = escape(2).and_then(|c| {
            let (_, byte) = b"abtnvfr\\".iter().zip(b"\x07\x08\t\n\x0b\x0c\r\\").find(|(l, _)| **l == c[0])?;
            Some(*byte)
        });
        out.push(octal.or(letter).unwrap_or(s[i]));
        i += if octal.is_some() {
            4
        } else if letter.is_some() {
            2
        } else {
            1
        };
    }
    OsString::from_vec(out)
}

/// Follows the names a tool prints, to let a drop target read files before the extraction ends.
struct Log {
    payload: Arc<Payload>,
    entries: HashMap<PathBuf, Item>,
    /// Hard links and the files they link to: these wait for the whole extraction.
    linked: HashSet<PathBuf>,
    /// Files with contents that are not complete yet.
    left: usize,
}

/// Whether a target reads the contents: it never does for an empty file.
fn has_contents(item: &Item) -> bool {
    item.kind == Kind::File && item.size != Some(0)
}

impl Log {
    /// bsdtar prints a name before extracting and ends the line after; `ended` is whether it did. Returns whether `name`
    /// is in the archive.
    fn extracted(&mut self, name: &[u8], ended: bool) -> bool {
        let Some(item) = self.entries.get(&clean(&unescape(name))) else { return false };
        if !ended {
            return true;
        }
        if !has_contents(item) {
            self.payload.complete(item);
            return true;
        }
        self.left = self.left.saturating_sub(1);
        // Damage may only show at the end of the archive. Without the last file, the target can't miss it.
        if self.left > 0 && !self.linked.contains(&item.path) {
            self.payload.complete(item);
        }
        true
    }
}

/// What bsdtar prints when it skips an entry with a damaged header. Version 3.8.9 still exits with 0 then.
const SKIPPED: &[u8] = b"bsdtar: Retrying...\n";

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

/// A running extraction or listing, shared between its worker thread and the UI.
#[derive(Default)]
pub struct Job {
    permille: AtomicU32,
    cancelled: AtomicBool,
    child: Mutex<Option<Child>>,
    /// Feeds `child` when a separate tool decompresses.
    decompressor: Mutex<Option<Child>>,
    started: Mutex<Option<Instant>>,
    result: Mutex<Option<Result<(), String>>>,
    missing: Mutex<Vec<PathBuf>>,
    cut_off: AtomicBool,
    /// Whether a failed extraction leaves its files.
    keep: bool,
    partial: AtomicBool,
    /// Whether the archive is read again after this, so that progress stops halfway.
    read_again: AtomicBool,
    /// The errors of 7zz, for `create_refused`.
    errors: Mutex<Vec<u8>>,
    /// The archive, when a tool reads it directly: its position is the progress.
    input: Mutex<Option<File>>,
    /// Gets the files as they are extracted.
    payload: Option<Arc<Payload>>,
    /// All entries, to find symlinks that 7zz left out when everything is extracted without a list.
    pub listed: Arc<Vec<Entry>>,
}

impl Job {
    /// Extracts to `payload.data`, where each file can be read once it is complete.
    pub fn serving(payload: Arc<Payload>) -> Self {
        Self { payload: Some(payload), ..Self::default() }
    }
    /// Leaves the files of an extraction that fails: see `partial`.
    pub fn keeping() -> Self {
        Self { keep: true, ..Self::default() }
    }
    pub fn fraction(&self) -> f64 {
        if let Some(file) = &mut *self.input.lock().unwrap() {
            let total = file.metadata().map_or(1, |m| m.len().max(1));
            return file.stream_position().map_or(0.0, |p| p as f64 / total as f64);
        }
        self.permille.load(Relaxed) as f64 / 1000.0
    }
    pub fn eta(&self) -> Option<Duration> {
        let elapsed = (*self.started.lock().unwrap())?.elapsed();
        estimate(elapsed, self.fraction())
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Relaxed)
    }
    pub fn result(&self) -> Option<Result<(), String>> {
        self.result.lock().unwrap().clone()
    }
    /// What a successful extraction left out, because 7zz can't select names with a line break reliably.
    pub fn missing(&self) -> Vec<PathBuf> {
        self.missing.lock().unwrap().clone()
    }
    /// Whether a successful extraction may lack files, as the tar archive has no end marker. Some tools never write one.
    pub fn cut_off(&self) -> bool {
        self.cut_off.load(Relaxed)
    }
    /// Whether a failed extraction left files in its directory, for the caller to keep or remove.
    pub fn partial(&self) -> bool {
        self.partial.load(Relaxed)
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Relaxed);
        for child in [&self.child, &self.decompressor] {
            if let Some(child) = &mut *child.lock().unwrap() {
                let _ = child.kill();
            }
        }
    }

    /// Like `Archive::open`, with progress for tar archives. For a later part of a split RAR, opens the first one.
    pub fn open(&self, path: &Path, password: &str) -> Result<Archive, String> {
        let mut path = fs::canonicalize(path).map_err(|e| e.to_string())?;
        let mut entries = if is_tar(&path) { list_tar(&path, self) } else { list_7z(&mut path, password) }?;
        entries.retain(|e| !e.item.path.as_os_str().is_empty());
        Ok(Archive { path, entries, password: RefCell::new(password.into()) })
    }

    /// Runs `cmd` with the contents of the tar archive at `path` as its input.
    fn read_tar(&self, cmd: &mut Command, path: &Path) -> Result<Output, String> {
        let parts = parts(path);
        // For the others, bsdtar itself is as fast or faster. But it fails on zeros after zstd data, which it adds
        // itself when its output is piped, such as to `split`.
        let kind = compression(path).filter(|k| match *k {
            "bzip2" => true,
            "xz" => xz_threads(path) > 1,
            "zstd" => parts.last().is_some_and(|p| ends_with_zero(p)),
            _ => false,
        });
        let input = if kind.is_some() || parts.len() > 1 {
            Stdio::piped()
        } else {
            let file = File::open(path).map_err(|e| e.to_string())?;
            // An extraction that lists the archive keeps its own progress.
            if self.started.lock().unwrap().is_none() {
                *self.input.lock().unwrap() = Some(file.try_clone().map_err(|e| e.to_string())?);
            }
            file.into()
        };
        let cmd = cmd.stdin(input).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("{:?}: {e}", cmd.get_program()))?;
        let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
        *self.child.lock().unwrap() = Some(child);
        if self.is_cancelled() {
            self.cancel();
        }
        let read = |mut pipe: Box<dyn Read + Send>| {
            std::thread::spawn(move || {
                let mut text = Vec::new();
                pipe.read_to_end(&mut text).map(|_| text)
            })
        };
        let (stdout, stderr) = (read(Box::new(stdout)), read(Box::new(stderr)));
        let fed = stdin.map_or(Ok(()), |stdin| match kind {
            Some(kind) => self.feed_decompressed(stdin, path, kind),
            None => self.feed(stdin, path),
        });
        // End when the tool exits: waiting for that with the lock held would block `cancel`.
        let (stdout, stderr) = (stdout.join().unwrap(), stderr.join().unwrap());
        let status = self.child.lock().unwrap().as_mut().unwrap().wait().map_err(|e| e.to_string())?;
        let (stdout, stderr) = (stdout.map_err(|e| e.to_string())?, stderr.map_err(|e| e.to_string())?);
        let out = Output { status, stdout, stderr };
        fed.map_err(|e| tar_error(path, e, false))?;
        if out.status.success() { Ok(out) } else { Err(tar_error(path, error_text(&out.stderr), true)) }
    }

    /// Extracts `entries` (everything when empty) into the new directory `dest`; refuses an existing one, so nothing is
    /// ever overwritten. Blocks until finished. On failure `dest` is removed, unless `partial` says otherwise.
    pub fn extract(&self, archive: &Path, entries: &[Entry], dest: &Path, password: &str) -> Result<(), String> {
        *self.started.lock().unwrap() = Some(Instant::now());
        let created = dest.parent().map_or(Ok(()), fs::create_dir_all).and_then(|()| fs::create_dir(dest));
        let result = created.map_err(|e| format!("{}: {e}", dest.display())).and_then(|()| {
            let mut result = self.run(archive, entries, dest, password).and_then(|()| self.check_end(archive));
            result = result.map_err(|e| tar_error(archive, e, false));
            if !is_tar(archive) {
                // Also after a failure, as the intact files can be kept.
                result = result.and(restore_links(dest).map_err(|e| e.to_string()));
            }
            let result = if self.is_cancelled() { Err("Cancelled".into()) } else { result };
            if let Err(e) = &result {
                if let Some(payload) = &self.payload {
                    payload.retract();
                }
                let keep = self.keep && !self.is_cancelled() && e != WRONG_PASSWORD && has_files(dest);
                self.partial.store(keep, Relaxed);
                if !keep {
                    let _ = remove_tree(dest);
                }
            } else if !is_tar(archive) {
                *self.missing.lock().unwrap() = missing(entries, dest, self.payload.is_some());
            }
            result
        });
        *self.result.lock().unwrap() = Some(result.clone());
        result
    }

    fn run(&self, archive: &Path, entries: &[Entry], dest: &Path, password: &str) -> Result<(), String> {
        let names: HashSet<&OsString> = entries.iter().map(|e| &e.name).collect();
        // A hard link can only be extracted when the file it links to exists, which can be a hard link too.
        let mut targets = HashSet::new();
        for e in entries {
            let mut name = &e.name;
            // Stops at names seen before, so also when links form a loop.
            while let Some(target) = e.links.get(name).filter(|t| targets.insert(*t)) {
                name = target;
            }
        }
        let all: Vec<&OsString> = entries.iter().map(|e| &e.name).collect();
        let below = entries.first().map(|e| e.folders.clone()).unwrap_or_default();
        let log = self.log(entries);
        if targets.is_subset(&names) {
            let result = self.run_tool(archive, (&all, &below), dest, password, None, log);
            result.or_else(|e| self.create_refused(archive, entries, dest, password).ok_or(e))?;
            if !is_tar(archive) {
                self.create_root_links(archive, entries, dest, password)?;
            }
            return if entries.is_empty() { Ok(()) } else { check_extracted(dest) };
        }
        if !is_tar(archive) {
            // 7zz only links to files in `dest`: extract them too, and remove them after. Not those that would replace a
            // selected file.
            let selected: HashSet<PathBuf> = names.iter().map(|n| written(n)).collect();
            let extra = targets.difference(&names).copied().filter(|t| !selected.contains(&written(t)));
            let extra: Vec<&OsString> = extra.collect();
            let extracted = self.run_tool(archive, (&[&all[..], &extra].concat(), &below), dest, password, None, log);
            let removed = remove_extra(&extra, &selected, dest).map_err(|e| e.to_string());
            return extracted.and(removed).and_then(|()| check_extracted(dest));
        }
        // Not all are selected: extract them to a directory of their own first, and link to them there.
        let taken = |dir: &String| entries.iter().any(|e| e.item.path.starts_with(dir));
        let dir = (0..).map(|n| format!(".links{n}")).find(|d| !taken(d)).unwrap();
        let path = dest.join(&dir);
        fs::create_dir(&path).map_err(|e| e.to_string())?;
        self.read_again.store(true, Relaxed);
        let extracted = self.run_tool(archive, (&Vec::from_iter(targets), &below), &path, password, None, None);
        self.read_again.store(false, Relaxed);
        // The other files can still be intact.
        if !self.keep {
            extracted.clone()?;
        }
        let linked = self.run_tool(archive, (&all, &below), dest, password, Some(&dir), log);
        let removed = remove_tree(&path).map_err(|e| e.to_string());
        extracted.and(linked).and(removed)
    }

    fn log(&self, entries: &[Entry]) -> Option<Log> {
        let payload = self.payload.clone()?;
        let left = entries.iter().filter(|e| has_contents(&e.item)).count();
        let paths: HashMap<PathBuf, Item> = entries.iter().map(|e| (e.item.path.clone(), e.item.clone())).collect();
        // 7zz drops `..` from names, so such a file can replace another one too.
        let up = |e: &Entry| e.item.path.components().any(|c| c == Component::ParentDir);
        let replaced = paths.len() < entries.len() || entries.iter().any(|e| e.rewritten || up(e));
        let linked = entries
            .first()
            .map_or_else(HashSet::new, |e| e.links.iter().flat_map(|(a, b)| [clean(a), clean(b)]).collect());
        (!replaced).then_some(Log { payload, entries: paths, linked, left })
    }

    /// Extracts `names` to `dest`; `below` is `Entry::folders`. Hard links get their files from the directory `links` in
    /// `dest`, if given.
    fn run_tool(
        &self,
        archive: &Path,
        (names, below): (&[&OsString], &HashMap<Vec<u8>, usize>),
        dest: &Path,
        password: &str,
        links: Option<&str>,
        log: Option<Log>,
    ) -> Result<(), String> {
        let tar = is_tar(archive);
        let (args, list_path) = selection(archive, names, below)?;
        let mut cmd = if tar {
            let mut c = Command::new("bsdtar");
            c.args(["-xf", "-", "--null", "-C"])
                .arg(dest)
                .arg("-T")
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null());
            if log.is_some() {
                c.arg("-v");
            }
            if let Some(links) = links {
                // `RS`: only change what hard links link to.
                c.arg("-s").arg(format!(",^,{links}/,RS"));
            }
            c
        } else {
            let mut c = Command::new("7zz");
            // Not `-o`: 7zz replaces `*` in it with the archive's name.
            c.current_dir(dest)
                .args([
                    "x",
                    "-y",
                    "-bsp1",
                    if log.is_some() { "-bb1" } else { "-bso0" },
                    // Still reads the list as UTF-8 here, but unlike `-scsUTF-8` accepts other bytes.
                    "-scsWIN",
                    "-sccUTF-8",
                ])
                .args(args)
                .arg("--")
                .arg(archive)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            c
        };
        let result = self.supervise(&mut cmd, archive, password, log);
        let _ = fs::remove_file(list_path);
        result
    }

    fn supervise(&self, cmd: &mut Command, archive: &Path, password: &str, mut log: Option<Log>) -> Result<(), String> {
        let tar = is_tar(archive);
        // A file, as its size tells at any time whether 7zz has reported an error.
        let memory = rustix::fs::memfd_create("errors", rustix::fs::MemfdFlags::CLOEXEC);
        let mut reported = File::from(memory.map_err(|e| e.to_string())?);
        let stderr = if tar { Stdio::piped() } else { reported.try_clone().map_err(|e| e.to_string())?.into() };
        let mut child = cmd.stderr(stderr).spawn().map_err(|e| format!("{:?}: {e}", cmd.get_program()))?;
        let (stdin, stdout, stderr) = (child.stdin.take().unwrap(), child.stdout.take(), child.stderr.take());
        *self.child.lock().unwrap() = Some(child);
        if self.is_cancelled() {
            self.cancel();
        }
        let mut tar_log = log.take_if(|_| tar);
        let errors = std::thread::spawn(move || {
            let mut text = Vec::new();
            let mut stderr = stderr.map(BufReader::new);
            let lines = std::iter::from_fn(|| {
                let mut line = Vec::new();
                stderr.as_mut()?.read_until(b'\n', &mut line).ok().filter(|n| *n > 0).map(|_| line)
            });
            for mut line in lines {
                let ended = line.pop_if(|b| *b == b'\n').is_some();
                let name = tar_log.as_mut().and_then(|log| Some((log, line.strip_prefix(b"x ")?)));
                let error = match name {
                    Some((log, name)) => {
                        if log.extracted(name, ended) {
                            continue;
                        }
                        name // `name: error`
                    }
                    None => &line,
                };
                text.extend_from_slice(error);
                text.push(b'\n');
                // Also stops bsdtar, which would print this for every 512 bytes until the next header.
                if text.ends_with(SKIPPED) {
                    break;
                }
            }
            text
        });
        let fed = if !tar {
            send_password(stdin, password);
            Ok(())
        } else {
            match compression(archive) {
                Some(kind) => self.feed_decompressed(stdin, archive, kind),
                None => self.feed(stdin, archive),
            }
        };
        if let Some(stdout) = stdout {
            self.watch(stdout, log.map(|log| (log, &reported)));
        }
        let mut errors = errors.join().unwrap_or_default();
        let status = self.child.lock().unwrap().as_mut().unwrap().wait().map_err(|e| e.to_string())?;
        fed?;
        if errors.ends_with(SKIPPED) {
            return Err(DAMAGED.into());
        }
        if status.success() {
            return Ok(());
        }
        // No code means it was killed before it could extract everything.
        if tar && status.code() == Some(1) && self.only_devices_failed(archive, &errors) {
            return Ok(());
        }
        let _ = reported.rewind().and_then(|()| reported.read_to_end(&mut errors));
        if !tar && status.code() == Some(2) {
            *self.errors.lock().unwrap() = errors.clone();
        }
        if !tar && let Some(dest) = cmd.get_current_dir() {
            let text = String::from_utf8_lossy(&errors);
            if is_right_password(archive, dest, &text) {
                return Err(error_text(text.replace(MAYBE_WRONG, " : ").as_bytes()));
            }
        }
        Err(error_text(&errors))
    }

    /// 7zz refuses symlinks that may lead out of `dest`, also many that don't. When nothing else went wrong, creates them
    /// now that all files are written. `None` if that fails for any.
    fn create_refused(&self, archive: &Path, entries: &[Entry], dest: &Path, password: &str) -> Option<()> {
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
    fn create_root_links(&self, archive: &Path, entries: &[Entry], dest: &Path, password: &str) -> Result<(), String> {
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
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
        let (stdin, stdout, stderr) = (child.stdin.take()?, child.stdout.take()?, child.stderr.take()?);
        *self.child.lock().unwrap() = Some(child);
        if self.is_cancelled() {
            self.cancel();
        }
        let mut output = Vec::new();
        let read = std::thread::scope(|s| {
            s.spawn(|| self.watch(stderr, None));
            send_password(stdin, password);
            // 7zz ends when it prints more, as the pipe is closed.
            stdout.take(total as u64 + 1).read_to_end(&mut output)
        });
        let status = self.child.lock().unwrap().as_mut().unwrap().wait().ok()?;
        (read.is_ok() && status.success()).then_some(output)
    }

    /// Whether bsdtar extracted everything but device nodes, which only root can create, and hard links to them.
    fn only_devices_failed(&self, archive: &Path, errors: &[u8]) -> bool {
        let find = |line: &[u8], text: &[u8]| line.windows(text.len()).position(|w| w == text);
        let mut failed = Vec::new();
        for line in errors.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            if line.starts_with(b"bsdtar: Error exit delayed") || line.starts_with(b"bsdtar: Removing leading ") {
                continue;
            }
            let link = b": Hard-link target '";
            if let Some(i) = find(line, b": Can't create '") {
                failed.push(clean(&unescape(&line[..i])));
            } else if let Some(target) = find(line, link).map(|i| &line[i + link.len()..])
                && let Some(end) = find(target, b"' does not exist")
            {
                failed.push(clean(&unescape(&target[..end])));
            } else {
                return false;
            }
        }
        if failed.is_empty() {
            return false;
        }
        // Other files can fail like this too, such as symlinks on FAT.
        let mut list = Command::new("bsdtar");
        let Ok(out) = self.read_tar(list.args(["-cPf", "-", "--format=mtree", "@-"]), archive) else {
            return false;
        };
        let (mut devices, mut others) = (HashSet::new(), false);
        for line in out.stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty() && !l.starts_with(b"#")) {
            let mut words = line.split(|b| *b == b' ');
            let name = words.next().unwrap_or_default();
            if words.any(|w| w == b"type=char" || w == b"type=block") {
                devices.insert(clean(&unescape(name)));
            } else {
                others = true;
            }
        }
        others && failed.iter().all(|f| devices.contains(f))
    }

    /// Finds files that bsdtar left out without an error: it stops at any block of zeros, or where the archive is cut off
    /// between two files. Only GNU tar tells. Compressed archives have checksums instead.
    fn check_end(&self, archive: &Path) -> Result<(), String> {
        if !is_tar(archive) || compression(archive).is_some() {
            return Ok(());
        }
        let mut cmd = Command::new("tar");
        cmd.args(["-t", "--warning=missing-zero-blocks", "-f", "-"]).env("LC_ALL", "C").env_remove("TAR_OPTIONS");
        // Fails for what only bsdtar can read, such as other compressions.
        let Ok(out) = self.read_tar(&mut cmd, archive) else { return Ok(()) };
        let size = total_size(&parts(archive))?;
        for line in String::from_utf8_lossy(&out.stderr).lines() {
            if let Some(block) = line.strip_prefix("tar: A lone zero block at ") {
                // Counted from 1, so this is where the block ends.
                if block.parse::<u64>().is_ok_and(|b| b * 512 < size) {
                    return Err(DAMAGED.into());
                }
                self.cut_off.store(true, Relaxed);
            } else if line.starts_with("tar: Terminating zero blocks missing at ") {
                self.cut_off.store(true, Relaxed);
            }
        }
        Ok(())
    }

    /// Like `feed`, but 7zz decompresses the archive of type `kind`, and checks it.
    fn feed_decompressed(&self, tar: ChildStdin, archive: &Path, kind: &str) -> Result<(), String> {
        let mut cmd = Command::new("7zz");
        cmd.args(["x", "-si", "-so", &format!("-t{kind}")]);
        match kind {
            "xz" => _ = cmd.arg(format!("-mmt={}", xz_threads(archive))),
            // With more threads, 7zz drops the end of the contents when there is padding after the compressed data.
            "bzip2" => _ = cmd.arg("-mmt=1"),
            _ => {}
        }
        let cmd = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("7zz: {e}"))?;
        let (stdin, mut stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let mut stderr = child.stderr.take().unwrap();
        *self.decompressor.lock().unwrap() = Some(child);
        if self.is_cancelled() {
            self.cancel();
        }
        // Returns how many zeros the contents end with.
        let copy = std::thread::spawn(move || {
            let (mut tar, mut buf, mut zeros) = (Some(tar), vec![0; 256 * 1024], 0);
            loop {
                let n = stdout.read(&mut buf)?;
                if n == 0 {
                    return Ok::<_, io::Error>(zeros);
                }
                let last = buf[..n].iter().rev().take_while(|b| **b == 0).count();
                zeros = if last == n { zeros + n } else { last };
                match tar.as_mut().map_or(Ok(()), |tar| tar.write_all(&buf[..n])) {
                    // bsdtar stopped reading. 7zz still has to reach the checksum.
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => tar = None,
                    written => written?,
                }
            }
        });
        let fed = self.feed(stdin, archive);
        let copied = copy.join().unwrap();
        // Ends when 7zz exits: waiting for that with the lock held would block `cancel`.
        let mut errors = Vec::new();
        let _ = stderr.read_to_end(&mut errors);
        let status = self.decompressor.lock().unwrap().as_mut().unwrap().wait().map_err(|e| e.to_string())?;
        fed?;
        let zeros = copied.map_err(|e| e.to_string())?;
        // 1 is a warning; no code means it was killed before it could check everything. Padding after the compressed data
        // is harmless, and 7zz reports a wrong checksum instead when there is one. But a second compressed stream with a
        // damaged start looks like padding too: then the end-of-archive marker, 1024 zeros, is missing.
        let padded = zeros >= 1024
            && String::from_utf8_lossy(&errors).contains("There are some data after the end of the payload data");
        if status.code().is_none_or(|c| c > 1) && !padded { Err(DAMAGED.into()) } else { Ok(()) }
    }

    /// Streams the archive to the tool: progress is the share of the archive consumed.
    fn feed(&self, mut stdin: impl Write, archive: &Path) -> Result<(), String> {
        let parts = parts(archive);
        let total = total_size(&parts)?.max(1);
        let start = self.permille.load(Relaxed) as u64;
        let share = if self.read_again.load(Relaxed) { 500 } else { 1000 } - start;
        let (mut buf, mut done) = (vec![0; 256 * 1024], 0);
        for part in parts {
            let mut file = File::open(part).map_err(|e| e.to_string())?;
            loop {
                let n = file.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                match stdin.write_all(&buf[..n]) {
                    Ok(()) => {}
                    // The tool stops reading at the end-of-archive marker, or failed and its exit status says why.
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(()),
                    Err(e) => return Err(e.to_string()),
                }
                done += n as u64;
                self.permille.store((start + done * share / total) as u32, Relaxed);
            }
        }
        Ok(())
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

/// Moves what was extracted into the temporary directory `tmp` next to it, and removes `tmp`. A single item moves as it
/// is, several in a directory called `name`. Both are looked for `depth` directories down. Returns the new path. On
/// failure, `tmp` stays with everything in it.
pub fn place(tmp: &Path, depth: usize, name: &OsStr) -> io::Result<PathBuf> {
    place_with(rename_new, tmp, depth, name)
}

/// `rename` must never replace anything. Some file systems, such as NFS, can't do that: there, a single file stays in a
/// directory called `name`, as does any item that can't be moved.
fn place_with(rename: Rename, tmp: &Path, depth: usize, name: &OsStr) -> io::Result<PathBuf> {
    let mut root = tmp.to_owned();
    for _ in 0..depth {
        match only_child(&root)? {
            Some(dir) if dir.symlink_metadata()?.is_dir() => root = dir,
            _ => break,
        }
    }
    let parent = tmp.parent().unwrap_or(Path::new("/"));
    let single = only_child(&root)?;
    let moved = single.and_then(|i| move_to_free(rename, &i, parent, i.file_name().unwrap_or(name)).ok());
    let placed = moved.map_or_else(|| move_to_free(rename, &root, parent, name), Ok)?;
    let _ = remove_tree(tmp);
    Ok(placed)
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

/// 7zz succeeds when no name matches. It lists names with a newline differently.
fn check_extracted(dest: &Path) -> Result<(), String> {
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
fn restore_links(dest: &Path) -> io::Result<()> {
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
fn remove_extra(names: &[&OsString], selected: &HashSet<PathBuf>, dest: &Path) -> io::Result<()> {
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

/// Whether there is anything but directories in `dir`.
fn has_files(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| e.file_type().is_ok_and(|t| !t.is_dir() || has_files(&e.path())))
    })
}

/// The `entries` that were not extracted to `dest`. 7zz lists a newline in a name as `_`, and only some
/// names with `\r` fit in its arguments, so only those can be missing.
fn missing(entries: &[Entry], dest: &Path, dragged: bool) -> Vec<PathBuf> {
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

fn estimate(elapsed: Duration, fraction: f64) -> Option<Duration> {
    (elapsed.as_secs() >= 1 && fraction > 0.0).then(|| elapsed.mul_f64((1.0 - fraction) / fraction))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eta() {
        assert_eq!(estimate(Duration::from_secs(10), 0.25), Some(Duration::from_secs(30)));
        assert_eq!(estimate(Duration::from_secs(10), 0.0), None);
    }

    #[test]
    fn threads_for_xz() {
        let path = std::env::temp_dir().join(format!("8zip-xz-{}", std::process::id()));
        let threads = |flags: u8, mib: u32| {
            let mut head = b"\xfd7zXZ\0\0\x04\0\0\0\0\x04".to_vec();
            head.extend([flags, 0x81, 0x01]);
            let mut size = mib << 20;
            while size > 0x7f {
                head.push(size as u8 | 0x80);
                size >>= 7;
            }
            head.push(size as u8);
            head.resize(40, 0xff);
            fs::write(&path, head).unwrap();
            xz_threads(&path)
        };
        assert_eq!([1, 24, 48, 192].map(|mib| threads(0xc0, mib)), [6, 6, 3, 1]);
        assert_eq!(threads(0, 24), 1, "no sizes");
        fs::write(&path, "short").unwrap();
        assert_eq!(xz_threads(&path), 1);
        fs::remove_file(path).unwrap();
    }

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
    fn symlinks_to_root() {
        let tmp = std::env::temp_dir().join(format!("8zip-root-links-{}", std::process::id()));
        fs::create_dir_all(tmp.join("src/dir")).unwrap();
        fs::write(tmp.join("src/a"), "a").unwrap();
        let links = [("root", "/"), ("dir/root", "/"), ("b", "a"), ("refused", "../a"), ("new\nline", "a")];
        for (name, target) in links {
            symlink(target, tmp.join("src").join(name)).unwrap();
        }
        let pack = "touch -hd 2001-01-01 root && touch -d 2001-01-01 dir && 7zz a -bso0 -snl ../t.7z . &&
            7zz a -bso0 -snl ../t.zip . && 7zz a -bso0 -snl -psecret ../secret.7z . &&
            bsdtar -cf ../t.cpio --format newc * && bsdtar -cf ../t.ova *";
        assert!(Command::new("sh").arg("-c").arg(pack).current_dir(tmp.join("src")).status().unwrap().success());
        for name in ["t.7z", "t.zip", "secret.7z", "t.cpio", "t.ova"] {
            let a = Archive::open(&tmp.join(name), "").unwrap();
            for (entries, out) in [(&a.entries[..], "listed"), (&[], "all")] {
                let dest = tmp.join(format!("{name}-{out}"));
                let job = Job { listed: Arc::new(a.entries.clone()), ..Job::default() };
                assert_eq!(job.extract(&a.path, entries, &dest, "secret"), Ok(()), "{name} {out}");
                for (link, target) in links {
                    assert_eq!(fs::read_link(dest.join(link)).unwrap().as_os_str(), target, "{name} {out} {link}");
                }
                for path in ["root", "dir"] {
                    let time = |dir: &Path| dir.join(path).symlink_metadata().unwrap().mtime();
                    assert_eq!(time(&dest), time(&tmp.join("src")), "{name} {out} {path}");
                }
            }
            // Nothing else is extracted.
            let dest = tmp.join(format!("{name}-one"));
            assert_eq!(Job::default().extract(&a.path, &a.below(&["root".into()]), &dest, "secret"), Ok(()), "{name}");
            assert_eq!(fs::read_link(dest.join("root")).unwrap().as_os_str(), "/", "{name}");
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
    fn pipes_are_not_selected() {
        let tmp = std::env::temp_dir().join(format!("8zip-pipes-{}", std::process::id()));
        fs::create_dir_all(tmp.join("src/d ")).unwrap();
        for name in ["src/d /a", "src/o"] {
            fs::write(tmp.join(name), "").unwrap();
        }
        assert!(Command::new("mkfifo").arg(tmp.join("src/d /p")).status().unwrap().success());
        let src = tmp.join("src");
        let inside = src.strip_prefix("/").unwrap();
        // With absolute names, and with a name that looks like one in bsdtar's list.
        for (archive, root, dir) in [("absolute.tar", &*src, inside), ("relative.tar", Path::new(""), Path::new(""))] {
            let mut pack = Command::new("bsdtar");
            pack.arg("-cPf").arg(tmp.join(archive)).args([root.join("d /a"), root.join("d /p"), root.join("o")]);
            assert!(pack.current_dir(&src).status().unwrap().success());
            let a = Archive::open(&tmp.join(archive), "").unwrap();
            let dest = tmp.join("out").join(archive);
            let entries = a.below(&[dir.join("d /a")]);
            assert_eq!(entries.len(), 1, "{archive}");
            Job::default().extract(&a.path, &entries, &dest, "").unwrap();
            let found = dest.join(dir).join("d ");
            assert!(found.join("a").exists() && !found.join("p").exists(), "{archive}");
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

    #[test]
    fn failure_leaves_nothing() {
        let tmp = std::env::temp_dir().join(format!("8zip-failure-{}", std::process::id()));
        fs::create_dir_all(tmp.join("ro")).unwrap();
        fs::write(tmp.join("ro/a"), "text").unwrap();
        fs::write(tmp.join("z"), vec![1; 1 << 20]).unwrap();
        fs::set_permissions(tmp.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        let mut pack = Command::new("bsdtar");
        assert!(pack.args(["-cf", "t.tar", "ro", "z"]).current_dir(&tmp).status().unwrap().success());
        let a = Archive::open(&tmp.join("t.tar"), "").unwrap();
        File::options().write(true).open(&a.path).unwrap().set_len(1 << 19).unwrap();
        assert!(Job::default().extract(&a.path, &a.entries, &tmp.join("out"), "").is_err());
        assert!(!tmp.join("out").exists());
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn keep_intact_files() {
        let tmp = std::env::temp_dir().join(format!("8zip-keep-{}", std::process::id()));
        fs::create_dir_all(tmp.join("d")).unwrap();
        for name in ["a", "b", "c"] {
            fs::write(tmp.join("d").join(name), name.repeat(5000)).unwrap();
        }
        fs::hard_link(tmp.join("d/a"), tmp.join("d/link")).unwrap();
        let run = |tool: &str, args: &[&str]| {
            assert!(Command::new(tool).args(args).current_dir(&tmp).output().unwrap().status.success());
        };
        run("7zz", &["a", "-mx0", "t.zip", "d/a", "d/b", "d/c"]);
        run("7zz", &["a", "-mx0", "-psecret", "e.zip", "d/a", "d/b", "d/c"]);
        run("7zz", &["a", "-mx0", "-ms=off", "-psecret", "e.7z", "d/a", "d/b", "d/c"]);
        run("7zz", &["a", "-mx0", "-mhe=on", "-psecret", "names.7z", "d/b"]);
        run("bsdtar", &["-cf", "t.tar", "d/a", "d/link", "d/b", "d/c"]);
        run("bsdtar", &["-czf", "t.tar.gz", "--options", "compression-level=0", "d/a", "d/link", "d/b", "d/c"]);
        let extract = |name: &str, selected: &[PathBuf], job: Job, password: &str| {
            let a = Archive::open(&tmp.join(name), password).unwrap();
            let mut contents = fs::read(&a.path).unwrap();
            if name.ends_with("tar") {
                contents.truncate(contents.windows(9).position(|w| w == b"bbbbbbbbb").unwrap() + 100);
            } else if name.starts_with('e') {
                let middle = contents.len() / 2;
                contents[middle] ^= 1;
            } else {
                let at = contents.windows(9).position(|w| w == b"bbbbbbbbb").unwrap();
                contents[at + 100] ^= 1;
            }
            let damaged = tmp.join(format!("damaged-{name}"));
            fs::write(&damaged, contents).unwrap();
            let dest = tmp.join("out");
            assert!(job.extract(&damaged, &a.below(selected), &dest, password).is_err(), "{name}");
            assert_eq!(job.partial(), dest.exists(), "{name}");
            let found = ["a", "link", "c"].map(|f| fs::read(dest.join("d").join(f)).is_ok_and(|t| t.len() == 5000));
            assert!(fs::read_dir(&dest).map_or(0, Iterator::count) <= 1, "{name}");
            let _ = remove_tree(&dest);
            found
        };
        assert_eq!(extract("t.zip", &[], Job::keeping(), ""), [true, false, true]);
        assert_eq!(extract("t.tar", &[], Job::keeping(), ""), [true, true, false]);
        assert_eq!(extract("t.tar.gz", &[], Job::keeping(), ""), [true; 3]);
        // The file it links to is extracted separately.
        assert_eq!(extract("t.tar.gz", &["d/link".into()], Job::keeping(), ""), [false, true, false]);
        assert_eq!(extract("t.zip", &[], Job::default(), ""), [false; 3]);
        for name in ["e.zip", "e.7z"] {
            assert_eq!(extract(name, &[], Job::keeping(), "wrong"), [false; 3]);
            assert_eq!(extract(name, &[], Job::keeping(), "secret"), [true, false, true], "{name}");
        }
        // Reading the names proves the password, even when no file is intact.
        let names = Archive::open(&tmp.join("names.7z"), "secret").unwrap();
        let mut contents = fs::read(&names.path).unwrap();
        contents[1000] ^= 1;
        fs::write(&names.path, contents).unwrap();
        let error = Job::default().extract(&names.path, &names.entries, &tmp.join("out"), "secret").unwrap_err();
        assert_eq!(error, "ERROR: CRC Failed : d/b");
        // What already exists isn't part of the extraction.
        let a = Archive::open(&tmp.join("t.zip"), "").unwrap();
        let job = Job::keeping();
        assert!(job.extract(&a.path, &a.entries, &tmp.join("d"), "").is_err());
        assert!(!job.partial() && tmp.join("d/a").exists());
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn damage_in_compressed_tar() {
        let tmp = std::env::temp_dir().join(format!("8zip-damage-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        // Doesn't compress, so that changed bytes still decompress.
        let mut random = vec![0; 3_700_000];
        File::open("/dev/urandom").unwrap().read_exact(&mut random).unwrap();
        fs::write(tmp.join("a"), &random).unwrap();
        let tar =
            |args: &[&str]| assert!(Command::new("bsdtar").args(args).current_dir(&tmp).status().unwrap().success());
        // With padding after the end-of-archive marker, so that bsdtar stops reading before the checksum.
        tar(&["-cb", "1000", "-f", "t.tar", "a"]);
        for (kind, flag) in [("gz", "-z"), ("bz2", "-j"), ("xz", "-J"), ("zst", "--zstd")] {
            let path = tmp.join(format!("t.tar.{kind}"));
            tar(&["-c", flag, "--format", "raw", "-f", &format!("t.tar.{kind}"), "t.tar"]);
            let job = Job::default();
            let a = job.open(&path, "").unwrap();
            assert!(job.fraction() > 0.9, "{kind}");
            let extract = |to: &str| Job::default().extract(&path, &a.entries, &tmp.join(to), "");
            let unlisted = Archive::unlisted(&path).unwrap();
            let all = format!("{kind}-all");
            assert_eq!(Job::default().extract(&unlisted.path, &unlisted.entries, &tmp.join(&all), ""), Ok(()));
            assert!(fs::read(tmp.join(all).join("a")).unwrap() == random, "{kind}");
            let good = fs::read(&path).unwrap();
            for padding in [0, 1000] {
                fs::write(&path, [&good[..], &vec![0; padding]].concat()).unwrap();
                let out = format!("{kind}-{padding}");
                assert_eq!(extract(&out), Ok(()), "{out}");
                assert!(fs::read(tmp.join(&out).join("a")).unwrap() == random, "{out}");
            }
            // Two compressed streams, where the second starts after the file. With a damaged start it looks like padding.
            let contents = fs::read(tmp.join("t.tar")).unwrap();
            let (one, two) = contents.split_at(512 + random.len().next_multiple_of(512));
            let [one, mut two] = [one, two].map(|part| {
                fs::write(tmp.join("part"), part).unwrap();
                tar(&["-c", flag, "--format", "raw", "-f", "part.out", "part"]);
                fs::read(tmp.join("part.out")).unwrap()
            });
            fs::write(&path, [&one[..], &two].concat()).unwrap();
            assert_eq!(extract(&format!("{kind}-streams")), Ok(()), "{kind}");
            two[0] ^= 1;
            fs::write(&path, [&one[..], &two].concat()).unwrap();
            assert!(extract(&format!("{kind}-lost")).is_err(), "{kind}");
            let mut bad = good;
            bad[150_000] ^= 1;
            fs::write(&path, bad).unwrap();
            let out = format!("{kind}-bad");
            assert!(extract(&out).is_err(), "{kind}");
            assert!(!tmp.join(out).exists(), "{kind}");
        }
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn damaged_header() {
        let tmp = std::env::temp_dir().join(format!("8zip-header-{}", std::process::id()));
        fs::create_dir_all(tmp.join("d")).unwrap();
        for name in ["one", "two", "three"] {
            fs::write(tmp.join("d").join(name), name).unwrap();
        }
        let tar = |args: &[&str]| {
            let status = Command::new("bsdtar").args(args).current_dir(&tmp).status();
            assert!(status.unwrap().success());
        };
        tar(&["-c", "--format", "ustar", "-f", "t.tar", "d/one", "d/two", "d/three"]);
        let entries = Archive::open(&tmp.join("t.tar"), "").unwrap().entries;
        let mut contents = fs::read(tmp.join("t.tar")).unwrap();
        // The header of the second file.
        contents[1024] ^= 1;
        fs::write(tmp.join("t.tar"), contents).unwrap();
        tar(&["-cz", "--format", "raw", "-f", "t.tar.gz", "t.tar"]);
        for name in ["t.tar", "t.tar.gz"] {
            for (entries, serve) in [(&entries[..], false), (&entries, true), (&[], false)] {
                let dest = tmp.join("out");
                let job = if serve { Job::serving(Payload::new(dest.clone())) } else { Job::default() };
                let result = job.extract(&tmp.join(name), entries, &dest, "");
                assert_eq!(result, Err("The archive is damaged".into()), "{name}, {} entries", entries.len());
                assert!(!dest.exists());
            }
        }
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn end_of_tar() {
        let tmp = std::env::temp_dir().join(format!("8zip-end-{}", std::process::id()));
        fs::create_dir_all(tmp.join("d")).unwrap();
        for (name, size) in [("one", 3000), ("empty", 0), ("two", 3000), ("three", 3000)] {
            fs::write(tmp.join("d").join(name), vec![b'a'; size]).unwrap();
        }
        let mut pack = Command::new("bsdtar");
        pack.args(["--format", "ustar", "-cf", "t.tar", "d/one", "d/empty", "d/two", "d/three"]).current_dir(&tmp);
        assert!(pack.status().unwrap().success());
        let good = fs::read(tmp.join("t.tar")).unwrap();
        // The headers of `empty`, `two` and `three`.
        let [empty, two, three] = [3584, 4096, 7680];
        let without = |at: usize| [&good[..at], &[0; 512], &good[at + 512..]].concat();
        let damaged = Err("The archive is damaged".to_string());
        for (name, contents, result, cut_off) in [
            ("good", good.clone(), Ok(()), false),
            ("more data after the end", [&good[..], &[b'a'; 2000]].concat(), Ok(()), false),
            ("no header of an empty file", without(empty), damaged.clone(), false),
            ("no header", without(two), damaged, false),
            ("cut off", good[..three].to_vec(), Ok(()), true),
            ("cut off in the end marker", [&good[..three], &[0; 512]].concat(), Ok(()), true),
        ] {
            let path = tmp.join("t.tar");
            fs::write(&path, contents).unwrap();
            let listed = Archive::open(&path, "").unwrap().entries;
            for entries in [&listed[..], &[]] {
                let (job, dest) = (Job::default(), tmp.join("out"));
                assert_eq!(job.extract(&path, entries, &dest, ""), result, "{name}");
                assert_eq!((job.cut_off(), dest.exists()), (cut_off, result.is_ok()), "{name}");
                let _ = remove_tree(&dest);
            }
        }
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn files_are_readable_before_the_extraction_ends() {
        let tmp = std::env::temp_dir().join(format!("8zip-early-{}", std::process::id()));
        let src = tmp.join("src/top");
        fs::create_dir_all(&src).unwrap();
        let names = ["a 50%.txt", "b é.txt", "c.txt", "d.txt"];
        names.iter().for_each(|n| fs::write(src.join(n), format!("contents of {n}").repeat(99)).unwrap());
        let sh = |cmd: &str| {
            let status = Command::new("sh").arg("-c").arg(cmd).current_dir(tmp.join("src")).status().unwrap();
            assert!(status.success());
        };
        // Stored, so that damage changes one file only.
        sh("7zz a -bso0 -bsp0 -mx0 ../t.7z top && 7zz a -bso0 -bsp0 -mx0 ../t.zip top");
        sh("7zz a -bso0 -bsp0 -mx0 -psecret ../t-encrypted.zip top && bsdtar -cf ../t.tar top/[ab]* top/[cd]*");
        sh("bsdtar -cf ../t-repeated.tar top top/a*");
        let extract = |archive: &Archive, password: &str| {
            let payload = Payload::new(tmp.join("data"));
            payload.set(crate::lazyfs::Phase::Extracting);
            fs::create_dir(&payload.data).unwrap();
            // Not `extract`: on failure it takes back what was readable.
            let result = Job::serving(payload.clone()).run(&archive.path, &archive.entries, &payload.data, password);
            let readable = names.map(|n| payload.readable(&Path::new("top").join(n)));
            remove_tree(&payload.data).unwrap();
            (result.is_ok(), readable)
        };
        for name in ["t.7z", "t.zip", "t.tar"] {
            let archive = Archive::open(&tmp.join(name), "").unwrap();
            // The payload is not ready yet: the last file waits for that.
            assert_eq!(extract(&archive, ""), (true, [true, true, true, false]), "{name}");
        }
        let repeated = Archive::open(&tmp.join("t-repeated.tar"), "").unwrap();
        assert_eq!(extract(&repeated, ""), (true, [false; 4]), "a later version may replace any of them");
        // 7zz drops the `..`, so that this could replace another file.
        sh("bsdtar --format zip -cf ../t-up.zip -s ',^top/c,top/x/../c,' top");
        let up = Archive::open(&tmp.join("t-up.zip"), "").unwrap();
        assert_eq!(extract(&up, ""), (true, [false; 4]), "{:?}", up.entries);
        sh("touch empty && bsdtar -cf ../t-empty.tar top/[ab]* top/[cd]* empty");
        let empty = Archive::open(&tmp.join("t-empty.tar"), "").unwrap();
        assert_eq!(extract(&empty, ""), (true, [true, true, true, false]), "nobody reads an empty file");

        // A hard link with its own copy of the contents: bsdtar writes them to the file it links to, again.
        let mut tar = fs::read(tmp.join("t.tar")).unwrap();
        let at = tar.windows(10).position(|w| w == b"top/c.txt\0").unwrap();
        let header = &mut tar[at..at + 512];
        header[156] = b'1';
        header[157..157 + 13].copy_from_slice(b"top/a 50%.txt");
        header[148..156].fill(b' ');
        let sum: u32 = header.iter().map(|b| *b as u32).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        fs::write(tmp.join("t-linked.tar"), tar).unwrap();
        let linked = Archive::open(&tmp.join("t-linked.tar"), "").unwrap();
        assert_eq!(extract(&linked, ""), (true, [false; 4]), "{:?}", linked.entries);
        // Alone, also when the archive has two versions of the file it links to.
        for dest in ["alone", "alone repeated"].map(|d| tmp.join(d)) {
            let linked = Archive::open(&linked.path, "").unwrap();
            Job::default().extract(&linked.path, &linked.below(&["top/c.txt".into()]), &dest, "").unwrap();
            assert_eq!(fs::read_to_string(dest.join("top/c.txt")).unwrap(), "contents of c.txt".repeat(99));
            assert_eq!(fs::read_dir(&dest).unwrap().count(), 1, "only the selection is left");
            sh("bsdtar -rf ../t-linked.tar top/a*");
        }
        sh("ln top/a* hard && bsdtar -cf ../t-hard.tar top/[ab]* top/[cd]* hard");
        let hard = Archive::open(&tmp.join("t-hard.tar"), "").unwrap();
        assert_eq!(extract(&hard, ""), (true, [false, true, true, true]), "linked files wait");

        // bsdtar was stopped while it extracted the second file.
        let archive = Archive::open(&tmp.join("t.tar"), "").unwrap();
        let payload = Payload::new(tmp.join("src"));
        payload.set(crate::lazyfs::Phase::Extracting);
        let job = Job::serving(payload.clone());
        let mut stopped = Command::new("sh");
        stopped.args(["-c", "cat > /dev/null; printf 'x top/a 50%%.txt\\nx top/c.txt' >&2; exit 1"]);
        stopped.stdin(Stdio::piped()).stdout(Stdio::null());
        assert!(job.supervise(&mut stopped, &archive.path, "", job.log(&archive.entries)).is_err());
        assert_eq!(names.map(|n| payload.readable(&Path::new("top").join(n))), [true, false, false, false]);

        let encrypted = Archive::open(&tmp.join("t-encrypted.zip"), "").unwrap();
        assert_eq!(extract(&encrypted, "wrong"), (false, [false; 4]));
        for name in ["t.7z", "t.zip"] {
            let mut damaged = fs::read(tmp.join(name)).unwrap();
            let at = damaged.windows(17).position(|w| w == b"contents of c.txt").unwrap();
            damaged[at] ^= 1;
            fs::write(tmp.join(name), damaged).unwrap();
            let archive = Archive::open(&tmp.join(name), "").unwrap();
            let (ok, readable) = extract(&archive, "");
            assert!(!ok && !readable[2] && !readable[3], "{name}");
        }
        remove_tree(&tmp).unwrap();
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

    #[test]
    fn hard_links() {
        let tmp = std::env::temp_dir().join(format!("8zip-links-{}", std::process::id()));
        let src = tmp.join("src");
        fs::create_dir_all(src.join("a dir")).unwrap();
        fs::create_dir_all(src.join("z")).unwrap();
        fs::write(src.join("a dir/[x] é"), "hello").unwrap();
        fs::write(src.join("a dir/empty"), "").unwrap();
        let links =
            ["z/b", "z/x b", r"z/back\134slash", r"z/back\nslash", "z/one link to é", "z/\x07\x08\t\n\x0b\x0c\r\x1b"];
        for link in links {
            fs::hard_link(src.join("a dir/[x] é"), src.join(link)).unwrap();
        }
        let mut tar = Command::new("bsdtar");
        tar.args(["-czf", "../t.tar.gz", "--uname", "my user", "a dir", "z"]).current_dir(&src);
        assert!(tar.status().unwrap().success());
        let a = Archive::open(&tmp.join("t.tar.gz"), "").unwrap();
        for e in a.entries.iter().filter(|e| e.item.kind == Kind::File) {
            assert_eq!(e.item.size, Some(if e.item.path.ends_with("empty") { 0 } else { 5 }), "{e:?}");
        }
        for (n, link) in links.iter().enumerate() {
            let dest = tmp.join(n.to_string());
            Job::default().extract(&a.path, &a.below(&[link.into()]), &dest, "").unwrap();
            assert_eq!(fs::read_to_string(dest.join(link)).unwrap(), "hello");
            assert_eq!(fs::read_dir(&dest).unwrap().count(), 1, "only the selection is left");
        }
        let dest = tmp.join("all");
        Job::default().extract(&a.path, &a.entries, &dest, "").unwrap();
        assert_eq!(fs::read_to_string(dest.join("a dir/[x] é")).unwrap(), "hello");

        // Links to a selected and to an unselected file, and a file called like the directory for the latter.
        fs::write(src.join(".links0"), "mine").unwrap();
        fs::write(src.join("z/own"), "own").unwrap();
        fs::hard_link(src.join("z/own"), src.join("z/own 2")).unwrap();
        let mut tar = Command::new("bsdtar");
        tar.args(["-cJf", "../mixed.tar.xz", "--options", "xz:threads=2", "./a dir", "./z", "./.links0"]);
        assert!(tar.current_dir(&src).status().unwrap().success());
        let a = Archive::open(&tmp.join("mixed.tar.xz"), "").unwrap();
        let (dest, job) = (tmp.join("mixed"), Job::default());
        job.extract(&a.path, &a.below(&["z".into(), ".links0".into()]), &dest, "").unwrap();
        for (file, text) in [("z/b", "hello"), ("z/own", "own"), ("z/own 2", "own"), (".links0", "mine")] {
            assert_eq!(fs::read_to_string(dest.join(file)).unwrap(), text, "{file}");
        }
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 2, "only the selection is left");
        assert!(job.fraction() > 0.9);

        // `new` replaces the file that `old` links to.
        fs::write(src.join("new"), "version 1").unwrap();
        fs::hard_link(src.join("new"), src.join("old")).unwrap();
        let sh = "bsdtar -cf ../twice.tar new old && rm new && echo 2 > new && bsdtar -rf ../twice.tar new";
        assert!(Command::new("sh").args(["-c", sh]).current_dir(&src).status().unwrap().success());
        let a = Archive::open(&tmp.join("twice.tar"), "").unwrap();
        assert_eq!(a.below(&["old".into()])[0].item.size, None);
        let dest = tmp.join("twice");
        Job::default().extract(&a.path, &a.entries, &dest, "").unwrap();
        assert_eq!(fs::read_to_string(dest.join("old")).unwrap(), "version 1");
        let alone = Job::default().extract(&a.path, &a.below(&["old".into()]), &tmp.join("alone"), "");
        assert!(alone.is_err(), "must not get the new version");

        // Other files stored twice don't matter, unless a link leads to them. `was link` was a link to `one` first.
        let sh = "echo one > one && ln one 'to one' && ln one 'was link' && echo log > log && ln -s log sym \
            && bsdtar -cf ../log.tar one 'to one' 'was link' log sym && rm 'was link' && echo longer > 'was link' \
            && bsdtar -rf ../log.tar log sym 'was link'";
        assert!(Command::new("sh").args(["-c", sh]).current_dir(&src).status().unwrap().success());
        let a = Archive::open(&tmp.join("log.tar"), "").unwrap();
        for (name, size, text) in [("to one", Some(4), "one\n"), ("was link", None, "longer\n")] {
            let (dest, entries) = (tmp.join(format!("log {name}")), a.below(&[name.into()]));
            assert_eq!(entries[0].item.size, size, "{name}");
            Job::default().extract(&a.path, &entries, &dest, "").unwrap();
            assert_eq!(fs::read_to_string(dest.join(name)).unwrap(), text);
        }

        // A file with a name like a line about a hard link.
        let sh = "echo z > z1 && ln z1 hl && echo y > y && echo odd > 'hl link to y' \
            && bsdtar -cf ../named.tar z1 hl y 'hl link to y'";
        assert!(Command::new("sh").args(["-c", sh]).current_dir(&src).status().unwrap().success());
        let a = Archive::open(&tmp.join("named.tar"), "").unwrap();
        let dest = tmp.join("named");
        Job::default().extract(&a.path, &a.below(&["hl".into()]), &dest, "").unwrap();
        assert_eq!(fs::read_to_string(dest.join("hl")).unwrap(), "z\n");

        // `c` links to `b`, which links to `a`.
        fs::write(src.join("a"), "chain").unwrap();
        fs::hard_link(src.join("a"), src.join("b")).unwrap();
        fs::hard_link(src.join("a"), src.join("c")).unwrap();
        let sh = "bsdtar -cf ab.tar a b && bsdtar -cf bc.tar b c && bsdtar -cf c.tar --exclude b @bc.tar \
            && bsdtar -cf ../chain.tar @ab.tar @c.tar && bsdtar -tvf ../chain.tar | grep -q 'c link to b'";
        assert!(Command::new("sh").args(["-c", sh]).current_dir(&src).status().unwrap().success());
        let a = Archive::open(&tmp.join("chain.tar"), "").unwrap();
        assert!(a.entries.iter().all(|e| e.item.size == Some(5)));
        let dest = tmp.join("chain");
        Job::default().extract(&a.path, &a.below(&["c".into()]), &dest, "").unwrap();
        assert_eq!(fs::read_to_string(dest.join("c")).unwrap(), "chain");
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 1, "only the selection is left");
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn cancel_listing() {
        let tmp = std::env::temp_dir().join(format!("8zip-cancel-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("file"), "text").unwrap();
        // 7zz decompresses the second.
        for (name, option) in [("t.tar", "-cf"), ("t.tar.bz2", "-cjf")] {
            let mut pack = Command::new("bsdtar");
            assert!(pack.args([option, name, "file"]).current_dir(&tmp).status().unwrap().success());
            let (job, path, started) = (Job::default(), tmp.join(name), Instant::now());
            std::thread::scope(|s| {
                let listing = s.spawn(|| job.read_tar(Command::new("sleep").arg("60"), &path));
                while job.child.lock().unwrap().is_none() && !listing.is_finished() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                job.cancel();
                assert!(listing.join().unwrap().is_err(), "{name}");
            });
            assert!(started.elapsed().as_secs() < 30, "{name}");
        }
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn device_nodes() {
        let tmp = std::env::temp_dir().join(format!("8zip-devices-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("file"), "text").unwrap();
        let pack = |name: &str, spec: &str| {
            fs::write(tmp.join("spec"), format!("#mtree\n{spec}")).unwrap();
            let mut pack = Command::new("bsdtar");
            assert!(pack.args(["-cPf", name, "@spec"]).current_dir(&tmp).status().unwrap().success());
            tmp.join(name)
        };
        let device = "type=char mode=0666 device=native,1,3\n";
        let file = "type=file mode=0644 contents=file\n";
        let path = pack(
            "t.tar",
            &format!(
                "./top type=dir mode=0755\n./top/a\\040\\303\\251\\012b {device}./top/null {device}./top/z {file}"
            ),
        );
        let a = Archive::open(&path, "").unwrap();
        for (dest, entries) in [("all", Vec::new()), ("top", a.below(&["top".into()]))] {
            let dest = tmp.join(dest);
            Job::default().extract(&path, &entries, &dest, "").unwrap();
            assert_eq!(fs::read_to_string(dest.join("top/z")).unwrap(), "text");
            assert!(!dest.join("top/null").exists());
        }
        let payload = Payload::new(tmp.join("drag"));
        Job::serving(payload.clone()).extract(&path, &a.entries, &payload.data, "").unwrap();
        assert_eq!(fs::read_to_string(payload.data.join("top/z")).unwrap(), "text");
        // A hard link to a device, which bsdtar can't pack.
        let header = |name: &str, kind: u8, target: &str, size: &str| {
            let mut h = [0; 512];
            let fields = [(0, name), (100, "0000644"), (124, size), (148, "        "), (157, target)];
            for (at, text) in fields.into_iter().chain([(257, "ustar\x0000"), (329, "0000001")]) {
                h[at..at + text.len()].copy_from_slice(text.as_bytes());
            }
            h[156] = kind;
            let sum = h.iter().map(|b| *b as u32).sum::<u32>();
            h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            h
        };
        let linked = tmp.join("linked.tar");
        let headers = [header("top/dev", b'3', "", "0"), header("top/link", b'1', "top/dev", "0")].concat();
        fs::write(&linked, [headers, fs::read(&path).unwrap()].concat()).unwrap();
        let dest = tmp.join("linked");
        Job::default().extract(&linked, &[], &dest, "").unwrap();
        assert_eq!(fs::read_to_string(dest.join("top/z")).unwrap(), "text");
        assert!(!dest.join("top/link").exists());
        // bsdtar is killed after it failed to create a device. The file is sparse, and too large to be extracted before.
        let killed = tmp.join("killed.tar");
        let large = header("large", b'0', "", "40000000000"); // 4 GiB
        fs::write(&killed, [header("dev", b'3', "", "0"), large].concat()).unwrap();
        File::options().write(true).open(&killed).unwrap().set_len((4 << 30) + 2048).unwrap();
        let (job, dest) = (Job::default(), tmp.join("killed"));
        std::thread::scope(|s| {
            let extraction = s.spawn(|| job.extract(&killed, &[], &dest, ""));
            while !dest.join("large").exists() && !extraction.is_finished() {
                std::thread::sleep(Duration::from_millis(1));
            }
            job.child.lock().unwrap().as_mut().unwrap().kill().unwrap();
            assert!(extraction.join().unwrap().is_err());
        });
        assert!(!dest.exists());
        // Nothing else to extract.
        let path = pack("only.tar", &format!("./null {device}"));
        assert!(Job::default().extract(&path, &[], &tmp.join("only"), "").is_err());
        assert!(!tmp.join("only").exists());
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
    fn split_tar() {
        let tmp = std::env::temp_dir().join(format!("8zip-split-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let names = ["one", "two", "sparse"];
        for name in &names[..2] {
            fs::write(tmp.join(name), name.repeat(1000)).unwrap();
        }
        let mut sparse = File::create(tmp.join("sparse")).unwrap();
        sparse.set_len(5 << 20).unwrap();
        sparse.seek(io::SeekFrom::Start(3 << 20)).unwrap();
        sparse.write_all(b"data").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", tmp.join("link")).unwrap();
        let mut pack = Command::new("tar");
        pack.args(["--format=posix", "-Scf", "t.tar", "one", "two", "link", "sparse"]).current_dir(&tmp);
        assert!(pack.status().unwrap().success());
        let tar = fs::read(tmp.join("t.tar")).unwrap();
        let same = |dir: &Path, name: &str| fs::read(dir.join(name)).unwrap() == fs::read(tmp.join(name)).unwrap();
        // With the extended header of each file, `one` takes 4608 bytes: parts end within `two`, and before it.
        for (size, between) in [(6656, false), (4608, true)] {
            let dir = tmp.join(size.to_string());
            fs::create_dir(&dir).unwrap();
            for (i, part) in tar.chunks(size).enumerate() {
                fs::write(dir.join(format!("t.tar.{:03}", i + 1)), part).unwrap();
            }
            let a = Archive::open(&dir.join("t.tar.001"), "").unwrap();
            assert_eq!(a.entries.len(), 4, "{size}");
            for (entries, out) in [(&a.entries[..], "listed"), (&[], "all")] {
                let (job, out) = (Job::default(), dir.join(out));
                job.extract(&a.path, entries, &out, "").unwrap();
                assert!(!job.cut_off() && names.iter().all(|name| same(&out, name)), "{size}");
                assert_eq!(fs::read_link(out.join("link")).unwrap(), Path::new("/etc/hostname"), "{size}");
            }
            fs::remove_file(dir.join("t.tar.002")).unwrap();
            let (job, out) = (Job::keeping(), dir.join("cut"));
            let result = job.extract(&a.path, &[], &out, "");
            assert_eq!((result.is_ok(), job.cut_off(), job.partial()), (between, between, !between), "{size}");
            assert!(same(&out, "one"), "{size}");
        }
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn split_compressed_tar() {
        let tmp = std::env::temp_dir().join(format!("8zip-split-compressed-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        // Doesn't compress, so there are several parts.
        let mut random = vec![0; 50_000];
        File::open("/dev/urandom").unwrap().read_exact(&mut random).unwrap();
        for name in ["one", "two"] {
            fs::write(tmp.join(name), &random).unwrap();
        }
        for (ext, filter) in [
            ("tar", "--format=ustar"),
            ("tar.gz", "--gzip"),
            ("tgz", "--gzip"),
            ("tar.xz", "--xz"),
            ("tar.zst", "--zstd"),
            ("tar.bz2", "--bzip2"),
        ] {
            // Piped, so bsdtar adds zeros after the compressed data.
            let pack =
                Command::new("bsdtar").args(["-cf", "-", filter, "one", "two"]).current_dir(&tmp).output().unwrap();
            assert!(pack.status.success());
            let dir = tmp.join(ext);
            fs::create_dir(&dir).unwrap();
            for (i, part) in pack.stdout.chunks(20_000).enumerate() {
                fs::write(dir.join(format!("t.{ext}.{:03}", i + 1)), part).unwrap();
            }
            let whole = dir.join(format!("t.{ext}"));
            fs::write(&whole, &pack.stdout).unwrap();
            assert_eq!(Archive::open(&whole, "").unwrap().entries.len(), 2, "{ext}");
            let a = Archive::open(&dir.join(format!("t.{ext}.001")), "").unwrap();
            let paths: Vec<_> = a.entries.iter().map(|e| e.item.path.as_path()).collect();
            assert_eq!(paths, [Path::new("one"), Path::new("two")], "{ext}");
            for (entries, out) in [(&a.entries[..], "listed"), (&[], "all")] {
                let (job, out) = (Job::default(), dir.join(out));
                job.extract(&a.path, entries, &out, "").unwrap();
                assert!(
                    !job.cut_off() && ["one", "two"].iter().all(|n| fs::read(out.join(n)).unwrap() == random),
                    "{ext}"
                );
            }
            fs::remove_file(dir.join(format!("t.{ext}.003"))).unwrap();
            let missing = Err(DAMAGED_SPLIT.to_string());
            assert_eq!(Archive::open(&a.path, "").map(|_| ()), missing, "{ext}");
            assert_eq!(Job::default().extract(&a.path, &[], &dir.join("cut"), ""), missing, "{ext}");
        }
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
