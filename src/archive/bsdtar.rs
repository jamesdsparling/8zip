//! Tar archives, with `bsdtar`.
use super::{
    Details, Entry, Job, clean, error_text, is_tar,
    job::{Log, wait},
    set_folders, share, time,
};
use crate::lazyfs::{Item, Kind};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::{self, File},
    io::{self, BufRead, BufReader, ErrorKind, Read, Seek, Write},
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
    process::{ChildStdin, Command, Output, Stdio},
    sync::{Arc, atomic::Ordering::Relaxed},
};

const DAMAGED: &str = "The archive is damaged";

const DAMAGED_SPLIT: &str =
    "The archive is damaged or a part is missing. All parts of a split archive must be in the same folder";

/// What bsdtar prints when it skips an entry with a damaged header. Version 3.8.9 still exits with 0 then.
const SKIPPED: &[u8] = b"bsdtar: Retrying...\n";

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
pub(super) fn tar_error(path: &Path, error: String, listing: bool) -> String {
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

/// The first bytes of the file at `path`, as many as `compression` and `xz_threads` need.
fn head(path: &Path) -> Vec<u8> {
    let mut head = Vec::new();
    let _ = File::open(path).and_then(|f| f.take(32).read_to_end(&mut head));
    head
}

/// The type of a compressed tar archive that 7zz has to decompress, as bsdtar doesn't check the gzip checksum, and can
/// miss the last one of the others: it stops reading at the end-of-archive marker.
pub(super) fn compression(path: &Path) -> Option<&'static str> {
    match *head(path).first_chunk::<4>()? {
        [0x1f, 0x8b, ..] => Some("gzip"),
        [b'B', b'Z', b'h', _] => Some("bzip2"),
        [0xfd, b'7', b'z', b'X'] => Some("xz"),
        // The second is a skippable frame, which pzstd starts with.
        [0x28, 0xb5, 0x2f, 0xfd] | [0x50..=0x5f, 0x2a, 0x4d, 0x18] => Some("zstd"),
        _ => None,
    }
}

/// The compression of a tar archive that 7zz doesn't read: bsdtar does.
pub(super) fn other_compression(path: &Path) -> Option<&'static str> {
    match *head(path).first_chunk::<4>()? {
        [b'L', b'Z', b'I', b'P'] => Some("lzip"),
        [0x04, 0x22, 0x4d, 0x18] => Some("lz4"),
        _ => None,
    }
}

/// How many threads 7zz gets to decompress an xz file, at least 1. Each thread reads a block ahead, which costs memory
/// and makes the progress too optimistic, so large blocks get fewer threads.
fn xz_threads(path: &Path) -> u64 {
    let head = head(path);
    // Only blocks that state both their sizes can be decompressed in parallel.
    if !head.starts_with(b"\xfd7zXZ\0") || head.get(13).is_none_or(|flags| flags & 0xc0 != 0xc0) {
        return 1;
    }
    // The compressed and the uncompressed size: 7 bits per byte, lowest first, the last byte without the top bit.
    let size = head[14..].split_inclusive(|b| b & 0x80 == 0).nth(1);
    let size = size.map_or(u64::MAX, |n| n.iter().rev().fold(0, |v, b| v << 7 | (b & 0x7f) as u64));
    ((150 << 20) / size.max(1)).clamp(1, 6)
}

/// Whether the file at `path` is a tar archive that isn't compressed: it starts with a header.
pub(super) fn is_uncompressed_tar(path: &Path) -> bool {
    let mut head = Vec::new();
    let _ = File::open(path).and_then(|f| f.take(512).read_to_end(&mut head));
    // The magic of POSIX and GNU tar. Old tar has none, but checksums its header.
    head.get(257..262) == Some(b"ustar")
        || head.len() == 512
            && head.get(148..156).is_some_and(|sum| {
                let stored = std::str::from_utf8(sum).ok().map(|s| s.trim_matches([' ', '\0']));
                let sum: u32 = head
                    .iter()
                    .enumerate()
                    .map(|(i, b)| if (148..156).contains(&i) { 32 } else { u32::from(*b) })
                    .sum();
                stored.and_then(|s| u32::from_str_radix(s, 8).ok()) == Some(sum)
            })
}

/// An entry in an mtree listing: `name key=value key=value`.
struct Line<'a>(&'a [u8]);

impl<'a> Line<'a> {
    fn name(&self) -> OsString {
        unescape(self.0.split(|b| *b == b' ').next().unwrap_or_default())
    }

    /// The value of `key`, which includes the `=`.
    fn get(&self, key: &str) -> Option<&'a str> {
        let value = self.0.split(|b| *b == b' ').skip(1).find_map(|w| w.strip_prefix(key.as_bytes()))?;
        std::str::from_utf8(value).ok()
    }
}

/// The owner name `raw`, as mtree escapes it, as the copy that `cache` shares.
fn owner<'a>(cache: &mut HashMap<&'a str, Arc<str>>, raw: Option<&'a str>) -> Option<Arc<str>> {
    raw.map(|r| share(cache, r, |r| unescape(r.as_bytes()).to_string_lossy().into_owned()))
}

/// The keywords of a line that `list_tar` reads, from one pass.
#[derive(Default)]
struct Keywords<'a> {
    kind: Option<&'a str>,
    time: Option<&'a str>,
    mode: Option<&'a str>,
    size: Option<&'a str>,
    uname: Option<&'a str>,
    gname: Option<&'a str>,
    link: Option<&'a str>,
}

impl<'a> Line<'a> {
    fn fields(&self) -> Keywords<'a> {
        let mut k = Keywords::default();
        for word in self.0.split(|b| *b == b' ').skip(1) {
            let Some((key, value)) = std::str::from_utf8(word).ok().and_then(|w| w.split_once('=')) else { continue };
            let field = match key {
                "type" => &mut k.kind,
                "time" => &mut k.time,
                "mode" => &mut k.mode,
                "size" => &mut k.size,
                "uname" => &mut k.uname,
                "gname" => &mut k.gname,
                "link" => &mut k.link,
                _ => continue,
            };
            field.get_or_insert(value);
        }
        k
    }
}

fn mtree(listing: &[u8]) -> impl Iterator<Item = Line<'_>> {
    listing.split(|b| *b == b'\n').filter(|l| !l.is_empty() && !l.starts_with(b"#")).map(Line)
}

pub(super) fn list_tar(path: &Path, job: &Job) -> Result<Vec<Entry>, String> {
    // mtree does not tell hard links from empty files, `-vv` lists them on stderr. With `-P` also the leading `/` of
    // absolute names, which mtree drops.
    let out = job.read_tar(Command::new("bsdtar").args(["-cPvvf", "-", "--format=mtree", "@-"]), path)?;
    // Owners repeat: each is stored once.
    let mut owners = HashMap::new();
    let mut entries: Vec<Entry> = mtree(&out.stdout)
        .filter_map(|line| {
            let (name, f) = (line.name(), line.fields());
            let kind = match f.kind? {
                "dir" => Kind::Dir,
                "link" => Kind::Symlink,
                "file" => Kind::File,
                _ => return None,
            };
            let mtime = f.time.and_then(|t| t.split('.').next()?.parse().ok()).unwrap_or(0);
            let mode = f.mode.and_then(|m| u32::from_str_radix(m, 8).ok());
            Some(Entry {
                item: Item {
                    path: clean(&name),
                    kind,
                    size: f.size.and_then(|s| s.parse().ok()),
                    mtime: time(mtime),
                    executable: mode.is_some_and(|m| m & 0o100 != 0),
                },
                encrypted: false,
                links: Arc::default(),
                rewritten: false,
                folders: Arc::default(),
                details: Details {
                    mode,
                    user: owner(&mut owners, f.uname),
                    group: owner(&mut owners, f.gname),
                    target: f.link.map(|t| unescape(t.as_bytes())),
                    ..Details::default()
                },
                name,
            })
        })
        .collect();
    // Not in `entries`, such as device nodes: selecting the rest must not extract them.
    let others = mtree(&out.stdout).filter(|l| !matches!(l.get("type="), Some("dir" | "link" | "file")));
    let others: Vec<OsString> = others.map(|l| l.name()).collect();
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
    let listed = mtree(&out.stdout).filter(|l| l.get("type=") != Some("dir")).count();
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
pub(super) fn unescape(s: &[u8]) -> OsString {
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

/// Reads what bsdtar prints while extracting: passes the names to `log`, and returns the errors.
fn read_errors(stderr: impl Read, mut log: Option<Log>) -> Vec<u8> {
    let (mut stderr, mut line, mut text) = (BufReader::new(stderr), Vec::new(), Vec::new());
    while stderr.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        let ended = line.pop_if(|b| *b == b'\n').is_some();
        let name = log.as_mut().and_then(|log| Some((log, line.strip_prefix(b"x ")?)));
        let error = match name {
            Some((log, name)) => (!log.extracted(name, ended)).then_some(name), // `name: error`
            None => Some(&line[..]),
        };
        if let Some(error) = error {
            text.extend_from_slice(error);
            text.push(b'\n');
            // Also stops bsdtar, which would print this for every 512 bytes until the next header.
            if text.ends_with(SKIPPED) {
                break;
            }
        }
        line.clear();
    }
    text
}

impl Job {
    /// Runs `cmd` with the contents of the tar archive at `path` as its input.
    pub(super) fn read_tar(&self, cmd: &mut Command, path: &Path) -> Result<Output, String> {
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
        let (stdin, stdout, stderr) = self.start(&self.child, cmd)?;
        let read = |mut pipe: Box<dyn Read + Send>| {
            std::thread::spawn(move || {
                let mut text = Vec::new();
                pipe.read_to_end(&mut text).map(|_| text)
            })
        };
        let (stdout, stderr) = (read(Box::new(stdout.unwrap())), read(Box::new(stderr.unwrap())));
        let fed = stdin.map_or(Ok(()), |stdin| match kind {
            Some(kind) => self.feed_decompressed(stdin, path, kind),
            None => self.feed(stdin, path),
        });
        let (stdout, stderr) = (stdout.join().unwrap(), stderr.join().unwrap());
        let status = wait(&self.child)?;
        let (stdout, stderr) = (stdout.map_err(|e| e.to_string())?, stderr.map_err(|e| e.to_string())?);
        let out = Output { status, stdout, stderr };
        fed.map_err(|e| tar_error(path, e, false))?;
        if out.status.success() { Ok(out) } else { Err(tar_error(path, error_text(&out.stderr), true)) }
    }

    pub(super) fn supervise_bsdtar(&self, cmd: &mut Command, archive: &Path, log: Option<Log>) -> Result<(), String> {
        let (stdin, _, stderr) = self.start(&self.child, cmd.stderr(Stdio::piped()))?;
        let (stdin, stderr) = (stdin.unwrap(), stderr.unwrap());
        let errors = std::thread::spawn(move || read_errors(stderr, log));
        let fed = match compression(archive) {
            Some(kind) => self.feed_decompressed(stdin, archive, kind),
            None => self.feed(stdin, archive),
        };
        let errors = errors.join().unwrap_or_default();
        let status = wait(&self.child)?;
        fed?;
        if errors.ends_with(SKIPPED) {
            return Err(DAMAGED.into());
        }
        // No code means it was killed before it could extract everything.
        if status.success() || status.code() == Some(1) && self.only_devices_failed(archive, &errors) {
            return Ok(());
        }
        Err(error_text(&errors))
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
        for line in mtree(&out.stdout) {
            if matches!(line.get("type="), Some("char" | "block")) {
                devices.insert(clean(&line.name()));
            } else {
                others = true;
            }
        }
        others && failed.iter().all(|f| devices.contains(f))
    }

    /// Finds files that bsdtar left out without an error: it stops at any block of zeros, or where the archive is cut off
    /// between two files. Only GNU tar tells. Compressed archives have checksums instead.
    pub(super) fn check_end(&self, archive: &Path) -> Result<(), String> {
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
        let (stdin, stdout, stderr) = self.start(&self.decompressor, cmd)?;
        let (stdin, mut stdout, mut stderr) = (stdin.unwrap(), stdout.unwrap(), stderr.unwrap());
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
        let mut errors = Vec::new();
        let _ = stderr.read_to_end(&mut errors);
        let status = wait(&self.decompressor)?;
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        archive::Archive,
        lazyfs::{Payload, remove_tree},
    };
    use std::time::{Duration, Instant};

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
}
