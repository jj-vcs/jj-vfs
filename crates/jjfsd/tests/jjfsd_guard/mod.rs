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

//! A spawned `jjfsd` that is stopped, and its mount removed, however the test
//! ends, shared by the tests that run the `jjfsd` binary.

#![allow(dead_code)]

use std::fs;
use std::ops::Deref;
use std::ops::DerefMut;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;

/// A spawned `jjfsd`. On drop: SIGTERM, SIGKILL if it has not exited after
/// 10 s, then a lazy unmount, so a failed assertion leaves neither the process
/// nor its FUSE mount behind. Derefs to the `Child`, so the test drives it as
/// before.
pub struct Jjfsd {
    child: Child,
    mount: PathBuf,
    /// The file jjfsd's stderr goes to, if any: its tail is printed if the
    /// test fails, before the temporary directory that holds it is deleted.
    log: Option<PathBuf>,
    /// The FUSE connection of the mount, once [`Jjfsd::note_connection`] saw
    /// it.
    connection: Option<Connection>,
    /// Whether [`Jjfsd::abort_a_foreign_copy`] tried to abort the
    /// connection: it tries once.
    aborted: bool,
}

/// The FUSE connection behind a mount of ours.
struct Connection {
    /// `major:minor` of the mount, as in `/proc/<pid>/mountinfo`.
    device: String,
    /// The mount point, canonical.
    point: PathBuf,
    /// The connection's `abort` file in fusectl, opened while the mount was
    /// ours. Once the connection ends, the kernel detaches the file from it
    /// and a write does nothing, even when a later connection reuses the
    /// number; a write by path could abort that later one.
    abort: std::fs::File,
}

/// A mountinfo field with its octal escapes (`\040` for a space, `\134` for a
/// backslash, ...) undone.
fn unescape(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt as _;
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = bytes.get(i + 1..i + 4).and_then(|digits| {
            std::str::from_utf8(digits)
                .ok()
                .and_then(|digits| u8::from_str_radix(digits, 8).ok())
        });
        match (bytes[i], octal) {
            (b'\\', Some(byte)) => {
                out.push(byte);
                i += 4;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// The `major:minor` of the FUSE mount on `point` in `mountinfo`, if any.
/// `mountinfo` is bytes: a mount point need not be UTF-8.
fn fuse_device_in(mountinfo: &[u8], point: &Path) -> Option<String> {
    mountinfo.split(|&byte| byte == b'\n').find_map(|line| {
        let fields: Vec<&[u8]> = line.split(|&byte| byte == b' ').collect();
        // The fields after the optional ones start with a lone "-".
        let separator = fields.iter().position(|field| *field == b"-")?;
        let fs_type = fields.get(separator + 1)?;
        let on_point = fields.get(4).is_some_and(|field| unescape(field) == point);
        (on_point && fs_type.starts_with(b"fuse"))
            .then(|| {
                fields
                    .get(2)
                    .map(|device| String::from_utf8_lossy(device).into_owned())
            })
            .flatten()
    })
}

impl Jjfsd {
    /// Spawns `command`, a jjfsd that mounts on `mount`.
    pub fn spawn(command: &mut Command, mount: &Path) -> Jjfsd {
        Jjfsd::spawn_with_log(command, mount, None)
    }

    /// Like `spawn`, for a `command` whose stderr goes to the file `log`.
    pub fn spawn_with_log(command: &mut Command, mount: &Path, log: Option<&Path>) -> Jjfsd {
        Jjfsd {
            child: command.spawn().expect("cannot start jjfsd"),
            mount: mount.to_owned(),
            log: log.map(Path::to_owned),
            connection: None,
            aborted: false,
        }
    }

    /// Records the FUSE connection of the mount, which must be mounted in
    /// the test's own mount namespace now. Without fusectl there is nothing
    /// to record, and [`Jjfsd::abort_a_foreign_copy`] does nothing.
    pub fn note_connection(&mut self) {
        let point =
            std::fs::canonicalize(&self.mount).expect("the mount point has a canonical path");
        let mountinfo = std::fs::read("/proc/self/mountinfo")
            .expect("FUSE tests run on Linux, which has /proc/self/mountinfo");
        let device = fuse_device_in(&mountinfo, &point).unwrap_or_else(|| {
            panic!(
                "no FUSE mount on {} in /proc/self/mountinfo",
                point.display()
            )
        });
        let minor = device
            .rsplit(':')
            .next()
            .expect("rsplit yields at least one part");
        let path = Path::new("/sys/fs/fuse/connections")
            .join(minor)
            .join("abort");
        match std::fs::OpenOptions::new().write(true).open(&path) {
            Ok(abort) => {
                self.connection = Some(Connection {
                    device,
                    point,
                    abort,
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!(
                "cannot open {}: {error}; a copy of the mount in another mount namespace would \
                 keep jjfsd waiting",
                path.display()
            ),
        }
    }

    /// A process that enters a new mount namespace (`unshare -m`, a sandbox,
    /// a container) takes a copy of every mount, ours too. Unmounting ours
    /// does not end the FUSE connection while that copy lives, so jjfsd
    /// keeps waiting for the session to end. Once the mount has left the
    /// test's own namespace and a process still shows it, this aborts the
    /// connection, as jjfsd would see it end if the copy were gone. Returns
    /// whether it did. It tries once.
    ///
    /// The abort goes through the `abort` file opened by
    /// [`Jjfsd::note_connection`], so it can only reach that connection.
    /// Requests that jjfsd has not answered, or that come later through the
    /// copy, fail with an error; jjfsd mounts without a writeback cache, so
    /// a write it answered is no longer in the kernel.
    pub fn abort_a_foreign_copy(&mut self) -> bool {
        use std::io::Write as _;
        let Some(connection) = &mut self.connection else {
            return false;
        };
        if self.aborted {
            return false;
        }
        // Without our own view, a mount that is still ours would look gone.
        let Ok(ours) = std::fs::read("/proc/self/mountinfo") else {
            return false;
        };
        if fuse_device_in(&ours, &connection.point).as_deref() == Some(&connection.device) {
            return false;
        }
        let Some(holder) = holder_of_a_copy(&connection.device, &connection.point) else {
            return false;
        };
        self.aborted = true;
        let result = connection.abort.write_all(b"1");
        eprintln!(
            "aborting FUSE connection {} of {}: process {holder} holds a copy of the mount in \
             another mount namespace; {result:?}",
            connection.device,
            connection.point.display()
        );
        result.is_ok()
    }

    /// Sends SIGTERM to jjfsd.
    pub fn sigterm(&self) {
        kill_process(Pid::from_child(&self.child), Signal::TERM).unwrap();
    }
}

/// A process whose mountinfo shows the FUSE mount `device` on `point`. Called
/// once the test's own mountinfo no longer shows it: the device can't come
/// back, so such a process lives in another mount namespace. Processes of
/// other users count too: their mountinfo is readable.
fn holder_of_a_copy(device: &str, point: &Path) -> Option<u32> {
    std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .find_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let mountinfo = std::fs::read(entry.path().join("mountinfo")).ok()?;
            (fuse_device_in(&mountinfo, point).as_deref() == Some(device)).then_some(pid)
        })
}

impl Deref for Jjfsd {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.child
    }
}

impl DerefMut for Jjfsd {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for Jjfsd {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(log) = &self.log
        {
            let log = fs::read_to_string(log).unwrap_or_default();
            let tail: Vec<_> = log.lines().rev().take(200).collect();
            eprintln!("jjfsd log, last {} lines:", tail.len());
            for line in tail.into_iter().rev() {
                eprintln!("  {line}");
            }
        }
        // `try_wait` keeps the status of a reaped child, so a jjfsd the test
        // already waited for is never signalled again (its pid may be reused).
        if let Ok(None) = self.child.try_wait() {
            let _ = kill_process(Pid::from_child(&self.child), Signal::TERM);
            let deadline = Instant::now() + Duration::from_secs(10);
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // A killed or crashed jjfsd leaves its mount behind; a clean exit
        // removed it already, and this fails quietly. `fusermount` runs only
        // when `fusermount3` is missing: `status()` is `Ok` whatever the exit
        // code.
        for fusermount in ["fusermount3", "fusermount"] {
            let status = Command::new(fusermount)
                .arg("-uz")
                .arg(&self.mount)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if status.is_ok() {
                break;
            }
        }
    }
}

/// Whether the test may mount; panics instead of skipping when e2e is required.
pub fn can_mount() -> bool {
    let fuse = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .is_ok();
    let fusermount = ["fusermount3", "fusermount"].iter().any(|name| {
        Command::new(name)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    });
    if fuse && fusermount {
        return true;
    }
    assert!(
        std::env::var("JJ_VFS_REQUIRE_E2E").as_deref() != Ok("1"),
        "FUSE is unavailable (/dev/fuse: {fuse}, fusermount: {fusermount}) and \
         JJ_VFS_REQUIRE_E2E=1"
    );
    eprintln!("skipping: FUSE is unavailable");
    false
}
