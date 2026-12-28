// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! What the kernel keeps of a writable mount. It asks jjfsd no more for
//! what it got, and shows nothing old after any change.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::fs::Permissions;
use std::io;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use core_vfs_fuse::AttrChanges;
use rustix::fs::AtFlags;
use rustix::fs::FallocateFlags;
use rustix::fs::RenameFlags;
use rustix::fs::StatxFlags;
use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;

use crate::checkouts::checkout;
use crate::checkouts::with_changes;
use crate::fixture::workspace_tree;
use crate::rules::send_excludes;
use crate::snapshots::attached;
use crate::snapshots::snapshot;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::can_mount;
use crate::subject::contents;
use crate::subject::freeze;
use crate::subject::stop;
use crate::subject::stop_with;
use crate::subject::within;
use crate::writable::command;
use crate::writable::start;
use crate::writing::with_an_ignored_file;

const SOON: Duration = Duration::from_secs(20);

/// Inode, mode, links, size, and the times of change.
type Shown = (u64, u16, u32, u64, i64, u32, i64, u32);

fn statx(file: impl std::os::fd::AsFd, path: &Path, how: AtFlags) -> Shown {
    let how = how | AtFlags::SYMLINK_NOFOLLOW | AtFlags::EMPTY_PATH;
    let shown = rustix::fs::statx(file, path, how, StatxFlags::BASIC_STATS).unwrap();
    (
        shown.stx_ino,
        shown.stx_mode,
        shown.stx_nlink,
        shown.stx_size,
        shown.stx_mtime.tv_sec,
        shown.stx_mtime.tv_nsec,
        shown.stx_ctime.tv_sec,
        shown.stx_ctime.tv_nsec,
    )
}

/// The mount and every name below it but `.jj`.
fn all(mount: &Path) -> Vec<PathBuf> {
    let below = contents(mount).into_keys();
    let below = below.filter(|path| !path.starts_with(mount.join(".jj")));
    std::iter::once(mount.to_owned()).chain(below).collect()
}

/// What the kernel shows of each name and open file is what jjfsd says. The
/// kernel keeps the answers for the next time.
#[track_caller]
fn nothing_is_old(after: &str, mount: &Path, open: &[&File]) {
    names_are_not_old(after, mount, open, &[]);
}

/// The same, and a name of `before` that is no longer listed is not there.
/// Returns the names that are.
#[track_caller]
fn names_are_not_old(
    after: &str,
    mount: &Path,
    open: &[&File],
    before: &[PathBuf],
) -> Vec<PathBuf> {
    let paths = all(mount);
    for gone in before.iter().filter(|path| !paths.contains(path)) {
        let found = fs::symlink_metadata(gone);
        let errno = found.map_err(|error| error.raw_os_error());
        let is_gone = matches!(errno, Err(Some(libc::ENOENT | libc::ENOTDIR)));
        assert!(is_gone, "{gone:?} after {after}: {errno:?}");
    }
    let shown = |how: AtFlags| -> Vec<(PathBuf, Shown)> {
        let named = paths
            .iter()
            .map(|path| (path.clone(), statx(rustix::fs::CWD, path, how)));
        let open = open.iter().enumerate().map(|(n, file)| {
            let name = PathBuf::from(format!("open file {n}"));
            (name, statx(file, Path::new(""), how))
        });
        named.chain(open).collect()
    };
    let kept = shown(AtFlags::STATX_SYNC_AS_STAT);
    for (kept, now) in kept.iter().zip(&shown(AtFlags::STATX_FORCE_SYNC)) {
        assert_eq!(kept, now, "after {after}");
    }
    paths
}

struct Changing {
    mount: PathBuf,
    /// Of `big`.
    file: File,
}

impl Changing {
    fn at(&self, name: &str) -> PathBuf {
        self.mount.join(name)
    }

    fn rename(&self, from: &str, to: &str, flags: RenameFlags) -> io::Result<()> {
        let cwd = rustix::fs::CWD;
        rustix::fs::renameat_with(cwd, self.at(from), cwd, self.at(to), flags)?;
        Ok(())
    }

    fn times(&self, name: &str) -> io::Result<()> {
        let times = fs::FileTimes::new()
            .set_accessed(SystemTime::UNIX_EPOCH)
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(5));
        File::open(self.at(name))?.set_times(times)
    }
}

/// The method of [`WriteOperations`] that a program's change is, what the
/// change is, and how it is made.
type Change = (&'static str, &'static str, fn(&Changing) -> io::Result<()>);

/// The other methods: a `stat` shows nothing of them. What the kernel does with
/// a lent file is in `lent.rs`.
const NO_CHANGES: [&str; 7] = [
    "flush",
    "fsync",
    "fsyncdir",
    "lend",
    "lends_files",
    "loan_unused",
    "statfs",
];

/// In an order in which each finds what it needs.
const CHANGES: &[Change] = &[
    ("open_with", "an open that truncates", |it| {
        File::create(it.at("src/lib.rs")).map(drop)
    }),
    ("create", "a new file", |it| {
        fs::write(it.at("src/new"), "new")
    }),
    ("create", "a new ignored file", |it| {
        fs::write(it.at("target/new"), "new")
    }),
    ("mknod", "mknod", |it| {
        let (kind, mode) = (rustix::fs::FileType::RegularFile, 0o644.into());
        rustix::fs::mknodat(rustix::fs::CWD, it.at("src/node"), kind, mode, 0)?;
        Ok(())
    }),
    ("write", "a write", |it| it.file.write_all_at(b"0123", 0)),
    ("write", "a write past the end", |it| {
        it.file.write_all_at(b"far", 9000)
    }),
    ("write", "an append", |it| {
        let mut file = File::options().append(true).open(it.at("src/new"))?;
        file.write_all(b" more")
    }),
    ("setattr", "a truncate", |it| it.file.set_len(3)),
    ("setattr", "a truncate to more", |it| it.file.set_len(5000)),
    ("setattr", "a chmod", |it| {
        fs::set_permissions(it.at("a.txt"), Permissions::from_mode(0o755))
    }),
    ("setattr", "a chmod of a directory", |it| {
        fs::set_permissions(it.at("src"), Permissions::from_mode(0o700))
    }),
    ("setattr", "a chmod of an ignored file", |it| {
        fs::set_permissions(it.at("target/out"), Permissions::from_mode(0o600))
    }),
    ("setattr", "a chown to the owner", |it| {
        let owner = fs::metadata(it.at("a.txt"))?;
        std::os::unix::fs::chown(it.at("a.txt"), Some(owner.uid()), Some(owner.gid()))
    }),
    ("setattr", "times", |it| it.times("a.txt")),
    ("setattr", "times of a directory", |it| it.times("src")),
    ("fallocate", "fallocate, which is refused", |it| {
        let refused = rustix::fs::fallocate(&it.file, FallocateFlags::empty(), 0, 7000);
        assert_eq!(refused, Err(rustix::io::Errno::OPNOTSUPP));
        Ok(())
    }),
    ("mkdir", "mkdir", |it| fs::create_dir(it.at("src/made"))),
    ("mkdir", "a new ignored directory", |it| {
        fs::create_dir(it.at("target/made"))
    }),
    ("symlink", "a symlink", |it| symlink("a.txt", it.at("soft"))),
    ("link", "a second link", |it| {
        fs::hard_link(it.at("target/out"), it.at("target/made/again"))
    }),
    ("link", "a third link", |it| {
        fs::hard_link(it.at("target/out"), it.at("target/third"))
    }),
    ("write", "a write through another link", |it| {
        fs::write(it.at("target/third"), "through it")
    }),
    ("rename", "a rename", |it| {
        fs::rename(it.at("src/new"), it.at("src/moved"))
    }),
    ("rename", "a rename to another directory", |it| {
        fs::rename(it.at("src/moved"), it.at("src/made/moved"))
    }),
    ("rename", "a rename onto a file", |it| {
        fs::rename(it.at("src/made/moved"), it.at("src/node"))
    }),
    ("rename", "a rename onto a link", |it| {
        fs::rename(it.at("target/new"), it.at("target/third"))
    }),
    ("rename", "a rename of a directory", |it| {
        fs::rename(it.at("src/made"), it.at("made"))
    }),
    ("rename", "an exchange", |it| {
        it.rename("a.txt", "src/lib.rs", RenameFlags::EXCHANGE)
    }),
    ("rename", "an exchange with a directory", |it| {
        it.rename("made", "src/node", RenameFlags::EXCHANGE)
    }),
    ("rename", "a rename that replaces nothing", |it| {
        it.rename("soft", "src/soft", RenameFlags::NOREPLACE)
    }),
    ("unlink", "an unlink of one of two links", |it| {
        fs::remove_file(it.at("target/made/again"))
    }),
    ("unlink", "an unlink", |it| fs::remove_file(it.at("made"))),
    ("unlink", "an unlink of an open file", |it| {
        fs::remove_file(it.at("big"))
    }),
    ("write", "a write to a file without a name", |it| {
        it.file.write_all_at(b"still", 0)
    }),
    ("rmdir", "rmdir", |it| fs::remove_dir(it.at("src/node"))),
    ("rmdir", "rmdir of an ignored directory", |it| {
        fs::remove_dir(it.at("target/made"))
    }),
];

/// The methods of [`WriteOperations`] as its source has them, so that the test
/// fails for a new one until it is in one of the lists above.
fn operations() -> BTreeSet<&'static str> {
    let source = include_str!("../../../core_vfs_fuse/src/read_write.rs");
    let (_, rest) = source.split_once("\npub trait WriteOperations").unwrap();
    let (methods, _) = rest.split_once("\n}\n").unwrap();
    methods
        .lines()
        .filter_map(|line| line.strip_prefix("    fn ")?.split_once('('))
        .map(|(name, _)| name)
        .collect()
}

#[test]
fn no_operation_leaves_old_attributes() {
    let changing = CHANGES.iter().map(|(operation, ..)| *operation);
    assert_eq!(operations(), changing.chain(NO_CHANGES).collect());
    // A new field needs a line above, too.
    let AttrChanges {
        perm: _,
        uid: _,
        gid: _,
        size: _,
        atime: _,
        mtime: _,
        ctime: _,
    } = AttrChanges::default();
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree().file("big", vec![7; 6000]));
    let place = with_an_ignored_file();
    let jjfsd = start(&place, &server);
    let mount = place.mount();
    let file = File::options()
        .read(true)
        .write(true)
        .open(mount.join("big"));
    let file = file.unwrap();
    let changing = Changing { mount, file };
    let look = |after: &str, before: &[PathBuf]| {
        names_are_not_old(after, &changing.mount, &[&changing.file], before)
    };
    let mut names = look("the start", &[]);
    for (_, what, change) in CHANGES {
        change(&changing).unwrap_or_else(|error| panic!("{what}: {error}"));
        names = look(what, &names);
    }
    drop(changing);
    stop_with(Left::Changes, &place, &mut command(&place, &server), jjfsd);
}

/// The answers to changes included. An open, a close and a listing do ask.
#[test]
fn what_a_program_knows_is_there_while_jjfsd_stands_still() {
    if !can_mount() {
        return;
    }
    let content = vec![b'x'; 300_000];
    let tree = workspace_tree()
        .file("dir/file", content.clone())
        .symlink("soft", "dir/file");
    let server = Server::new(&tree);
    let place = Place::new();
    let jjfsd = start(&place, &server);
    let mount = place.mount();
    fs::create_dir(mount.join("made")).unwrap();
    fs::write(mount.join("made/new"), "mine").unwrap();
    fs::set_permissions(mount.join("a.txt"), Permissions::from_mode(0o755)).unwrap();
    let look = move |file: &File, new: &File| {
        let mut bytes = vec![0; content.len()];
        file.read_exact_at(&mut bytes, 0).unwrap();
        assert!(bytes == content);
        let mut bytes = [0; 4];
        new.read_exact_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes, b"mine");
        let stat = |name: &str| fs::metadata(mount.join(name));
        assert_eq!(stat("soft").unwrap().len(), 300_000);
        assert_eq!(stat("made/new").unwrap().len(), 4);
        assert_eq!(stat("a.txt").unwrap().mode() & 0o777, 0o755);
        let target = fs::read_link(mount.join("soft")).unwrap();
        assert_eq!(target, Path::new("dir/file"));
        // Kept for a second only.
        let absent = stat("dir/none").unwrap_err();
        assert_eq!(absent.raw_os_error(), Some(libc::ENOENT));
    };
    let file = File::open(place.mount().join("dir/file")).unwrap();
    let new = File::open(place.mount().join("made/new")).unwrap();
    look(&file, &new);
    let process = Pid::from_child(&jjfsd);
    freeze(process);
    let (open, _) = within(SOON, move || {
        look(&file, &new);
        (file, new)
    });
    kill_process(process, Signal::CONT).unwrap();
    drop(open);
    stop_with(Left::Changes, &place, &mut command(&place, &server), jjfsd);
}

fn reads(server: &Server) -> usize {
    let seen = server.daemon.fake.seen();
    seen.iter()
        .filter(|it| it.starts_with("read_file "))
        .count()
}

/// Nothing is replaced then, so the kernel has nothing to forget.
#[test]
fn a_file_that_is_committed_as_it_is_keeps_its_pages() {
    if !can_mount() {
        return;
    }
    let base = workspace_tree().file("other", "not changed");
    let mut server = Server::new(&base);
    let place = Place::new();
    let jjfsd = start(&place, &server);
    let mut session = attached(&mut server);
    let at = |name: &str| place.mount().join(name);
    let written = vec![b'w'; 200_000];
    fs::write(at("a.txt"), &written).unwrap();
    assert_eq!(fs::read(at("other")).unwrap(), b"not changed");
    assert!(fs::read(at("a.txt")).unwrap() == written);
    let taken = snapshot(&server, &mut session).unwrap();
    let root = with_changes(&server, &base, &taken).load(&server.daemon.fake);
    let keep = Some(taken.snapshot_gen);
    checkout(&server, &mut session, &root, keep, &[]).unwrap();
    let before = reads(&server);
    assert!(fs::read(at("a.txt")).unwrap() == written);
    assert_eq!(fs::read(at("other")).unwrap(), b"not changed");
    assert_eq!(reads(&server), before, "{:?}", server.daemon.fake.seen());
    stop(jjfsd);
}

/// Programs look at a directory while others change it, so many an answer is
/// old when it arrives.
#[test]
fn a_directory_shows_nothing_old_after_many_changes_at_once() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let jjfsd = start(&place, &server);
    let dir = place.mount().join("src");
    let make_some = |thread: usize| {
        for n in 0..20 {
            let name = dir.join(format!("{thread}-{n}"));
            fs::create_dir(&name).unwrap();
            if n % 2 == 0 {
                fs::remove_dir(&name).unwrap();
            }
        }
    };
    for round in 0..10 {
        let done = &AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        fs::metadata(&dir).unwrap();
                    }
                });
            }
            let changing = [0, 1, 2, 3].map(|n| scope.spawn(move || make_some(n)));
            let ended = changing.map(|thread| thread.join());
            // Before a panic, or the others never end.
            done.store(true, Ordering::Relaxed);
            for ended in ended {
                ended.unwrap();
            }
        });
        nothing_is_old(&format!("round {round}"), &place.mount(), &[]);
        for (thread, n) in (0..4).flat_map(|it| (1..20).step_by(2).map(move |n| (it, n))) {
            fs::remove_dir(dir.join(format!("{thread}-{n}"))).unwrap();
        }
    }
    // Nothing is left of all that, or empty directories are.
    stop(jjfsd);
}

/// The kernel had all there was before the checkout.
#[test]
fn a_checkout_leaves_nothing_old() {
    if !can_mount() {
        return;
    }
    let base = workspace_tree()
        .file("content", "old")
        .file("longer", "old")
        .file("mode", "same")
        .file("goes", "gone")
        .file("kind", "a file")
        .file("deep/er/f", "deep")
        .symlink("soft", "content");
    let mut server = Server::new(&base);
    let place = Place::new();
    let jjfsd = start(&place, &server);
    let mut session = attached(&mut server);
    let at = |name: &str| place.mount().join(name);
    let read = |file: &File| {
        let mut bytes = [0; 100];
        let read = file.read_at(&mut bytes, 0).unwrap();
        String::from_utf8_lossy(&bytes[..read]).into_owned()
    };
    let open = ["content", "longer", "goes"].map(|name| File::open(at(name)).unwrap());
    assert_eq!(open.each_ref().map(read), ["old", "old", "gone"]);
    nothing_is_old("the start", &place.mount(), &[]);
    fs::metadata(at("comes")).unwrap_err();

    let other = base
        .without("content")
        .file("content", "new")
        .without("longer")
        .file("longer", "new and longer")
        .without("mode")
        .executable("mode", "same")
        .without("goes")
        .without("kind")
        .file("kind/now", "a directory")
        .without("deep")
        .without("soft")
        .symlink("soft", "longer")
        .file("comes", "here");
    let root = other.load(&server.daemon.fake);
    checkout(&server, &mut session, &root, None, &[]).unwrap();
    // At once: an absent name is forgotten after a second anyway.
    assert_eq!(fs::read(at("comes")).unwrap(), b"here");
    assert_eq!(open.each_ref().map(read), ["new", "new and longer", "gone"]);
    assert_eq!(open[1].metadata().unwrap().len(), 14);
    assert_eq!(fs::read_link(at("soft")).unwrap(), Path::new("longer"));
    assert_eq!(fs::read(at("soft")).unwrap(), b"new and longer");
    assert_eq!(fs::metadata(at("mode")).unwrap().mode() & 0o111, 0o111);
    assert_eq!(fs::read(at("kind/now")).unwrap(), b"a directory");
    for gone in ["goes", "deep/er/f", "deep"] {
        let error = fs::metadata(at(gone)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOENT), "{gone}");
    }
    nothing_is_old("the checkout", &place.mount(), &[&open[0], &open[1]]);
    let shown = || -> BTreeMap<_, _> {
        let shown = contents(&place.mount()).into_iter();
        shown
            .filter(|(path, _)| !path.starts_with(at(".jj")))
            .map(|(path, (bytes, _))| (path, bytes))
            .collect()
    };
    let kept = shown();
    drop(open);
    stop(jjfsd);
    // The kernel has nothing of this one.
    let jjfsd = start(&place, &server);
    assert!(shown() == kept);
    stop(jjfsd);
}

/// They decide what a snapshot takes, and nothing that a program sees.
#[test]
fn new_settings_cost_the_kernel_nothing() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&workspace_tree());
    let place = Place::new();
    let jjfsd = start(&place, &server);
    let mut session = attached(&mut server);
    let path = place.mount().join("a.txt");
    let file = File::open(&path).unwrap();
    let look = move |file: &File| {
        let mut bytes = [0; 5];
        file.read_exact_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes, b"alpha");
        assert_eq!(fs::metadata(&path).unwrap().len(), 5);
    };
    look(&file);
    fs::write(place.mount().join("new"), "new").unwrap();
    send_excludes(&session, "a.txt\nnew\n");
    // They are there once the snapshot goes by them.
    let taken = snapshot(&server, &mut session).unwrap();
    assert!(taken.entries.is_empty(), "{taken:?}");
    nothing_is_old("new settings", &place.mount(), &[&file]);
    let process = Pid::from_child(&jjfsd);
    freeze(process);
    let (file, _) = within(SOON, move || {
        look(&file);
        file
    });
    kill_process(process, Signal::CONT).unwrap();
    drop(file);
    // Only an ignored file is left.
    stop(jjfsd);
}

/// Writes `LOST` to the start of the large file at `path`, which has all `o`,
/// and is refused, as jj-daemon does not send the rest of it.
fn refused_write(server: &Server, path: &Path, reads: bool) -> File {
    // Otherwise 20 MiB take over 20 s.
    *server.daemon.fake.read_chunk.lock().unwrap() = Some(64 << 10);
    let writer = File::options().read(reads).write(true).open(path).unwrap();
    assert_eq!(&start_of(path).unwrap(), b"oooo");
    let status = &server.daemon.fake.read_file_status;
    *status.lock().unwrap() = Some(tonic::Code::Unavailable);
    let refused = writer.write_all_at(b"LOST", 0).unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::EIO), "{path:?}");
    *status.lock().unwrap() = None;
    writer
}

fn start_of(path: &Path) -> io::Result<[u8; 4]> {
    let mut bytes = [0; 4];
    File::open(path)?.read_exact_at(&mut bytes, 0)?;
    Ok(bytes)
}

/// The kernel hears of a refused write from another thread, and a failure to
/// read from jj-daemon stands for a second.
fn wait_for(path: &Path, expected: &[u8; 4]) {
    let deadline = Instant::now() + SOON;
    while start_of(path).ok().as_ref() != Some(expected) {
        assert!(Instant::now() < deadline, "{path:?}: {:?}", start_of(path));
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn large(byte: u8) -> Vec<u8> {
    vec![byte; 20 << 20]
}

/// Linux 7.3 keeps the page with the bytes that it could not write. Whoever
/// reads the file must not see them for long. While the file is open for
/// reading and writing, a program may have stored something in the page through
/// a mapping, so then it is dropped at the end of that.
#[test]
fn a_refused_write_does_not_stay_visible() {
    if !can_mount() {
        return;
    }
    let tree = workspace_tree()
        .file("one", large(b'o'))
        .file("two", large(b'o'));
    let server = Server::new(&tree);
    let place = Place::new();
    let jjfsd = start(&place, &server);
    let [one, two] = ["one", "two"].map(|name| place.mount().join(name));
    let writer = refused_write(&server, &one, false);
    wait_for(&one, b"oooo");
    drop(writer);
    drop(refused_write(&server, &two, true));
    wait_for(&two, b"oooo");
    stop(jjfsd);
}

/// A database, say, never closes its file.
#[test]
fn a_checkout_replaces_a_refused_write_although_the_file_stays_open() {
    if !can_mount() {
        return;
    }
    let base = workspace_tree().file("large", large(b'o'));
    let mut server = Server::new(&base);
    let place = Place::new();
    let jjfsd = start(&place, &server);
    let mut session = attached(&mut server);
    let path = place.mount().join("large");
    let writer = refused_write(&server, &path, true);
    let next = base.without("large").file("large", large(b'n'));
    let root = next.load(&server.daemon.fake);
    // It does not begin while the failure to read the file stands.
    let deadline = Instant::now() + SOON;
    while let Err(error) = checkout(&server, &mut session, &root, None, &[]) {
        assert!(Instant::now() < deadline, "{error:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
    wait_for(&path, b"nnnn");
    let mut bytes = [0; 4];
    writer.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"nnnn");
    drop(writer);
    stop(jjfsd);
}
