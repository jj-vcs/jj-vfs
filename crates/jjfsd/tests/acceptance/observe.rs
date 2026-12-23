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

//! What a scenario reads from a mount: only values a user of the mount can
//! see, so that two implementations can be compared on them.
//!
//! [`walk`] and [`Node`] give values that are the same in every run (kind,
//! permission bits, bytes, symlink targets, names). [`Identity`] is the inode
//! number, which differs between runs: compare identities only with each
//! other, within one run.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

/// What is at a path, as `lstat`, `read` and `readlink` see it.
#[derive(Clone, PartialEq, Eq)]
pub enum Node {
    /// A directory and its permission bits.
    Dir { perm: u32 },
    /// A regular file, its permission bits and bytes.
    File { perm: u32, bytes: Vec<u8> },
    /// A symlink and its target.
    Symlink { target: String },
}

/// Readable in a failed check: bytes as escaped text, and of a long file only
/// its start, with a checksum that differs when other bytes do.
impl std::fmt::Debug for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const SHOWN: usize = 200;
        match self {
            Self::Dir { perm } => write!(f, "Dir({perm:04o})"),
            Self::File { perm, bytes } if bytes.len() <= SHOWN => {
                write!(f, "File({perm:04o}, \"{}\")", bytes.escape_ascii())
            }
            Self::File { perm, bytes } => write!(
                f,
                "File({perm:04o}, {} bytes, checksum {:016x}, \"{}\"...)",
                bytes.len(),
                checksum(bytes),
                bytes[..SHOWN].escape_ascii()
            ),
            Self::Symlink { target } => write!(f, "Symlink({target:?})"),
        }
    }
}

/// FNV-1a, the same in every run.
fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |sum, byte| {
        (sum ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3)
    })
}

impl Node {
    pub fn dir(perm: u32) -> Self {
        Self::Dir { perm }
    }

    pub fn file(perm: u32, bytes: impl Into<Vec<u8>>) -> Self {
        Self::File {
            perm,
            bytes: bytes.into(),
        }
    }

    pub fn symlink(target: &str) -> Self {
        Self::Symlink {
            target: target.to_owned(),
        }
    }
}

/// The repository's `.jj` marker at the mount's root. [`walk`] leaves it
/// out: its contents name the mount, which differs between runs.
pub const MARKER: &str = ".jj";

/// Every path below `root` (relative, `/`-separated) with what is there,
/// but the marker. A directory's entries come from `readdir`, so a name
/// `readdir` misses is missing here too.
pub fn walk(root: &Path) -> io::Result<BTreeMap<String, Node>> {
    let mut found = BTreeMap::new();
    walk_into(root, "", &mut found)?;
    Ok(found)
}

fn walk_into(dir: &Path, prefix: &str, found: &mut BTreeMap<String, Node>) -> io::Result<()> {
    let mut names = names(dir)?;
    names.sort();
    for name in names {
        if prefix.is_empty() && name == MARKER {
            continue;
        }
        let relative = format!("{prefix}{}", exact_text(&name));
        let path = dir.join(&name);
        let node = node(&path)?;
        let is_dir = matches!(node, Node::Dir { .. });
        found.insert(relative.clone(), node);
        if is_dir {
            walk_into(&path, &format!("{relative}/"), found)?;
        }
    }
    Ok(())
}

/// What is at `path`, without following a symlink there.
pub fn node(path: &Path) -> io::Result<Node> {
    let metadata = fs::symlink_metadata(path)?;
    let perm = metadata.mode() & 0o7777;
    let kind = metadata.file_type();
    if kind.is_dir() {
        Ok(Node::Dir { perm })
    } else if kind.is_symlink() {
        let target = fs::read_link(path)?;
        Ok(Node::Symlink {
            target: exact_text(target.as_os_str()),
        })
    } else if kind.is_file() {
        Ok(Node::File {
            perm,
            bytes: fs::read(path)?,
        })
    } else {
        Err(io::Error::other(format!(
            "{path:?}: unexpected kind {kind:?}"
        )))
    }
}

/// The names in `dir`, sorted, without `.` and `..`, as [`exact_text`].
pub fn listing(dir: &Path) -> io::Result<Vec<String>> {
    let mut names: Vec<_> = (names(dir)?.iter()).map(|name| exact_text(name)).collect();
    names.sort();
    Ok(names)
}

fn names(dir: &Path) -> io::Result<Vec<OsString>> {
    fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect()
}

/// A name or a symlink's target as text that is equal for equal bytes only.
/// Text that is not UTF-8 is escaped behind a NUL, which no name and no
/// target can hold, so that it equals neither other text nor the usual
/// replacement characters.
pub fn exact_text(name: &OsStr) -> String {
    name.to_str().map_or_else(
        || format!("\0not UTF-8: {}", name.as_bytes().escape_ascii()),
        str::to_owned,
    )
}

/// The first 4 KiB of `path`, read with `O_DIRECT`: past the page cache, so
/// a failure carries the file system's own errno, where a buffered read
/// fails with `EIO` whatever it was.
pub fn read_direct(path: &Path) -> io::Result<Vec<u8>> {
    read_block(&open_direct(path)?)
}

/// `path` opened for reading with `O_DIRECT`.
pub fn open_direct(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(path)
}

/// The bytes of the small file at `path` as the file system has them, not the
/// kernel's page cache.
pub fn uncached(path: &Path) -> io::Result<Vec<u8>> {
    read_block(&open_direct(path)?)
}

/// The first 4 KiB of `file`.
pub fn read_block(file: &fs::File) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt as _;

    /// `O_DIRECT` may want a buffer aligned to the block size.
    #[repr(C, align(4096))]
    struct Block([u8; 4096]);

    let mut block = Box::new(Block([0; 4096]));
    let n = file.read_at(&mut block.0, 0)?;
    Ok(block.0[..n].to_vec())
}

/// The entries `.` and `..` of `dir` in the order `readdir` gives them, with
/// their inode numbers. `std` leaves them out.
pub fn dots(dir: &Path) -> io::Result<Vec<(String, u64)>> {
    let mut found = Vec::new();
    for entry in rustix::fs::Dir::read_from(fs::File::open(dir)?)? {
        let entry = entry?;
        if let name @ (b"." | b"..") = entry.file_name().to_bytes() {
            found.push((name.escape_ascii().to_string(), entry.ino()));
        }
    }
    Ok(found)
}

/// The errno of a failed call, or `None` if it succeeded. An error without
/// an errno is one `std` makes of an impossible answer (a write of 0 bytes,
/// say), so it is the file system's fault.
#[track_caller]
pub fn errno<T>(result: io::Result<T>) -> Option<i32> {
    match result {
        Ok(_) => None,
        Err(error) => Some(error.raw_os_error().unwrap_or_else(|| {
            crate::harness::red(format_args!("an error without an errno: {error}"))
        })),
    }
}

/// The inode a path names, by `lstat`. Valid only within one run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
}

pub fn identity(path: &Path) -> io::Result<Identity> {
    let metadata = fs::symlink_metadata(path)?;
    Ok(Identity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

/// The inode an open file is, by `fstat`. Valid only within one run.
pub fn handle_identity(file: &fs::File) -> io::Result<Identity> {
    let metadata = file.metadata()?;
    Ok(Identity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

/// Runs `work` on another thread and waits up to `bound` for its result.
/// A call that does not finish is a hang and fails the scenario with a
/// `RED:` message naming `what`; a panic inside `work` is resumed here as
/// that panic, not reported as a hang. The thread of a hang is left behind;
/// the subject's teardown unmounts.
#[track_caller]
pub fn within<T: Send + 'static>(
    bound: std::time::Duration,
    what: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
        let _ = sender.send(result);
    });
    match receiver.recv_timeout(bound) {
        Ok(Ok(value)) => value,
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(_) => crate::harness::red(format_args!("{what} hung: no answer within {bound:?}")),
    }
}

/// The umask of this process, read from `/proc/self/status` so that it is
/// not changed to look at it (libtest runs scenarios on parallel threads and
/// the umask is process-wide).
pub fn process_umask() -> u32 {
    let status = fs::read_to_string("/proc/self/status").expect("/proc/self/status");
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))
        .expect("a Umask line in /proc/self/status");
    u32::from_str_radix(value.trim(), 8).expect("an octal umask")
}

/// The permission bits a new file gets (`create` asks for 0666) or a new
/// directory gets (`mkdir` asks for 0777) under `umask`.
pub fn mode_under_umask(requested: u32, umask: u32) -> u32 {
    requested & !umask
}

/// How long a helper program (`touch`, `mkdir`, `fusermount3`) may run. Far
/// above what it takes on a loaded machine: it ends a hang.
pub const HELPER_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Runs `command` for at most `limit` and returns how it ended and what it
/// wrote to stderr; its stdout is discarded. One that takes longer is killed
/// and gives `TimedOut`. A child that SIGKILL cannot end (blocked in a request
/// that its file system took and never answers) is left unreaped rather than
/// waited for.
pub fn output_within(
    command: &mut std::process::Command,
    limit: std::time::Duration,
) -> io::Result<(std::process::ExitStatus, String)> {
    use std::io::Read as _;
    use std::io::Seek as _;

    // A file, not a pipe: no reading that could block, whoever else holds it.
    let mut said = tempfile::tempfile()?;
    let mut child = command
        .stdout(std::process::Stdio::null())
        .stderr(said.try_clone()?)
        .spawn()?;
    let program = command.get_program().to_owned();
    let mut deadline = std::time::Instant::now() + limit;
    let mut killed = false;
    loop {
        match child.try_wait()? {
            Some(status) if !killed => {
                said.rewind()?;
                let mut bytes = Vec::new();
                said.read_to_end(&mut bytes)?;
                return Ok((status, String::from_utf8_lossy(&bytes).into_owned()));
            }
            Some(_) => break,
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            None if !killed => {
                // A failed kill shows as a child that does not end.
                let _ = child.kill();
                killed = true;
                deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            }
            None => break,
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("{program:?} did not end within {limit:?}"),
    ))
}

/// What a child process creates at a path.
#[derive(Clone, Copy, Debug)]
pub enum Make {
    /// An empty file, by `touch` (`open` with mode 0666).
    File,
    /// A directory, by `mkdir` (mode 0777).
    Dir,
}

/// Creates `path` in a child process whose umask is `umask`, so that the
/// umask in effect for the creating call is known and this process's own is
/// left alone. Returns the child's failure as an error.
pub fn make_under_umask(umask: u32, make: Make, path: &Path) -> io::Result<()> {
    let program = match make {
        Make::File => "touch",
        Make::Dir => "mkdir",
    };
    // `sh` sets the umask and replaces itself with the program. The umask and
    // the path are positional arguments, never part of the script text.
    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", "umask \"$1\"; exec \"$2\" -- \"$3\"", "sh"])
        .arg(format!("{umask:04o}"))
        .arg(program)
        .arg(path);
    let (status, said) = output_within(&mut command, HELPER_LIMIT)?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{program} {path:?} under umask {umask:04o}: {said}"
        )))
    }
}

#[cfg(test)]
mod helper_tests {
    use super::*;

    /// A helper that does not end is killed and reported, and one that does
    /// gives its status and what it said.
    #[test]
    fn a_helper_has_a_deadline() {
        let run = |script: &'static str, limit: std::time::Duration| {
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut command = std::process::Command::new("sh");
                let _ = sender.send(output_within(command.args(["-c", script]), limit));
            });
            receiver
                .recv_timeout(std::time::Duration::from_secs(20))
                .expect("output_within did not return")
        };
        let hung = run("exec sleep 30", std::time::Duration::from_millis(300)).unwrap_err();
        assert_eq!(hung.kind(), io::ErrorKind::TimedOut, "{hung}");
        let (status, said) = run("echo why >&2; exit 7", HELPER_LIMIT).unwrap();
        assert_eq!((status.code(), said.as_str()), (Some(7), "why\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two long files that differ in one byte print differently, and shortly.
    #[test]
    fn a_long_file_prints_short_and_tells_a_changed_byte() {
        let mut bytes = vec![b'x'; 300_000];
        let one = format!("{:?}", Node::file(0o644, bytes.clone()));
        bytes[299_999] = b'y';
        let other = format!("{:?}", Node::file(0o644, bytes));
        assert_ne!(one, other);
        assert!(one.len() < 300, "{one}");
        assert_eq!(
            format!("{:?}", Node::file(0o755, "a\n")),
            r#"File(0755, "a\n")"#
        );
    }

    /// Two names that a lossy conversion makes equal stay different, in a
    /// listing, in a walk (which also has to find them again), in a target.
    #[test]
    fn names_that_are_not_utf8_stay_apart() {
        let dir = tempfile::tempdir().unwrap();
        let names = [&b"n\xfe"[..], b"n\xff", "n\u{fffd}".as_bytes(), b"n\\xff"];
        for name in names {
            let name = OsStr::from_bytes(name);
            std::os::unix::fs::symlink(name, dir.path().join(name)).unwrap();
        }
        let mut listed = listing(dir.path()).unwrap();
        listed.dedup();
        assert_eq!(listed.len(), names.len(), "{listed:?}");
        let walked = walk(dir.path()).unwrap();
        assert_eq!(walked.len(), names.len(), "{walked:?}");
        for (path, node) in walked {
            assert_eq!(node, Node::Symlink { target: path });
        }
    }
}
