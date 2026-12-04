//! Running extractions and listings.
use super::{
    Archive, Entry, MAYBE_WRONG, WRONG_PASSWORD,
    bsdtar::{DAMAGED, SKIPPED, compression, list_tar, tar_error, unescape},
    clean, error_text, has_contents, is_tar, selection,
    sevenzip::{
        check_extracted, is_right_password, list_7z, missing, remove_extra, restore_links, send_password, written,
    },
};
use crate::lazyfs::{Item, Payload, remove_tree};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek},
    path::{Component, Path, PathBuf},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

/// Follows the names a tool prints, to let a drop target read files before the extraction ends.
pub(super) struct Log {
    pub(super) payload: Arc<Payload>,
    pub(super) entries: HashMap<PathBuf, Item>,
    /// Hard links and the files they link to: these wait for the whole extraction.
    linked: HashSet<PathBuf>,
    /// Files with contents that are not complete yet.
    left: usize,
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

type Pipes = (Option<ChildStdin>, Option<ChildStdout>, Option<ChildStderr>);

/// Waits for the tool in `slot`. Only once its output has ended, as `cancel` needs the lock.
pub(super) fn wait(slot: &Mutex<Option<Child>>) -> Result<ExitStatus, String> {
    slot.lock().unwrap().as_mut().unwrap().wait().map_err(|e| e.to_string())
}

/// A running extraction or listing, shared between its worker thread and the UI.
#[derive(Default)]
pub struct Job {
    pub(super) permille: AtomicU32,
    cancelled: AtomicBool,
    pub(super) child: Mutex<Option<Child>>,
    /// Feeds `child` when a separate tool decompresses.
    pub(super) decompressor: Mutex<Option<Child>>,
    pub(super) started: Mutex<Option<Instant>>,
    result: Mutex<Option<Result<(), String>>>,
    missing: Mutex<Vec<PathBuf>>,
    pub(super) cut_off: AtomicBool,
    /// Whether a failed extraction leaves its files.
    keep: bool,
    partial: AtomicBool,
    /// Whether the archive is read again after this, so that progress stops halfway.
    pub(super) read_again: AtomicBool,
    /// The errors of 7zz, for `create_refused`.
    pub(super) errors: Mutex<Vec<u8>>,
    /// The archive, when a tool reads it directly: its position is the progress.
    pub(super) input: Mutex<Option<File>>,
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

    /// Starts `cmd` and stores it in `slot`, for `cancel`. Returns its pipes.
    pub(super) fn start(&self, slot: &Mutex<Option<Child>>, cmd: &mut Command) -> Result<Pipes, String> {
        let mut child = cmd.spawn().map_err(|e| format!("{:?}: {e}", cmd.get_program()))?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        *slot.lock().unwrap() = Some(child);
        if self.is_cancelled() {
            self.cancel();
        }
        Ok(pipes)
    }

    /// Like `Archive::open`, with progress for tar archives. For a later part of a split RAR, opens the first one.
    pub fn open(&self, path: &Path, password: &str) -> Result<Archive, String> {
        let mut path = fs::canonicalize(path).map_err(|e| e.to_string())?;
        let mut entries = if is_tar(&path) { list_tar(&path, self) } else { list_7z(&mut path, password) }?;
        entries.retain(|e| !e.item.path.as_os_str().is_empty());
        Ok(Archive { path, entries, password: RefCell::new(password.into()) })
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
        let (stdin, stdout, stderr) = self.start(&self.child, cmd.stderr(stderr))?;
        let stdin = stdin.unwrap();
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
        let status = wait(&self.child)?;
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
}

/// Whether there is anything but directories in `dir`.
fn has_files(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| e.file_type().is_ok_and(|t| !t.is_dir() || has_files(&e.path())))
    })
}

fn estimate(elapsed: Duration, fraction: f64) -> Option<Duration> {
    (elapsed.as_secs() >= 1 && fraction > 0.0).then(|| elapsed.mul_f64((1.0 - fraction) / fraction))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    #[test]
    fn eta() {
        assert_eq!(estimate(Duration::from_secs(10), 0.25), Some(Duration::from_secs(30)));
        assert_eq!(estimate(Duration::from_secs(10), 0.0), None);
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
}
