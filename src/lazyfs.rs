//! Read-only FUSE filesystem for drag-out, copies and Browse in Files: entries exist immediately (names, sizes), while
//! reading a file blocks until the extraction started by the drop has finished it.
use fuser::*;
use std::{
    collections::{BTreeMap, HashSet},
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    task::{Poll, Waker},
    time::{Duration, Instant, SystemTime},
};

const TTL: Duration = Duration::from_secs(1);
/// A drop target that has not read for this long has probably finished copying.
pub const IDLE: Duration = Duration::from_secs(10);

/// Removes a directory of extracted files, also when the archive made directories in it read-only.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    fn unlock(dir: &Path) -> io::Result<()> {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            // Does not follow symlinks.
            if entry.file_type()?.is_dir() {
                unlock(&entry.path())?;
            }
        }
        Ok(())
    }
    if fs::symlink_metadata(path)?.is_dir() {
        let _ = unlock(path);
    }
    fs::remove_dir_all(path)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    File,
    Dir,
    /// The target is read from the extracted link: not every archive lists it.
    Symlink,
}

impl Kind {
    fn file_type(&self) -> FileType {
        match self {
            Kind::File => FileType::RegularFile,
            Kind::Dir => FileType::Directory,
            Kind::Symlink => FileType::Symlink,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    pub path: PathBuf,
    pub kind: Kind,
    /// `None` when the archive does not record it.
    pub size: Option<u64>,
    pub mtime: SystemTime,
    pub executable: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Phase {
    /// Not dropped yet. Reads fail, so file managers sniffing types on hover neither hang nor extract.
    Hover,
    Extracting,
    Ready,
    /// Extracted contents were removed after use. The next read asks for them again.
    Evicted,
    Failed,
}

struct State {
    phase: Phase,
    /// Open files and running reads: contents stay while there are any.
    users: u32,
    used: Instant,
    /// The last request for contents, from the target or a file manager.
    read: Option<Instant>,
    waker: Option<Waker>,
    /// What can be read while the rest is still being extracted.
    complete: HashSet<PathBuf>,
    /// Files whose size the archive does not record, with the size they had when evicted.
    sizes: BTreeMap<PathBuf, Option<u64>>,
}

/// Contents of one drag, extracted into `data`.
pub struct Payload {
    state: Mutex<State>,
    changed: Condvar,
    pub data: PathBuf,
}

impl State {
    fn readable(&self, path: &Path) -> bool {
        self.phase == Phase::Ready || self.phase == Phase::Extracting && self.complete.contains(path)
    }
}

impl Payload {
    pub fn new(data: PathBuf) -> Arc<Self> {
        let state = State {
            phase: Phase::Hover,
            users: 0,
            used: Instant::now(),
            read: None,
            waker: None,
            complete: HashSet::new(),
            sizes: BTreeMap::new(),
        };
        Arc::new(Self { state: Mutex::new(state), changed: Condvar::new(), data })
    }
    pub fn set(&self, phase: Phase) {
        let mut state = self.state.lock().unwrap();
        (state.phase, state.used) = (phase, Instant::now());
        state.complete.clear();
        self.changed.notify_all();
    }
    /// Lets the target read `item` before the extraction ends, if it was extracted as listed.
    pub fn complete(&self, item: &Item) {
        let as_listed = fs::symlink_metadata(self.data.join(&item.path)).is_ok_and(|m| match item.kind {
            Kind::File => m.is_file() && item.size.is_none_or(|s| s == m.len()),
            Kind::Dir => false,
            Kind::Symlink => m.is_symlink(),
        });
        if as_listed {
            self.state.lock().unwrap().complete.insert(item.path.clone());
            self.changed.notify_all();
        }
    }
    /// Undoes `complete` for everything: the extraction failed, and may be tried again with another password.
    pub fn retract(&self) {
        self.state.lock().unwrap().complete.clear();
    }
    pub fn phase(&self) -> Phase {
        self.state.lock().unwrap().phase
    }

    /// Whether `path` has been extracted completely.
    pub fn readable(&self, path: &Path) -> bool {
        self.state.lock().unwrap().readable(path)
    }

    fn extracted_size(&self, path: &Path) -> Option<u64> {
        fs::symlink_metadata(self.data.join(path)).ok().map(|m| m.len())
    }

    /// The size of a file the archive records none for, once it has been extracted.
    fn size(&self, path: &Path) -> Option<u64> {
        // Locked throughout, so that the contents are not evicted in between.
        let state = self.state.lock().unwrap();
        if state.readable(path) { self.extracted_size(path) } else { *state.sizes.get(path)? }
    }

    /// Removes the extracted contents if the drop target has stopped using them. Returns whether it did.
    pub fn evict(&self, idle: Duration) -> bool {
        let old = self.data.with_extension("old");
        {
            let mut state = self.state.lock().unwrap();
            let unused = state.phase == Phase::Ready && state.users == 0 && state.used.elapsed() >= idle;
            if !unused {
                return false;
            }
            // A target that comes back later would copy a file of size 0 as empty.
            for (path, size) in &mut state.sizes {
                *size = self.extracted_size(path);
            }
            // Renamed first: a new extraction needs the path free.
            if fs::rename(&self.data, &old).is_err() {
                return false;
            }
            state.phase = Phase::Evicted;
        }
        let _ = remove_tree(&old);
        true
    }

    /// Whether nothing has read the contents for `idle`, and nothing is reading them.
    pub fn unused(&self, idle: Duration) -> bool {
        let state = self.state.lock().unwrap();
        state.users == 0 && state.used.elapsed() >= idle
    }

    /// Resolves when evicted contents are read again. The phase is then `Extracting`.
    pub async fn wanted(&self) {
        std::future::poll_fn(|cx| {
            let mut state = self.state.lock().unwrap();
            if state.phase != Phase::Evicted {
                return Poll::Ready(());
            }
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    /// Notes a request for contents (`LazyFs::in_use`).
    fn requested(&self) {
        self.state.lock().unwrap().read = Some(Instant::now());
    }
    fn read_within(&self, idle: Duration) -> bool {
        self.state.lock().unwrap().read.is_some_and(|t| t.elapsed() < idle)
    }

    fn acquire(&self) {
        self.state.lock().unwrap().users += 1;
    }
    fn release(&self) {
        let mut state = self.state.lock().unwrap();
        state.users -= 1;
        state.used = Instant::now();
    }

    /// Waits until `path` can be read. Returns whether it can.
    fn wait(&self, path: &Path) -> bool {
        let state = self.state.lock().unwrap();
        // The target can read before our main loop has seen the drop event.
        let (mut state, _) =
            self.changed.wait_timeout_while(state, Duration::from_millis(500), |s| s.phase == Phase::Hover).unwrap();
        if state.phase == Phase::Hover {
            return false;
        }
        if state.phase == Phase::Evicted {
            state.phase = Phase::Extracting;
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
        }
        let pending = |s: &mut State| s.phase == Phase::Extracting && !s.readable(path);
        self.changed.wait_while(state, pending).unwrap().readable(path)
    }
}

struct Node {
    item: Item,
    children: BTreeMap<OsString, u64>,
    payload: Option<Arc<Payload>>,
    /// How many times a target has it open.
    open: u32,
}

impl Node {
    /// Its size is only known once it is extracted.
    fn unsized_file(&self) -> bool {
        self.item.kind == Kind::File && self.item.size.is_none()
    }

    /// Whether `stat` must wait for the real size. Otherwise only reading does: `stat` alone must neither delay a
    /// hovering target nor start an extraction.
    fn size_pending(&self) -> bool {
        self.unsized_file()
            && self.payload.as_ref().is_some_and(|p| match p.phase() {
                Phase::Ready | Phase::Evicted => false,
                Phase::Extracting | Phase::Failed => true,
                Phase::Hover => self.open > 0,
            })
    }

    /// The attributes and how long the kernel may cache them. Remembers the size once it is known.
    fn attr(&mut self, ino: u64) -> (Duration, FileAttr) {
        if self.unsized_file()
            && let Some(p) = &self.payload
        {
            self.item.size = p.size(&self.item.path);
        }
        (if self.unsized_file() { Duration::ZERO } else { TTL }, attr(ino, self))
    }
}

/// The root is node 0.
#[derive(Default)]
struct Nodes {
    map: BTreeMap<u64, Node>,
    /// Numbers are never used again: the kernel may still have the old node cached.
    next: u64,
}

impl Nodes {
    fn push(&mut self, node: Node) -> u64 {
        let i = self.next;
        self.map.insert(i, node);
        self.next += 1;
        i
    }
    fn get(&self, ino: INodeNo) -> Option<&Node> {
        self.map.get(&(ino.0 - 1))
    }
    fn get_mut(&mut self, ino: INodeNo) -> Option<&mut Node> {
        self.map.get_mut(&(ino.0 - 1))
    }
}

/// Nodes (inode = number + 1).
#[derive(Clone)]
struct Fs(Arc<Mutex<Nodes>>);

fn dir_item(path: PathBuf) -> Item {
    Item { path, kind: Kind::Dir, size: None, mtime: SystemTime::now(), executable: true }
}

impl Fs {
    /// Answers with `read(extracted file)` once the payload is ready, without blocking the session thread.
    fn serve(&self, ino: INodeNo, reply: ReplyData, read: impl Fn(&Path) -> io::Result<Vec<u8>> + Send + 'static) {
        let found = self.0.lock().unwrap().get(ino).and_then(|n| Some((n.payload.clone()?, n.item.path.clone())));
        let Some((payload, path)) = found else { return reply.error(Errno::ENOENT) };
        payload.requested();
        payload.acquire();
        // Not `readable`: a failed extraction can take that back, and this thread must never wait.
        let ready = payload.phase() == Phase::Ready;
        let fs = self.clone();
        let answer = move || {
            let mut data = None;
            while payload.wait(&path) {
                data = read(&payload.data.join(&path)).ok();
                // Otherwise a failed extraction removed it meanwhile.
                if payload.readable(&path) {
                    break;
                }
                data = None;
            }
            // Remembers the size before the contents can be removed.
            if let Some(node) = fs.0.lock().unwrap().get_mut(ino) {
                node.attr(ino.0 - 1);
            }
            payload.release();
            match data {
                Some(data) => reply.data(&data),
                None => reply.error(Errno::EIO),
            }
        };
        if ready { answer() } else { drop(std::thread::spawn(answer)) }
    }

    fn payload(&self, ino: INodeNo) -> Option<Arc<Payload>> {
        self.0.lock().unwrap().get(ino)?.payload.clone()
    }

    fn child(nodes: &mut Nodes, parent: u64, name: &OsStr, item: Item, payload: &Arc<Payload>) -> u64 {
        if let Some(i) = nodes.map[&parent].children.get(name) {
            return *i;
        }
        let i = nodes.push(Node { item, children: BTreeMap::new(), payload: Some(payload.clone()), open: 0 });
        nodes.map.get_mut(&parent).unwrap().children.insert(name.into(), i);
        i
    }

    /// Adds `items` in a new numbered directory, or in a directory `inside` within that, and returns its path.
    fn add(&self, items: &[Item], payload: &Arc<Payload>, inside: Option<&OsStr>) -> PathBuf {
        let mut nodes = self.0.lock().unwrap();
        let mut name = PathBuf::from(nodes.next.to_string());
        let mut top = Self::child(&mut nodes, 0, name.as_ref(), dir_item(PathBuf::new()), payload);
        if let Some(inside) = inside {
            name.push(inside);
            top = Self::child(&mut nodes, top, inside, dir_item(PathBuf::new()), payload);
        }
        for item in items {
            if !item.path.components().all(|c| matches!(c, Component::Normal(_))) {
                continue;
            }
            let (mut at, mut path) = (top, PathBuf::new());
            for part in item.path.components() {
                path.push(part);
                let is_leaf = path == item.path;
                let new = if is_leaf { item.clone() } else { dir_item(path.clone()) };
                if new.kind == Kind::File && new.size.is_none() {
                    payload.state.lock().unwrap().sizes.insert(path.clone(), None);
                }
                at = Self::child(&mut nodes, at, part.as_os_str(), new, payload);
            }
        }
        name
    }

    /// Copies node `i` and everything below it. A directory with two names would confuse the kernel.
    fn copy(nodes: &mut Nodes, i: u64) -> u64 {
        let node = &nodes.map[&i];
        let (item, payload, below) = (node.item.clone(), node.payload.clone(), node.children.clone());
        let children = below.into_iter().map(|(name, i)| (name, Self::copy(nodes, i))).collect();
        nodes.push(Node { item, children, payload, open: 0 })
    }

    /// The node at `path`.
    fn find(nodes: &Nodes, path: &Path) -> Option<u64> {
        path.components().try_fold(0, |at, part| nodes.map[&at].children.get(part.as_os_str()).copied())
    }
}

/// `names` as UTF-8, each different from the others. Those that are UTF-8 stay as they are.
fn utf8_names(names: &[&OsStr]) -> Vec<String> {
    let mut used: HashSet<String> = names.iter().filter_map(|n| Some(n.to_str()?.into())).collect();
    let unique = |name: &&OsStr| {
        if let Some(name) = name.to_str() {
            return name.into();
        }
        let name = name.to_string_lossy();
        let dot = name.rfind('.').filter(|i| *i > 0).unwrap_or(name.len());
        let numbered = (2..).map(|n| format!("{} ({n}){}", &name[..dot], &name[dot..]));
        std::iter::once(name.to_string()).chain(numbered).find(|n| used.insert(n.clone())).unwrap()
    };
    names.iter().map(unique).collect()
}

fn attr(ino: u64, node: &Node) -> FileAttr {
    let i = &node.item;
    let real = match &node.payload {
        Some(p) if i.kind == Kind::File && p.readable(&i.path) => {
            fs::symlink_metadata(p.data.join(&i.path)).ok().map(|m| m.len())
        }
        _ => None,
    };
    let size = real.or(i.size).unwrap_or(0);
    let (uid, gid) = fs::metadata("/proc/self").map(|m| (m.uid(), m.gid())).unwrap_or_default();
    let perm = match i.kind {
        Kind::File if !i.executable => 0o644,
        Kind::File | Kind::Dir => 0o755,
        Kind::Symlink => 0o777,
    };
    let t = i.mtime;
    FileAttr {
        ino: INodeNo(ino + 1),
        size,
        blocks: size.div_ceil(512),
        atime: t,
        mtime: t,
        ctime: t,
        crtime: t,
        kind: i.kind.file_type(),
        perm,
        nlink: 1,
        uid,
        gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

impl Filesystem for Fs {
    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let mut nodes = self.0.lock().unwrap();
        match nodes.get(parent).and_then(|n| n.children.get(name)).copied() {
            Some(i) => {
                // Never waits: GTK opens dragged files on our main thread, which also ends the extraction.
                let (ttl, attr) = nodes.map.get_mut(&i).unwrap().attr(i);
                reply.entry(&ttl, &attr, Generation(0));
            }
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        let i = ino.0 - 1;
        let mut nodes = self.0.lock().unwrap();
        let Some(node) = nodes.get_mut(ino) else { return reply.error(Errno::ENOENT) };
        let Some(payload) = node.payload.clone().filter(|_| node.size_pending()) else {
            let (ttl, attr) = node.attr(i);
            return reply.attr(&ttl, &attr);
        };
        let path = node.item.path.clone();
        drop(nodes);
        // The document portal re-exports our files with the size it sees here: 0 would make them empty.
        payload.requested();
        let fs = self.clone();
        payload.acquire();
        std::thread::spawn(move || {
            loop {
                let extracted = payload.wait(&path);
                let found = fs.0.lock().unwrap().get_mut(ino).map(|node| {
                    let attr = node.attr(i);
                    (!node.unsized_file(), attr)
                });
                // Removed meanwhile, as the drag was cancelled.
                let Some((known, (ttl, attr))) = found else {
                    reply.error(Errno::ENOENT);
                    break;
                };
                if known || payload.phase() == Phase::Hover {
                    reply.attr(&ttl, &attr);
                } else if extracted && !payload.readable(&path) {
                    continue; // A failed extraction took it back meanwhile.
                } else {
                    reply.error(Errno::EIO);
                }
                break;
            }
            payload.release();
        });
    }

    fn readlink(&self, _: &Request, ino: INodeNo, reply: ReplyData) {
        self.serve(ino, reply, |path| Ok(fs::read_link(path)?.into_os_string().into_encoded_bytes()));
    }

    fn open(&self, _: &Request, ino: INodeNo, _: OpenFlags, _: bool, reply: ReplyOpen) {
        // Without a known size the kernel would stop reading at 0 bytes, direct I/O ignores it.
        let sized = self.0.lock().unwrap().get_mut(ino).is_some_and(|n| {
            n.open += 1;
            n.item.size.is_some()
        });
        if let Some(payload) = self.payload(ino) {
            payload.acquire();
        }
        reply.opened(FileHandle(0), if sized { FopenFlags::empty() } else { FopenFlags::FOPEN_DIRECT_IO });
    }

    fn read(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.serve(ino, reply, move |path| {
            let file = fs::OpenOptions::new().read(true).custom_flags(0o400000 /* O_NOFOLLOW */).open(path)?;
            let (mut buf, mut n) = (vec![0; size as usize], 0);
            while n < buf.len() {
                match file.read_at(&mut buf[n..], offset + n as u64)? {
                    0 => break,
                    r => n += r,
                }
            }
            buf.truncate(n);
            Ok(buf)
        });
    }

    fn release(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        if let Some(payload) = self.payload(ino) {
            if let Some(node) = self.0.lock().unwrap().get_mut(ino) {
                node.open -= 1;
            }
            payload.release();
        }
        reply.ok();
    }

    fn readdir(&self, _: &Request, ino: INodeNo, _: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let nodes = self.0.lock().unwrap();
        let Some(node) = nodes.get(ino) else { return reply.error(Errno::ENOENT) };
        let dots = [(ino.0 - 1, OsStr::new(".")), (ino.0 - 1, OsStr::new(".."))];
        let children = node.children.iter().map(|(name, i)| (*i, name.as_os_str()));
        for (n, (i, name)) in dots.into_iter().chain(children).enumerate().skip(offset as usize) {
            // Not `attr`: its system calls would run for every child each time the kernel asks for the next part.
            if reply.add(INodeNo(i + 1), n as u64 + 1, nodes.map[&i].item.kind.file_type(), name) {
                break;
            }
        }
        reply.ok();
    }
}

pub struct LazyFs {
    fs: Fs,
    mountpoint: PathBuf,
    _session: BackgroundSession,
}

impl LazyFs {
    pub fn mount(mountpoint: &Path) -> io::Result<Self> {
        fs::create_dir_all(mountpoint)?;
        let root = Node { item: dir_item(PathBuf::new()), children: BTreeMap::new(), payload: None, open: 0 };
        let fs = Fs(Arc::default());
        fs.0.lock().unwrap().push(root);
        let mut config = Config::default();
        config.mount_options =
            vec![MountOption::RO, MountOption::NoSuid, MountOption::NoDev, MountOption::FSName("8zip".into())];
        let session = spawn_mount(fs.clone(), mountpoint, &config)?;
        Ok(Self { fs, mountpoint: mountpoint.into(), _session: session })
    }

    /// Whether a drop target read from here recently, so is probably still copying.
    pub fn in_use(&self) -> bool {
        // Not those taken off the mount, such as a folder that is no longer browsed.
        let nodes = self.fs.0.lock().unwrap();
        let mut last: Option<&Arc<Payload>> = None;
        nodes.map.values().filter_map(|n| n.payload.as_ref()).any(|p| {
            // Nodes of one payload are next to each other.
            let seen = last.is_some_and(|l| Arc::ptr_eq(l, p));
            last = Some(p);
            !seen && p.read_within(IDLE)
        })
    }

    /// Publishes `items` and returns the directory holding them.
    pub fn publish(&self, items: &[Item], payload: &Arc<Payload>) -> PathBuf {
        self.mountpoint.join(self.fs.add(items, payload, None))
    }

    /// Publishes `items` in a directory called `name` and returns it.
    pub fn publish_as(&self, name: &OsStr, items: &[Item], payload: &Arc<Payload>) -> PathBuf {
        self.mountpoint.join(self.fs.add(items, payload, Some(name)))
    }

    /// Unmounts at once, for when the process is about to exit. Dropping it instead waits up to 5 s for applications
    /// that keep the mount busy, such as a file manager showing a folder on it. Lazy, as dropping is: the mount goes
    /// away now, and the connection ends with the process.
    pub fn detach(self) {
        let _ = std::process::Command::new("fusermount3").arg("-uzq").arg(&self.mountpoint).output();
        std::mem::forget(self);
    }

    /// Removes everything published for `payload`.
    pub fn unpublish(&self, payload: &Arc<Payload>) {
        let mut nodes = self.fs.0.lock().unwrap();
        nodes.map.retain(|_, n| n.payload.as_ref().is_none_or(|p| !Arc::ptr_eq(p, payload)));
        let mut root = nodes.map.remove(&0).unwrap();
        root.children.retain(|_, i| nodes.map.contains_key(i));
        nodes.map.insert(0, root);
    }

    /// Publishes `paths` in the published directory `dir` again, with names that are UTF-8, and returns the new paths.
    pub fn publish_utf8(&self, dir: &Path, paths: &[PathBuf]) -> Option<Vec<PathBuf>> {
        let mut nodes = self.fs.0.lock().unwrap();
        let dir = dir.strip_prefix(&self.mountpoint).ok()?;
        let found: Vec<u64> = paths.iter().map(|p| Fs::find(&nodes, &dir.join(p))).collect::<Option<_>>()?;
        let names = utf8_names(&paths.iter().map(|p| p.file_name()).collect::<Option<Vec<_>>>()?);
        let copies: Vec<u64> = found.iter().map(|i| Fs::copy(&mut nodes, *i)).collect();
        let children = names.iter().map(OsString::from).zip(copies).collect();
        // So that `unpublish` finds it.
        let payload = nodes.map[found.first()?].payload.clone();
        let top = nodes.push(Node { item: dir_item(PathBuf::new()), children, payload, open: 0 });
        let name = top.to_string();
        nodes.map.get_mut(&0).unwrap().children.insert(name.clone().into(), top);
        Some(names.iter().map(|n| self.mountpoint.join(&name).join(n)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitute_names_are_unique() {
        let names = [&b"a\xe9.txt"[..], b"a\xe8.txt", "a\u{fffd}.txt".as_bytes(), b"\xe9", b"\xe8", b"ok"];
        let names = names.map(std::os::unix::ffi::OsStrExt::from_bytes);
        let expected = ["a\u{fffd} (2).txt", "a\u{fffd} (3).txt", "a\u{fffd}.txt", "\u{fffd}", "\u{fffd} (2)", "ok"];
        assert_eq!(utf8_names(&names), expected);
    }

    #[test]
    fn browsed_archives_extract_on_the_first_read() {
        let tmp = std::env::temp_dir().join(format!("8zip-test-browse-{}", std::process::id()));
        let lazy = LazyFs::mount(&tmp.join("mnt")).unwrap();
        let item =
            Item { path: "d/f".into(), kind: Kind::File, size: Some(1), mtime: SystemTime::now(), executable: false };
        let payload = Payload::new(tmp.join("cache"));
        payload.set(Phase::Evicted);
        let dir = lazy.publish_as("a.7z".as_ref(), &[item], &payload);
        assert_eq!(dir.strip_prefix(tmp.join("mnt")).unwrap().file_name().unwrap(), "a.7z");
        assert!(dir.join("d/f").exists(), "names without extracting");
        assert_eq!(payload.phase(), Phase::Evicted);
        let reader = std::thread::spawn({
            let file = dir.join("d/f");
            move || fs::read(file).unwrap()
        });
        while payload.phase() == Phase::Evicted {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!payload.unused(Duration::ZERO), "a read is waiting");
        fs::create_dir_all(tmp.join("cache/d")).unwrap();
        fs::write(tmp.join("cache/d/f"), "x").unwrap();
        payload.set(Phase::Ready);
        assert_eq!(reader.join().unwrap(), b"x");
        // The kernel sends the release of the closed file after `read` returns.
        let closed = Instant::now();
        while !payload.unused(Duration::ZERO) && closed.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(payload.unused(Duration::ZERO) && !payload.unused(Duration::from_secs(60)));
        assert!(lazy.in_use(), "just read");
        lazy.unpublish(&payload);
        assert!(!lazy.in_use(), "reads of a folder taken off the mount don't count");
        let mounted = || fs::read_to_string("/proc/mounts").unwrap().contains(&*tmp.join("mnt").to_string_lossy());
        assert!(mounted());
        lazy.detach();
        assert!(!mounted());
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn cancelled_drags_are_removed() {
        let tmp = std::env::temp_dir().join(format!("8zip-test-cancel-{}", std::process::id()));
        let lazy = LazyFs::mount(&tmp).unwrap();
        let file = |p: &str| Item {
            path: p.into(),
            kind: Kind::File,
            size: Some(1),
            mtime: SystemTime::now(),
            executable: false,
        };
        let (kept, cancelled) = (Payload::new(tmp.join("0")), Payload::new(tmp.join("1")));
        let dir = lazy.publish(&[file("d/f")], &kept);
        let count = || lazy.fs.0.lock().unwrap().map.len();
        let before = count();
        let gone = lazy.publish(&[file("d/f")], &cancelled);
        let copies = lazy.publish_utf8(&gone, &["d".into()]).unwrap();
        assert!(copies[0].join("f").exists());
        lazy.unpublish(&cancelled);
        assert_eq!((count(), Arc::strong_count(&cancelled)), (before, 1));
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 1);
        assert!(dir.join("d/f").exists());
        assert_ne!(lazy.publish(&[file("d/f")], &cancelled), gone, "the kernel may have the old one cached");
        drop(lazy);
        fs::remove_dir(tmp).unwrap();
    }

    #[test]
    fn read_only_directories_are_evicted() {
        let tmp = std::env::temp_dir().join(format!("8zip-test-ro-{}", std::process::id()));
        let (data, outside) = (tmp.join("0"), tmp.join("outside"));
        let mode = |p: &Path, mode| fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("kept"), "").unwrap();
        mode(&outside, 0o555);
        let payload = Payload::new(data.clone());
        // Twice: leftovers of the first removal would block the second.
        for _ in 0..2 {
            fs::create_dir_all(data.join("ro/sub")).unwrap();
            fs::write(data.join("ro/sub/f"), "").unwrap();
            std::os::unix::fs::symlink(&outside, data.join("ro/link")).unwrap();
            mode(&data.join("ro/sub"), 0o555);
            mode(&data.join("ro"), 0o555);
            payload.set(Phase::Ready);
            assert!(payload.evict(Duration::ZERO));
            assert_eq!(fs::read_dir(&tmp).unwrap().count(), 1, "only `outside` is left");
        }
        assert!(outside.join("kept").exists());
        assert_eq!(fs::metadata(&outside).unwrap().mode() & 0o777, 0o555, "symlinks are not followed");
        remove_tree(&tmp).unwrap();
    }

    #[test]
    fn complete_files_are_served_during_the_extraction() {
        let tmp = std::env::temp_dir().join(format!("8zip-test-early-{}", std::process::id()));
        let (data, mnt) = (tmp.join("data"), tmp.join("mnt"));
        fs::create_dir_all(&data).unwrap();
        let lazy = LazyFs::mount(&mnt).unwrap();
        let payload = Payload::new(data.clone());
        let item = |p: &str, size| Item {
            path: p.into(),
            kind: Kind::File,
            size,
            mtime: SystemTime::now(),
            executable: false,
        };
        let items = [item("sized", Some(5)), item("unsized", None), item("partial", Some(5)), item("retried", Some(5))];
        let dir = lazy.publish(&items, &payload);
        payload.set(Phase::Extracting);
        for (name, text) in [("sized", "hello"), ("unsized", "unknown"), ("partial", "he"), ("retried", "first")] {
            fs::write(data.join(name), text).unwrap();
        }
        items.iter().for_each(|i| payload.complete(i));
        assert_eq!(fs::read(dir.join("sized")).unwrap(), b"hello");
        assert_eq!(fs::metadata(dir.join("unsized")).unwrap().len(), 7);
        assert_eq!(fs::read(dir.join("unsized")).unwrap(), b"unknown");

        // A failed attempt takes back what it extracted.
        payload.retract();
        let readers = ["partial", "retried"].map(|name| {
            let path = dir.join(name);
            std::thread::spawn(move || fs::read(path).unwrap())
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(readers.iter().all(|r| !r.is_finished()));
        fs::write(data.join("partial"), "whole").unwrap();
        fs::write(data.join("retried"), "again").unwrap();
        payload.set(Phase::Ready);
        assert_eq!(readers.map(|r| r.join().unwrap()), [b"whole", b"again"]);
        drop(lazy);
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn contents_appear_after_the_drop() {
        let tmp = std::env::temp_dir().join(format!("8zip-test-{}", std::process::id()));
        let (data, mnt) = (tmp.join("data"), tmp.join("mnt"));
        fs::create_dir_all(data.join("d")).unwrap();
        let lazy = LazyFs::mount(&mnt).unwrap();
        let payload = Payload::new(data.clone());
        let file = |p: &str, size| Item {
            path: p.into(),
            kind: Kind::File,
            size,
            mtime: SystemTime::now(),
            executable: false,
        };
        let dir = lazy.publish(
            &[file("d/sized", Some(5)), file("unsized", None), file("untouched", None), file("../escape", Some(1))],
            &payload,
        );

        assert_eq!(fs::metadata(dir.join("d/sized")).unwrap().len(), 5);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
        let start = Instant::now();
        (0..6).for_each(|_| assert_eq!(fs::metadata(dir.join("unsized")).unwrap().len(), 0));
        assert!(start.elapsed() < Duration::from_millis(400), "hover must not delay `stat`");
        assert!(fs::read(dir.join("d/sized")).is_err(), "hover must not block or extract");

        payload.set(Phase::Extracting);
        let reader = std::thread::spawn({
            let p = dir.join("d/sized");
            move || fs::read(p).unwrap()
        });
        let size = std::thread::spawn({
            let p = dir.join("unsized");
            move || fs::metadata(p).unwrap().len()
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(!reader.is_finished() && !size.is_finished());
        // GTK does this on the main thread, which also ends the extraction.
        let opened = std::thread::spawn({
            let p = dir.join("unsized");
            move || fs::OpenOptions::new().read(true).custom_flags(0o10000000 /* O_PATH */).open(p).unwrap()
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(opened.is_finished(), "opening must not wait for the extraction");
        drop(opened.join().unwrap());
        fs::write(data.join("d/sized"), "hello").unwrap();
        fs::write(data.join("unsized"), "unknown size").unwrap();
        fs::write(data.join("untouched"), "not seen").unwrap();
        payload.set(Phase::Ready);
        assert_eq!(reader.join().unwrap(), b"hello");
        assert_eq!(size.join().unwrap(), 12);
        assert_eq!(fs::read(dir.join("unsized")).unwrap(), b"unknown size");

        // Once nothing has the files open they are removed, and reading again asks for a new extraction.
        let open = fs::File::open(dir.join("d/sized")).unwrap();
        assert!(!payload.evict(Duration::ZERO), "still open");
        drop(open);
        // The kernel reports the close asynchronously.
        let evicted = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            payload.evict(Duration::ZERO)
        });
        assert!(evicted && !data.exists());
        std::thread::sleep(TTL + Duration::from_millis(100));
        assert_eq!(fs::metadata(dir.join("unsized")).unwrap().len(), 12, "the size is remembered");
        assert_eq!(fs::metadata(dir.join("untouched")).unwrap().len(), 8, "also when nothing asked for it before");
        assert_eq!(payload.phase(), Phase::Evicted, "`stat` must not extract again");
        let reader = std::thread::spawn({
            let dir = dir.clone();
            move || (fs::read(dir.join("untouched")).unwrap(), fs::read(dir.join("d/sized")).unwrap())
        });
        while payload.phase() != Phase::Extracting {
            std::thread::sleep(Duration::from_millis(5));
        }
        fs::create_dir_all(data.join("d")).unwrap();
        fs::write(data.join("d/sized"), "again").unwrap();
        fs::write(data.join("untouched"), "not seen").unwrap();
        payload.set(Phase::Ready);
        assert_eq!(reader.join().unwrap(), (b"not seen".to_vec(), b"again".to_vec()));

        let failed = Payload::new(tmp.join("failed"));
        let dir = lazy.publish(&[file("unsized", None)], &failed);
        failed.set(Phase::Failed);
        assert!(fs::metadata(dir.join("unsized")).is_err(), "a failed extraction is not an empty file");
        drop(lazy);
        fs::remove_dir_all(tmp).unwrap();
    }
}
