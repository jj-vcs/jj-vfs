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
//! Ignore rules that change between snapshots and with checkouts, both those
//! A whole tree as the tools of a user read it, with the expectations written
//! down instead of taken from the default jjfsd.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::process::Command;

use jjfsd_proto::v1alpha::tree_entry::Kind;

use crate::fixture::Tree;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::end;
use crate::subject::mounted_source;
use crate::subject::output_of;
use crate::writable::start;

const SCRIPT: &str = "#!/bin/sh\necho hi\n";

#[derive(Debug, PartialEq, Eq)]
enum Node {
    Dir {
        mode: u32,
    },
    File {
        bytes: Vec<u8>,
        size: u64,
        mode: u32,
    },
    Symlink(String),
}

fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Node>) {
    let owner = rustix::process::geteuid().as_raw();
    let group = rustix::process::getegid().as_raw();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = format!("{prefix}{}", entry.file_name().to_str().unwrap());
        let stat = fs::symlink_metadata(entry.path()).unwrap();
        assert_eq!((stat.uid(), stat.gid()), (owner, group), "{path}");
        let node = if stat.is_dir() {
            walk(&entry.path(), &format!("{path}/"), out);
            Node::Dir {
                mode: stat.mode() & 0o7777,
            }
        } else if stat.is_symlink() {
            let target = fs::read_link(entry.path()).unwrap();
            Node::Symlink(target.to_str().unwrap().to_owned())
        } else {
            Node::File {
                bytes: fs::read(entry.path()).unwrap(),
                size: stat.len(),
                mode: stat.mode() & 0o777,
            }
        };
        out.insert(path, node);
    }
}

/// jj-daemon does not know the size of `run.sh` and `sub/deep/c.txt`, and
/// sends the target of `link` with the tree, but not that of `sub/deep/lnk`.
fn serve_with_gaps(server: &Server) {
    let fake = &server.daemon.fake;
    let targets = fake.symlinks.lock().unwrap();
    for entry in fake.trees.lock().unwrap().values_mut().flatten() {
        match &mut entry.kind {
            Some(Kind::File(file)) if ["run.sh", "c.txt"].contains(&&*entry.name) => {
                file.size = None;
            }
            Some(Kind::Symlink(link)) if entry.name == "link" => {
                link.target = targets.get(&link.symlink_id).cloned();
            }
            _ => {}
        }
    }
}

#[test]
fn a_whole_tree_is_read_as_it_was_committed() {
    if !can_mount() {
        return;
    }
    let big: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
    let tree = Tree::new()
        .file("a.txt", "hello")
        .executable("run.sh", SCRIPT)
        .symlink("link", "a.txt")
        .file("sub/b.bin", big.clone())
        .file("sub/deep/c.txt", "deep")
        .symlink("sub/deep/lnk", "../a.txt");
    let server = Server::new(&tree);
    serve_with_gaps(&server);
    let file = |bytes: &[u8], mode| Node::File {
        bytes: bytes.to_vec(),
        size: bytes.len() as u64,
        mode,
    };
    let link = |target: &str| Node::Symlink(target.to_owned());
    let dir = || Node::Dir { mode: 0o755 };
    let expected = [
        ("a.txt", file(b"hello", 0o644)),
        ("run.sh", file(SCRIPT.as_bytes(), 0o755)),
        ("link", link("a.txt")),
        ("sub", dir()),
        ("sub/b.bin", file(&big, 0o644)),
        ("sub/deep", dir()),
        ("sub/deep/c.txt", file(b"deep", 0o644)),
        ("sub/deep/lnk", link("../a.txt")),
    ];
    let expected = BTreeMap::from(expected.map(|(path, node)| (path.to_owned(), node)));

    for (which, writable) in [
        (Which::Legacy, true),
        (Which::CoreVfs, false),
        (Which::CoreVfs, true),
    ] {
        let place = Place::new();
        let jjfsd = match (which, writable) {
            (Which::CoreVfs, true) => start(&place, &server),
            _ => place.start(which, &server),
        };
        let what = format!("{which:?}, writable: {writable}");
        let mount = place.mount();
        let at = |name: &str| mount.join(name);

        let mut found = BTreeMap::new();
        walk(&mount, "", &mut found);
        found.retain(|path, _| path != ".jj" && !path.starts_with(".jj/"));
        assert_eq!(found, expected, "{what}");

        // jj finds its workspace, and nobody changes that.
        let kind = fs::read_to_string(at(".jj/working_copy/type")).unwrap();
        assert_eq!(kind, "jj_daemon", "{what}");
        let socket = fs::read_link(at(".jj/daemon.sock")).unwrap();
        assert_eq!(socket, server.daemon.socket, "{what}");
        for refused in [
            fs::write(at(".jj/working_copy/type"), "x"),
            fs::create_dir(at(".jj/new")),
        ] {
            let errno = refused.unwrap_err().raw_os_error();
            let expected: &[_] = match which == Which::CoreVfs && !writable {
                // The kernel refuses it: the whole mount is read-only.
                true => &[Some(libc::EROFS)],
                false => &[Some(libc::EPERM), Some(libc::EACCES)],
            };
            assert!(expected.contains(&errno), "{what}: {errno:?}");
        }

        // The same through the tools of a user.
        let run = |tool: &str, args: &[&str]| {
            let output = output_of(Command::new(tool).args(args).current_dir(&mount));
            assert!(output.status.success(), "{what}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let listing = run("ls", &["-lR"]);
        assert!(listing.contains("link -> a.txt"), "{what}: {listing}");
        assert!(listing.contains("lnk -> ../a.txt"), "{what}: {listing}");
        assert_eq!(run("cat", &["sub/deep/c.txt"]), "deep", "{what}");
        assert_eq!(run("readlink", &["link"]), "a.txt\n", "{what}");

        end(which, jjfsd);
        assert_eq!(mounted_source(&mount), None, "{what}");
        assert_eq!(fs::read_dir(&mount).unwrap().count(), 0, "{what}");
    }
}
