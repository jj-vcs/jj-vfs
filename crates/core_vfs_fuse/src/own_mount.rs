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

//! Which mount belongs to a session, and the end of one that outlived its
//! connection. Every unmount asks here first, since it goes by path.
//!
//! fuser does not unmount if the connection is dead. It cannot tell an abort,
//! after which the mount is still in the tree, from an unmount from outside,
//! after which another mount may be at the same path.
//!
//! * **Whose mount it is** shows in the ID that the kernel never uses again
//!   (`STATX_MNT_ID_UNIQUE`, Linux 6.8). The ID and the device number in
//!   `/proc/self/mountinfo` go to the next mount as soon as ours is gone.
//! * **At the setup** someone may mount at our path before we look. Linux 6.16
//!   and later show the device number of our connection in `/proc/self/fdinfo`,
//!   so a mount with another number is not taken for ours. Without that number
//!   it is.
//! * **On an older kernel**, if those reused numbers match: while our
//!   connection lives, nobody else can have them. After it, ours is dead, so a
//!   mount that answers is not ours, and a dead one is removed. That could be a
//!   dead mount of someone else, which is of no use to them either.
//! * **When in doubt it stays**, and the error says so: if a mount on an older
//!   kernel gives no answer, and if ours is not on top at its path. A mount
//!   with our numbers at a place that we cannot look at is ours while our
//!   connection lives. After it, nobody can tell, and it stays without an
//!   error.
//! * **Asking who it is does not reach the file system.** Only that question to
//!   an older kernel's mount does, on a thread of its own with a deadline.
//! * **Taking the mount out of the tree has a deadline**, also while another
//!   FUSE mount hangs. A helper that comes too late does nothing (see
//!   [`run_helper`]). The programs that still use the mount are waited for
//!   without one (see [`Session::unmount`](crate::Session::unmount)).
//! * **What remains:** the kernel unmounts by path. If someone unmounts ours
//!   and mounts something else between the last look and the unmount, theirs
//!   goes. That is a moment, but up to [`HELPER_WAIT`], 10 s, if fusermount
//!   itself stalls after it was let go.
//! * **Without `/proc`** ours is still removed if it is on top at its path. If
//!   it is not, and we did not remove it, it could be hidden: that is an error.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::io::Read as _;
use std::io::Write as _;
use std::os::fd::AsFd as _;
use std::os::fd::AsRawFd as _;
use std::os::fd::BorrowedFd;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use rustix::event::PollFd;
use rustix::event::PollFlags;
use rustix::event::Timespec;
use rustix::event::poll;
use rustix::fs::AtFlags;
use rustix::fs::CWD;
use rustix::fs::Mode;
use rustix::fs::OFlags;
use rustix::fs::StatxFlags;
use rustix::fs::open;
use rustix::fs::statx;
use rustix::io::Errno;
use rustix::mount::UnmountFlags;
use rustix::mount::unmount;

/// `STATX_MNT_ID_UNIQUE`, which rustix does not name yet.
const UNIQUE_ID: StatxFlags = StatxFlags::from_bits_retain(0x4000);

/// The unit tests see what a kernel before 6.8 shows, and the tests of
/// `tests/dead_mount.rs` run among them once more.
const HAS_UNIQUE_ID: bool = !cfg!(test);

/// How long the helper may take to start and to unmount.
const HELPER_WAIT: Duration = Duration::from_secs(10);

/// How long a helper may take to end once it is killed.
const KILL_WAIT: Duration = Duration::from_secs(1);

/// How long a mount may take to show that it is alive.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

const MOUNTS: &str = "/proc/self/mountinfo";

/// The numbers of the mount that is on top at a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MountId {
    /// Only while the mount is in the tree, with `device`.
    id: u64,
    device: (u32, u32),
    /// For good, if the kernel has it.
    unique: Option<u64>,
}

/// One answer to the question which mount is on top at a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Look {
    /// Of the kind that was asked for, if the kernel has it.
    id: Option<u64>,
    device: (u32, u32),
}

/// How often [`MountId::from_looks`] starts again.
const LOOKS: usize = 10;

impl MountId {
    fn at(path: &Path) -> io::Result<Self> {
        // This asks the file system nothing. While it is open, the mount is in
        // use, so an unmount that is not lazy fails for that moment.
        let pinned = open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty());
        Self::of_pinned(path, pinned)
    }

    /// The mount that `pinned` is on, which was just opened at `path`. Without
    /// a free descriptor it is the one at the path: a stop must work then, too.
    fn of_pinned(path: &Path, pinned: rustix::io::Result<OwnedFd>) -> io::Result<Self> {
        let pinned = match pinned {
            Err(Errno::MFILE | Errno::NFILE) => None,
            pinned => Some(pinned?),
        };
        let found = Self::from_looks(|kind| {
            // Answered from the kernel's memory, also if the mount is dead.
            let how = AtFlags::STATX_DONT_SYNC | AtFlags::NO_AUTOMOUNT;
            let found = match &pinned {
                Some(mount) => statx(mount, "", how | AtFlags::EMPTY_PATH, kind)?,
                None => statx(CWD, path, how, kind)?,
            };
            let has_it = StatxFlags::from_bits_retain(found.stx_mask).contains(kind);
            Ok(Look {
                id: has_it.then_some(found.stx_mnt_id),
                device: (found.stx_dev_major, found.stx_dev_minor),
            })
        })?;
        Ok(Self {
            unique: found.unique.filter(|_| HAS_UNIQUE_ID),
            ..found
        })
    }

    /// The kernel gives one ID or the other, so it takes two looks. By path,
    /// another mount can come in between, and go again. So the unique ID is
    /// asked for before and after, and all three have to see one device number,
    /// which two mounts share only if they are of one file system.
    fn from_looks(mut look: impl FnMut(StatxFlags) -> io::Result<Look>) -> io::Result<Self> {
        for _ in 0..LOOKS {
            let before = look(UNIQUE_ID)?;
            let reused = look(StatxFlags::MNT_ID)?;
            if before.id.is_some() && (reused.device != before.device || look(UNIQUE_ID)? != before)
            {
                continue;
            }
            return Ok(Self {
                // Linux before 5.8 has none. No mount has the ID 0.
                id: reused.id.unwrap_or(0),
                device: reused.device,
                unique: before.id,
            });
        }
        Err(io::Error::other("the mount at the path keeps changing"))
    }

    /// Whether this is the mount `other`. None if the kernel cannot tell.
    fn is(&self, other: &Self) -> Option<bool> {
        match (self.unique, other.unique) {
            (Some(one), Some(other)) => Some(one == other),
            _ if (self.id, self.device) != (other.id, other.device) => Some(false),
            _ => None,
        }
    }

    /// What to remember as our mount, if this one was found at its path right
    /// after it was made. Someone may have mounted there in between. `device`
    /// is the number of our connection, if the kernel says it, and `alive`
    /// whether the connection still was after the look.
    fn or_ours(
        self,
        device: Option<(u32, u32)>,
        alive: bool,
        mounts: impl FnOnce() -> io::Result<Vec<u8>>,
    ) -> io::Result<Self> {
        match device {
            Some(device) if device != self.device => Ok(Self {
                // No mount has the ID 0, so nothing matches one that is gone.
                id: id_of(&mounts()?, device).unwrap_or(0),
                device,
                unique: None,
            }),
            // The number of a dead connection may be someone else's by now.
            _ if !alive => Ok(Self {
                unique: None,
                ..self
            }),
            _ => Ok(self),
        }
    }
}

/// The connection of a session to the kernel. Its numbers belong to nobody else
/// while it lives.
#[derive(Clone, Debug)]
pub(crate) struct Connection(Weak<OwnedFd>);

impl Connection {
    /// `device` is the `/dev/fuse` descriptor of the session.
    ///
    /// Whoever serves the session keeps the first value until it stops. The
    /// kernel ends a connection when its last descriptor is closed. One that
    /// lived on here would leave programs waiting for a session that failed.
    pub(crate) fn new(device: BorrowedFd<'_>) -> io::Result<(Arc<OwnedFd>, Self)> {
        let device = Arc::new(device.try_clone_to_owned()?);
        let connection = Self(Arc::downgrade(&device));
        Ok((device, connection))
    }

    /// False once it was unmounted and the last user is gone, or aborted, or
    /// if nobody serves it any more.
    pub(crate) fn is_alive(&self) -> bool {
        let Some(device) = self.0.upgrade() else {
            return false;
        };
        let mut device = [PollFd::new(&*device, PollFlags::empty())];
        let now = Timespec::default();
        // The kernel reports `POLLERR` for a dead connection only. If it cannot
        // be asked, nothing is said about the mount, which then counts as dead:
        // a live one is left alone.
        let asked = rustix::io::retry_on_intr(|| poll(&mut device, Some(&now)));
        asked.is_ok() && !device[0].revents().contains(PollFlags::ERR)
    }

    /// The device number of the mount, which Linux 6.16 and later show for
    /// the descriptor. None if this one does not, or without `/proc`.
    fn device_number(&self) -> Option<(u32, u32)> {
        let device = self.0.upgrade()?;
        let info = format!("/proc/self/fdinfo/{}", device.as_raw_fd());
        let info = fs::read_to_string(info).ok()?;
        let number = info
            .lines()
            .find_map(|line| line.strip_prefix("fuse_connection:"))?;
        // The major number is 0, as for every file system without a disk.
        Some((0, number.trim().parse().ok()?))
    }
}

/// Ends the connection of a mount, however many programs use it. It has the
/// number that the mount had when it was made: nothing is looked up by path.
///
/// Linux before 6.16 does not say which number is ours, so that one was found
/// at the path. If another mount is there too, it may be the number of that
/// one, whose programs an abort would hit.
#[derive(Clone, Debug)]
pub(crate) struct Abort {
    pub(crate) number: u32,
    is_certain: bool,
    connection: Connection,
}

impl Abort {
    /// Only the user who mounted may write to it.
    pub(crate) fn path(&self) -> PathBuf {
        let number = match self.is_certain {
            true => self.number.to_string(),
            false => "<number of the mount>".to_owned(),
        };
        PathBuf::from(format!("/sys/fs/fuse/connections/{number}/abort"))
    }

    pub(crate) fn abort(&self) -> io::Result<()> {
        // Someone else can have the number once ours is dead.
        if !self.connection.is_alive() {
            return Ok(());
        }
        if !self.is_certain {
            return Err(io::Error::other(
                "there are several mounts at the path, and this kernel does not say which is ours",
            ));
        }
        // Not `fs::write`, which would make the file if it were not there.
        let mut file = fs::OpenOptions::new().write(true).open(self.path())?;
        file.write_all(b"1")
    }
}

/// What a look says about our mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Whereabouts {
    /// An unmount by path meets it.
    OnTop,
    /// Still in the tree, but not on top at its path.
    Hidden,
    Gone,
    /// Our connection is dead, and a mount that cannot be looked at has the
    /// numbers ours had. It may be someone else's by now.
    Unknown,
}

impl Whereabouts {
    /// Whether an unmount by path meets our mount.
    fn is_on_top(self) -> io::Result<bool> {
        match self {
            Self::OnTop => Ok(true),
            Self::Hidden => Err(hidden()),
            Self::Gone | Self::Unknown => Ok(false),
        }
    }
}

pub(crate) fn hidden() -> io::Error {
    io::Error::other("another mount covers it, or a directory above it was renamed")
}

/// The mount of a session.
#[derive(Clone, Debug)]
pub(crate) struct OwnMount {
    path: PathBuf,
    id: MountId,
    connection: Connection,
}

impl OwnMount {
    /// The mount that `session` just made at `path`. See [`Connection::new`]
    /// for the descriptor.
    pub(crate) fn of<F: fuser::Filesystem>(
        session: &mut fuser::Session<F>,
        path: PathBuf,
    ) -> io::Result<(Arc<OwnedFd>, Self)> {
        let (device, connection) = Connection::new(session.as_fd())?;
        Ok((device, Self::new(path, connection)?))
    }

    /// The mount that was just made at `path`, which must be absolute.
    pub(crate) fn new(path: PathBuf, connection: Connection) -> io::Result<Self> {
        let found = MountId::at(&path)?;
        let id = found.or_ours(connection.device_number(), connection.is_alive(), || {
            fs::read(MOUNTS)
        })?;
        Ok(Self {
            path,
            id,
            connection,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn abort(&self) -> Abort {
        let device = self.id.device;
        let is_certain = match self.connection.device_number() {
            Some(ours) => ours == device,
            None => fs::read(MOUNTS).is_ok_and(|mounts| is_alone(&mounts, device)),
        };
        Abort {
            number: device.1,
            is_certain,
            connection: self.connection.clone(),
        }
    }

    /// Takes the mount out of the tree if it is still there. Lazily, so nobody
    /// who uses it can stop this.
    pub(crate) fn remove(&self) -> io::Result<()> {
        if !self.is_on_top()? {
            return Ok(());
        }
        tracing::warn!(path = %self.path.display(), "removing the mount of a dead connection");
        let refused = self.take_out().err();
        // Someone else may have been faster.
        if self.whereabouts(refused.is_none())?.is_on_top()? {
            return Err(refused.unwrap_or_else(|| io::Error::other("it is still there")));
        }
        Ok(())
    }

    /// Unmounts what is at the path, lazily. Ask first whether that is ours.
    pub(crate) fn take_out(&self) -> io::Result<()> {
        match unmount(&self.path, UnmountFlags::DETACH) {
            // Without privileges the kernel refuses, and the helper has them.
            Err(rustix::io::Errno::PERM) => run_helper(self),
            result => result.map_err(io::Error::from),
        }
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Whether an unmount by path meets our mount. False if it is gone, or if
    /// nobody can tell.
    pub(crate) fn is_on_top(&self) -> io::Result<bool> {
        self.whereabouts(false)?.is_on_top()
    }

    /// Where our mount is. `unmounted` says that [`Self::take_out`] succeeded.
    /// If ours is not at its path any more then, it is gone, also if there is
    /// no `/proc` to show it.
    pub(crate) fn whereabouts(&self, unmounted: bool) -> io::Result<Whereabouts> {
        let top = match MountId::at(&self.path) {
            Ok(top) => Some(top),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(top) = &top
            && self.is_ours(&self.path, top)?
        {
            return Ok(Whereabouts::OnTop);
        }
        let mounts = match fs::read(MOUNTS) {
            Err(_) if unmounted => return Ok(Whereabouts::Gone),
            mounts => mounts?,
        };
        let ask = |path: &Path| self.is_ours(path, &MountId::at(path)?);
        Ok(self.elsewhere(&mounts, top, ask))
    }

    /// Whether `found`, the mount on top at `path`, is ours.
    fn is_ours(&self, path: &Path, found: &MountId) -> io::Result<bool> {
        match found.is(&self.id) {
            Some(known) => Ok(known),
            // Asked after the look, so nobody else had the numbers then.
            None if self.connection.is_alive() => Ok(true),
            None => is_dead(path),
        }
    }

    /// Where `mounts` has our mount, if `top` is at its path and is not ours.
    /// `ask` says whether the one on top at another path is.
    fn elsewhere(
        &self,
        mounts: &[u8],
        top: Option<MountId>,
        ask: impl Fn(&Path) -> io::Result<bool>,
    ) -> Whereabouts {
        if top.is_some_and(|top| top.id == self.id.id) {
            // It got our number, so ours is gone.
            return Whereabouts::Gone;
        }
        let mut found = Whereabouts::Gone;
        for path in places(mounts, &self.id) {
            // `top` covers one here, so it cannot be asked and counts as ours.
            let ours = path == self.path
                || match ask(&path) {
                    Ok(ours) => ours,
                    // It is in the way of a look, or in another user's
                    // directory. Nobody else has our numbers while we live.
                    Err(_) if self.connection.is_alive() => true,
                    Err(error) => {
                        tracing::warn!(
                            path = %path.display(), %error,
                            "cannot look at a mount that has the numbers of an earlier one",
                        );
                        found = Whereabouts::Unknown;
                        false
                    }
                };
            if ours {
                return Whereabouts::Hidden;
            }
        }
        found
    }
}

/// Whether the connection of the mount at `path` has ended. Asks its file
/// system, so on a thread that may stay behind if there is no answer.
fn is_dead(path: &Path) -> io::Result<bool> {
    let (done, answer) = mpsc::channel();
    let path = path.to_owned();
    std::thread::Builder::new()
        .name("fuse-is-dead".to_owned())
        .spawn(move || {
            let how = AtFlags::STATX_FORCE_SYNC | AtFlags::NO_AUTOMOUNT;
            let _ = done.send(statx(CWD, &path, how, StatxFlags::BASIC_STATS));
        })?;
    match answer.recv_timeout(ANSWER_WAIT) {
        Ok(Ok(_)) => Ok(false),
        Ok(Err(rustix::io::Errno::NOTCONN)) => Ok(true),
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "a mount with the same numbers does not answer, and only Linux 6.8 and later tell \
             whether it is the same",
        )),
    }
}

/// The ID of the first mount in `mountinfo` with the number `device`.
fn id_of(mountinfo: &[u8], device: (u32, u32)) -> Option<u64> {
    let device = format!("{}:{}", device.0, device.1);
    mountinfo.split(|byte| *byte == b'\n').find_map(|line| {
        // ID, parent, device.
        let mut fields = line.splitn(4, |byte| *byte == b' ');
        let id = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
        (fields.nth(1)? == device.as_bytes()).then_some(id)
    })
}

/// Whether the mount with the number `device` is in `mountinfo`, and no other
/// one at the same path that could be ours. Only a FUSE mount could: the
/// directory below a mount can be a mount point of its own.
fn is_alone(mountinfo: &[u8], device: (u32, u32)) -> bool {
    let device = format!("{}:{}", device.0, device.1);
    let mounts = || {
        mountinfo.split(|byte| *byte == b'\n').filter_map(|line| {
            // ID, parent, device, root, mount point.
            let mut fields = line.split(|byte| *byte == b' ').skip(2);
            let (of, place) = (fields.next()?, fields.nth(1)?);
            // Then options, how many are there varies, a dash and the type.
            let kind = fields.skip_while(|field| *field != b"-").nth(1)?;
            Some((of, place, kind == b"fuse" || kind.starts_with(b"fuse.")))
        })
    };
    let ours = |of: &[u8]| of == device.as_bytes();
    let mut places = mounts().filter(|(of, ..)| ours(of)).peekable();
    places.peek().is_some()
        && places.all(|(_, place, _)| {
            mounts().all(|(of, other, is_fuse)| ours(of) || !is_fuse || other != place)
        })
}

/// Where `mountinfo` has mounts with the numbers of `id`.
fn places(mountinfo: &[u8], id: &MountId) -> Vec<PathBuf> {
    let (mount, device) = (
        id.id.to_string(),
        format!("{}:{}", id.device.0, id.device.1),
    );
    let mut places = Vec::new();
    for line in mountinfo.split(|byte| *byte == b'\n') {
        // ID, parent, device, root, mount point.
        let fields: Vec<_> = line.splitn(6, |byte| *byte == b' ').collect();
        if let [id, _, dev, _, path, ..] = fields[..]
            && id == mount.as_bytes()
            && dev == device.as_bytes()
        {
            places.push(PathBuf::from(OsString::from_vec(unescape(path))));
        }
    }
    places
}

/// Blanks, newlines and backslashes are in octal there, as `\040`.
fn unescape(path: &[u8]) -> Vec<u8> {
    let mut plain = Vec::with_capacity(path.len());
    let mut rest = path;
    while let Some((&first, after)) = rest.split_first() {
        rest = after;
        let octal = after
            .get(..3)
            .filter(|_| first == b'\\')
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        plain.push(octal.unwrap_or(first));
        if octal.is_some() {
            rest = after.get(3..).unwrap_or_default();
        }
    }
    plain
}

/// The unmount helpers, in the order in which fuser looks for them.
/// `chosen`, the value of `FUSERMOUNT_PATH`, is the only one if it is set.
fn helpers(chosen: Option<OsString>) -> Vec<OsString> {
    if let Some(chosen) = chosen {
        return vec![chosen];
    }
    let known = ["fusermount3", "fusermount", "mount_fusefs"];
    let in_sbin = known.iter().map(|name| format!("/sbin/{name}"));
    let in_bin = known[..2].iter().map(|name| format!("/bin/{name}"));
    let on_path = known.iter().map(|name| (*name).to_owned());
    on_path
        .chain(in_sbin)
        .chain(in_bin)
        .map(OsString::from)
        .collect()
}

/// Unmounts `mount` through the first helper that there is.
///
/// Starting one can take as long as another file system wants: the new process
/// has copies of our descriptors, and closing one that is on a FUSE mount waits
/// for that mount. So this happens on a thread that may stay behind. A process
/// that comes too late must not unmount, since someone else's mount can be at
/// the path by then. That is why a shell starts first. It says when it runs,
/// and becomes the helper only when it is told to, which is not after the
/// deadline.
fn run_helper(mount: &OwnMount) -> io::Result<()> {
    let deadline = Instant::now() + HELPER_WAIT;
    for name in helpers(std::env::var_os("FUSERMOUNT_PATH")) {
        let (done, answer) = mpsc::channel();
        let mount = mount.clone();
        std::thread::Builder::new()
            .name("fuse-unmount".to_owned())
            .spawn(move || done.send(run_one_helper(&name, &mount, deadline)))?;
        // At the deadline the thread kills a helper that it let go.
        let left = deadline.saturating_duration_since(Instant::now()) + KILL_WAIT;
        let ran = answer.recv_timeout(left);
        match ran.unwrap_or_else(|_| Err(no_answer()))? {
            // The next one, like fuser.
            Ran::NotThere => {}
            Ran::Done => return Ok(()),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no fusermount3 found (FUSERMOUNT_PATH can name one)",
    ))
}

fn no_answer() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "fusermount does not answer")
}

#[derive(Debug)]
enum Ran {
    Done,
    NotThere,
}

/// Starts `shell`, which becomes the helper `name` once it reads a line.
fn start_shell(shell: &str, name: &OsStr, path: &Path) -> io::Result<Child> {
    Command::new(shell)
        .args(["-c", "echo && read -r go && exec \"$@\" >/dev/null", "sh"])
        .arg(name)
        .args(["-u", "-z", "-q", "--"])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| {
            // Or it reads as if fusermount or the mount were missing.
            let text = format!("cannot start {shell}, which starts fusermount: {error}");
            io::Error::new(error.kind(), text)
        })
}

fn run_one_helper(name: &OsStr, mount: &OwnMount, deadline: Instant) -> io::Result<Ran> {
    let mut helper = start_shell("/bin/sh", name, &mount.path)?;
    // Dropped without a word, it ends the shell.
    let tell = helper.stdin.take();
    // This is what can take long, and not `spawn`. If the shell fails instead,
    // its exit status says so.
    if let Some(mut runs) = helper.stdout.take() {
        let _ = runs.read(&mut [0]);
    }
    let ours = mount.is_on_top();
    let give = matches!(ours, Ok(true)) && Instant::now() < deadline;
    if give {
        let _ = tell.map(|mut tell| tell.write_all(b"go\n"));
    } else {
        drop(tell);
    }
    if !give {
        helper.wait()?;
        return match ours? {
            true => Err(no_answer()),
            false => Ok(Ran::Done),
        };
    }
    loop {
        // First, so that a helper let go at the last moment has one to finish.
        std::thread::sleep(Duration::from_millis(5));
        if let Some(status) = helper.try_wait()? {
            return match status.code() {
                Some(0) => Ok(Ran::Done),
                // What a shell says if it cannot run a command.
                Some(126 | 127) => Ok(Ran::NotThere),
                _ => Err(io::Error::other(format!("fusermount failed: {status}"))),
            };
        }
        if Instant::now() >= deadline {
            helper.kill()?;
            helper.wait()?;
            return Err(no_answer());
        }
    }
}

#[cfg(test)]
#[path = "tests/own_mount_test.rs"]
mod own_mount_test;

/// What the tests of a mount in the tree see on a kernel before 6.8.
#[cfg(test)]
#[expect(clippy::use_debug, reason = "tests print")]
#[path = "../tests/dead_mount.rs"]
pub(crate) mod on_an_older_kernel;
