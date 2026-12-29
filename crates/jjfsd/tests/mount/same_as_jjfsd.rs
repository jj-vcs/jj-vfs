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

//! Both binaries serve the same workspace at the same time, and a program sees
//! the same through both mounts.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::fs::File;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use crate::fixture::Tree;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::both_as_recorded;
use crate::subject::can_mount;
use crate::subject::end;
use crate::subject::end_default;
use crate::subject::output_of;
use crate::subject::quoted;
use crate::subject::stop;
use crate::writable;

const WINDOW: usize = 4 << 20;

/// No two parts of it are equal, so a wrong offset shows.
fn pattern(len: usize) -> Vec<u8> {
    (0..len as u64 / 8 + 1)
        .flat_map(|n| n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes())
        .take(len)
        .collect()
}

/// All that `stat` tells except times and inode numbers, and the content.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    mode: u32,
    size: u64,
    links: u64,
    owner: (u32, u32),
    blocks: (u64, u64),
    content: Vec<u8>,
}

fn read_all(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Seen>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = format!("{prefix}{}", entry.file_name().to_str().unwrap());
        let stat = fs::symlink_metadata(entry.path()).unwrap();
        assert_eq!(entry.file_type().unwrap(), stat.file_type(), "{path}");
        assert_eq!(entry.metadata().unwrap().ino(), stat.ino(), "{path}");
        let content = if stat.is_dir() {
            read_all(&entry.path(), &format!("{path}/"), out);
            Vec::new()
        } else if stat.is_symlink() {
            let target = fs::read_link(entry.path()).unwrap();
            target.to_str().unwrap().as_bytes().to_vec()
        } else {
            fs::read(entry.path()).unwrap()
        };
        let seen = Seen {
            mode: stat.mode(),
            size: stat.size(),
            links: stat.nlink(),
            owner: (stat.uid(), stat.gid()),
            blocks: (stat.blocks(), stat.blksize()),
            content,
        };
        out.insert(path, seen);
    }
}

/// A line for each path, without what the test or the machine decides: the
/// user, and the path of the socket. Of the many files that are alike there is
/// one, and of long content only the size.
fn lines(seen: &BTreeMap<String, Seen>, server: &Server) -> String {
    let socket = server.daemon.socket.as_os_str().as_bytes();
    let alike = |path: &str| path.starts_with("many/file-") && path != "many/file-0000";
    let seen = seen.iter().filter(|(path, _)| !alike(path));
    let lines = seen.map(|(path, seen)| {
        let content = match &seen.content[..] {
            content if content == socket => "(socket)".to_owned(),
            content if content.len() > 100 => "(long)".to_owned(),
            content => quoted(content),
        };
        let size = match &content[..] {
            "(socket)" => "-".to_owned(),
            _ => seen.size.to_string(),
        };
        let (blocks, block) = seen.blocks;
        let (mode, links) = (seen.mode, seen.links);
        format!(
            "{path:?} {mode:o} links {links} size {size} blocks {blocks} of {block} {content}\n"
        )
    });
    lines.collect()
}

fn ls(dir: &Path) -> String {
    let mut command = std::process::Command::new("ls");
    let output = output_of(command.args(["-1aRp", "."]).current_dir(dir));
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// What the default jjfsd says. Never without room, or a program that looks
/// first would not write.
const ROOM: [(&str, u64); 8] = [
    ("blocks", 1_073_741_824),
    ("free blocks", 1_073_741_824),
    ("available blocks", 1_073_741_824),
    ("files", 4_294_967_296),
    ("free files", 4_294_967_296),
    ("block size", 4_096),
    ("fragment size", 4_096),
    ("name length", 255),
];

/// The room on the file system of `path`, as `df` and programs that look before
/// they write see it.
fn room(path: &Path) -> [(&'static str, u64); 8] {
    let totals = rustix::fs::statvfs(path).unwrap();
    [
        ("blocks", totals.f_blocks),
        ("free blocks", totals.f_bfree),
        ("available blocks", totals.f_bavail),
        ("files", totals.f_files),
        ("free files", totals.f_ffree),
        ("block size", totals.f_bsize),
        ("fragment size", totals.f_frsize),
        ("name length", totals.f_namemax),
    ]
}

#[test]
fn both_have_the_same_room() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("dir/a.txt", "alpha"));
    let places = [Place::new(), Place::new(), Place::new()];
    let legacy = places[0].start(Which::Legacy, &server);
    let read_only = places[1].start(Which::CoreVfs, &server);
    let writable = writable::start(&places[2], &server);
    for path in ["", "dir", "dir/a.txt"] {
        let [expected, read_only, writable] =
            [0, 1, 2].map(|n| room(&places[n].mount().join(path)));
        assert_eq!(expected, ROOM, "{path}");
        assert_eq!(read_only, expected, "read-only: {path}");
        assert_eq!(writable, expected, "writable: {path}");
    }
    end_default(legacy);
    stop(read_only);
    stop(writable);
}

#[test]
fn a_program_sees_the_same_through_both_mounts() {
    if !can_mount() {
        return;
    }
    let big = pattern(2 * WINDOW + 4321);
    let mut tree = Tree::new()
        .file("a.txt", "alpha")
        .file("empty", "")
        .file("space and ü", "odd name")
        .file("big", big.clone())
        .file("sub/deep/deeper/c.txt", "deep")
        .executable("sub/tool", "#!/bin/sh\n")
        .symlink("link", "a.txt")
        .symlink("sub/up", "../a.txt")
        .symlink("dangling", "nowhere")
        .empty_dir("hollow");
    // More than one listing's worth.
    for n in 0..700 {
        tree = tree.file(&format!("many/file-{n:04}"), format!("{n}"));
    }
    let server = Server::new(&tree);
    let (old, new) = (Place::new(), Place::new());
    let legacy = old.start(Which::Legacy, &server);
    let core = new.start(Which::CoreVfs, &server);
    let (old_mount, new_mount) = (old.mount(), new.mount());

    // Cold reads first, in the middle of the file, over the border of the
    // windows in which it is fetched, and around its end.
    let file = |mount: &Path| File::open(mount.join("big")).unwrap();
    let (old_file, new_file) = (file(&old_mount), file(&new_mount));
    for (offset, len) in [
        (WINDOW - 3, 7),
        (WINDOW - 1, 1),
        (WINDOW, 1),
        (2 * WINDOW - 100_000, 200_000),
        (0, 10),
        (big.len() - 5, 5),
        (big.len() - 5, 100),
        (big.len(), 10),
        (big.len() + WINDOW, 10),
    ] {
        let read = |file: &File| {
            let mut bytes = vec![0; len];
            let mut at = 0;
            while let n @ 1.. = file
                .read_at(&mut bytes[at..], (offset + at) as u64)
                .unwrap()
            {
                at += n;
            }
            bytes.truncate(at);
            bytes
        };
        let start = offset.min(big.len());
        let expected = &big[start..(offset + len).clamp(start, big.len())];
        assert!(read(&old_file) == expected, "legacy at {offset}");
        assert!(read(&new_file) == expected, "core_vfs at {offset}");
    }

    let (mut expected, mut found) = (BTreeMap::new(), BTreeMap::new());
    read_all(&old_mount, "", &mut expected);
    read_all(&new_mount, "", &mut found);
    for (path, seen) in &expected {
        assert_eq!(found.get(path), Some(seen), "{path}");
    }
    assert_eq!(found.len(), expected.len());
    let user = (rustix::process::geteuid(), rustix::process::getegid());
    let user = (user.0.as_raw(), user.1.as_raw());
    assert!(found.values().all(|seen| seen.owner == user));
    let [default, ours] = [&expected, &found].map(|seen| lines(seen, &server));
    both_as_recorded("a-whole-tree", &default, &ours);
    assert!(found["big"].content == big);
    assert_eq!(found["sub/tool"].mode & 0o777, 0o755);
    assert_eq!(found["dangling"].content, b"nowhere");
    assert_eq!(found[".jj/working_copy/type"].content, b"jj_daemon");
    assert_eq!(
        fs::read_link(new_mount.join(".jj/daemon.sock")).unwrap(),
        server.daemon.socket
    );
    assert_eq!(ls(&new_mount), ls(&old_mount));

    // Two handles of one file end apart from each other.
    let second = file(&new_mount);
    drop(new_file);
    let mut bytes = [0; 9];
    second.read_exact_at(&mut bytes, 77).unwrap();
    assert_eq!(bytes, big[77..86]);
    drop((second, old_file));

    // Neither root looks changed by a start, nor by a look into it.
    for mount in [&old_mount, &new_mount] {
        let stat = fs::metadata(mount).unwrap();
        assert_eq!((stat.mtime(), stat.ctime()), (0, 0), "{mount:?}");
    }

    for mount in [&old_mount, &new_mount] {
        let missing = fs::metadata(mount.join("no such name")).unwrap_err();
        assert_eq!(missing.raw_os_error(), Some(libc::ENOENT));
        let not_a_directory = fs::read_dir(mount.join("a.txt")).unwrap_err();
        assert_eq!(not_a_directory.raw_os_error(), Some(libc::ENOTDIR));
    }
    stop(core);
    end_default(legacy);
}

/// `jj` finds jj-daemon through the link in the marker, so it has to lead there
/// whatever the path of the socket is.
#[test]
fn the_marker_names_a_socket_whose_path_is_not_utf8() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let dir = tempfile::tempdir().unwrap();
    let odd = dir.path().join(OsStr::from_bytes(b"run-\xff"));
    fs::create_dir(&odd).unwrap();
    let socket = odd.join("daemon.sock");
    std::os::unix::fs::symlink(&server.daemon.socket, &socket).unwrap();
    for which in [Which::Legacy, Which::CoreVfs] {
        let place = Place::new();
        let mut command = place.command_to(which, &socket, &place.state());
        let jjfsd = place.start_command(which, &mut command);
        let link = place.mount().join(".jj/daemon.sock");
        let (target, size) = (fs::read_link(&link), fs::symlink_metadata(&link));
        let connected = std::os::unix::net::UnixStream::connect(&link);
        end(which, jjfsd);
        assert_eq!(target.unwrap(), socket, "{which:?}");
        assert_eq!(size.unwrap().len(), socket.as_os_str().len() as u64);
        connected.unwrap();
    }
}
