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
//! What a directory asks jj-daemon for, and what a failure looks like. The same
//! cases as for the backends of the default jjfsd.

use super::*;
use crate::cas_grpc::status_to_vfs_error;

/// `a.txt`, `lnk`, `run.sh` and `sub`, which has `b.bin` and `deep/c.txt`.
/// The tree tells neither the size of `run.sh` nor the target of `lnk`.
fn nested() -> Fixture {
    tree_fixture(|fake| {
        let deep = tree(fake, "deep", vec![file(fake, "c.txt")]);
        let sub = tree(fake, "sub", vec![file(fake, "b.bin"), deep]);
        let run = TreeEntryKind::File {
            file_id: fake.insert_file(b"#!/bin/sh"),
            executable: true,
            size: None,
        };
        let link = TreeEntryKind::Symlink {
            symlink_id: fake.insert_symlink("../t"),
            target: None,
        };
        let named = |name: &str, kind| TreeEntry {
            name: name.to_owned(),
            kind,
        };
        let entries = [named("lnk", link), named("run.sh", run)];
        [file(fake, "a.txt"), sub]
            .into_iter()
            .chain(entries)
            .collect()
    })
}

/// Path, mode, and content or target of everything below `dir`.
fn walk(f: &Fixture, dir: InodeId, path: &str, found: &mut Vec<(String, u16, String)>) {
    for name in f.names(dir) {
        let attr = f.find(dir, &name).unwrap().unwrap();
        let path = format!("{path}{name}");
        let (ws, op, ino) = (&f.workspace, &f.op, attr.ino);
        let shown = match attr.kind {
            FileType::Directory => String::new(),
            FileType::Symlink => {
                let target = wait(ws.readlink(op, ino)).unwrap();
                target.into_string().unwrap()
            }
            _ => {
                let flags = OpenFlags::new(libc::O_RDONLY);
                let fh = ws.open(op, ino, flags).unwrap().fh;
                let read = wait(ws.read(op, ino, fh, 0, 100)).unwrap();
                assert_eq!(read.len() as u64, attr.size, "{path}");
                String::from_utf8(read).unwrap()
            }
        };
        found.push((path.clone(), attr.perm, shown));
        if attr.kind == FileType::Directory {
            walk(f, ino, &format!("{path}/"), found);
        }
    }
}

fn everything(f: &Fixture) -> Vec<(String, u16, String)> {
    let mut found = Vec::new();
    walk(f, ROOT, "", &mut found);
    found.sort();
    found
}

fn expected() -> Vec<(String, u16, String)> {
    let entry = |(path, mode, shown): (&str, u16, &str)| (path.to_owned(), mode, shown.to_owned());
    [
        ("a.txt", 0o644, "a.txt"),
        ("lnk", 0o777, "../t"),
        ("run.sh", 0o755, "#!/bin/sh"),
        ("sub", 0o755, ""),
        ("sub/b.bin", 0o644, "b.bin"),
        ("sub/deep", 0o755, ""),
        ("sub/deep/c.txt", 0o644, "c.txt"),
    ]
    .map(entry)
    .into()
}

/// Every call names the path in the committed tree of what it reads.
#[test]
fn a_whole_tree_is_as_committed_and_each_object_is_asked_for_by_its_path() {
    let f = nested();
    assert_eq!(everything(&f), expected());
    let asked = |rpc: Rpc| {
        let log = f.daemon.fake.call_log().into_iter();
        let calls = log.filter(|call| call.rpc == rpc);
        let mut paths: Vec<_> = calls
            .map(|call| {
                assert_eq!(call.workspace, Some(WorkspaceRef::new("repo", "ws")));
                call.repo_path.unwrap()
            })
            .collect();
        paths.sort();
        paths
    };
    assert_eq!(asked(Rpc::ReadTree), ["", "sub", "sub/deep"]);
    let files = ["a.txt", "run.sh", "sub/b.bin", "sub/deep/c.txt"];
    assert_eq!(asked(Rpc::ReadFile), files);
    // Only what the tree did not tell, and once.
    assert_eq!(asked(Rpc::ReadSymlink), ["lnk"]);
    assert_eq!(asked(Rpc::StatFile), ["run.sh"]);
}

#[test]
fn a_stat_reads_no_content() {
    let f = nested();
    for name in ["a.txt", "run.sh"] {
        let ino = f.ino(ROOT, name);
        for _ in 0..2 {
            wait(f.workspace.getattr(&f.op, ino)).unwrap();
        }
    }
    let calls = f.daemon.fake.calls();
    assert_eq!((calls.read_file, calls.stat_file), (0, 1));
}

#[test]
fn a_tree_of_several_pages_is_read_to_its_end() {
    let f = tree_fixture(files);
    let all = files(&f.daemon.fake);
    let asked = Arc::new(AtomicU64::new(0));
    let count = asked.clone();
    f.daemon.answer_trees(Some(Box::new(move |token| {
        count.fetch_add(1, Ordering::SeqCst);
        match token {
            "" => page(all[..2].to_vec(), "2"),
            "2" => Ok(TreePage {
                entries: all[2..].to_vec(),
                next_page_token: None,
                skipped: 0,
            }),
            _ => panic!("there is no page {token}"),
        }
    })));
    assert_eq!(f.names(ROOT), ["a", "b", "c", "d"]);
    assert!(f.find(ROOT, "d").unwrap().is_some());
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

/// `ENOENT` would stay in the kernel for a name that is there.
#[test]
fn a_tree_that_the_store_refuses_is_eio() {
    for (status, kind) in [
        (tonic::Status::not_found("gone"), VfsErrorKind::DataLoss),
        (
            tonic::Status::invalid_argument("bad id"),
            VfsErrorKind::Internal,
        ),
    ] {
        let calls: [fn(&Fixture) -> VfsResult<()>; 3] = [
            |f| wait(f.open_directory(ROOT)).map(drop),
            |f| f.entries_from(ROOT, 0, 10).map(drop),
            |f| f.find(ROOT, "a").map(drop),
        ];
        for call in calls {
            let f = tree_fixture(files);
            let error = status_to_vfs_error(&status);
            f.daemon.fake.inject_error(Rpc::ReadTree, error);
            let seen = call(&f).unwrap_err();
            assert_eq!((seen.errno(), seen.kind()), (libc::EIO, kind));
        }
    }
}

/// Once a second at most, and not again once it is here.
#[test]
fn a_tree_is_asked_for_again_until_jj_daemon_is_back() {
    for error in [
        VfsError::unavailable("down"),
        VfsError::deadline_exceeded("slow").with_errno(libc::EIO),
    ] {
        let f = tree_fixture(files);
        f.daemon.fake.inject_error(Rpc::ReadTree, error.clone());
        for calls in [1, 2] {
            for _ in 0..2 {
                let seen = f.find(ROOT, "a").unwrap_err();
                assert_eq!((seen.errno(), seen.kind()), (libc::EIO, error.kind()));
                assert_eq!(f.trees_read().len(), calls);
            }
            std::thread::sleep(PAST_FAILURE_HOLD);
        }
        f.daemon.fake.clear_error(Rpc::ReadTree);
        assert!(f.find(ROOT, "a").unwrap().is_some());
        assert!(f.find(ROOT, "b").unwrap().is_some());
        assert_eq!(f.trees_read().len(), 3);
    }
}

/// The second starts when the failure comes, not when the call began.
#[test]
fn a_failure_that_took_long_stands_too() {
    let f = tree_fixture(files);
    let slow = VfsError::deadline_exceeded("slow").with_errno(libc::EIO);
    f.daemon.fake.inject_error(Rpc::ReadTree, slow);
    f.daemon.meanwhile(|| std::thread::sleep(PAST_FAILURE_HOLD));
    pending(f.look(ROOT, "a")).run().map(drop).unwrap_err();
    let again = ready(f.look(ROOT, "a")).map(drop).unwrap_err();
    assert_eq!(again.kind(), VfsErrorKind::DeadlineExceeded);
    assert_eq!(f.trees_read().len(), 1);
}
