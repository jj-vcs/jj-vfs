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

//! The read path of the jjfsd backends against a `FakeCas`, without a mount.

mod read_support;

use std::collections::BTreeMap;
use std::sync::Arc;

use core_vfs::backends::DirectoryBackend;
use core_vfs::backends::NewChild;
use core_vfs::error::VfsError;
use core_vfs::error::VfsErrorKind;
use jjfsd::fake_cas::CallRecord;
use jjfsd::fake_cas::FakeCas;
use jjfsd::fake_cas::Rpc;
use read_support::Env;
use read_support::fixture;
use read_support::pattern;
use read_support::read_all;
use read_support::walk;

fn calls(env: &Env, rpc: Rpc) -> Vec<CallRecord> {
    env.cas
        .call_log()
        .into_iter()
        .filter(|record| record.rpc == rpc)
        .collect()
}

fn paths(env: &Env, rpc: Rpc) -> Vec<String> {
    let mut paths: Vec<_> = calls(env, rpc)
        .into_iter()
        .map(|record| {
            assert_eq!(record.workspace.as_ref(), Some(&env.workspace));
            record.repo_path.unwrap()
        })
        .collect();
    paths.sort();
    paths
}

#[test]
fn a_hydrated_fixture_tree_matches_every_path_byte_mode_and_target() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (root_id, expected) = fixture(&env.cas);
    let mut root = env.root(root_id);
    let mut found = BTreeMap::new();
    walk(&mut root, &env.context(), "", &mut found);
    assert_eq!(found, expected);

    // Every call names the ORIGIN path of what it reads.
    assert_eq!(paths(&env, Rpc::ReadTree), ["", "sub", "sub/deep"]);
    assert_eq!(
        paths(&env, Rpc::ReadFile),
        ["a.txt", "run.sh", "sub/b.bin", "sub/deep/c.txt",]
    );
    // Only the symlink whose target the tree did not inline is read.
    assert_eq!(paths(&env, Rpc::ReadSymlink), ["sub/deep/lnk"]);
    // Sizes the tree entry lacked came from stat_file.
    assert_eq!(paths(&env, Rpc::StatFile), ["run.sh", "sub/deep/c.txt"]);
}

#[test]
fn getattr_on_an_unhydrated_directory_makes_no_read_tree_call() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (root_id, _) = fixture(&env.cas);
    let mut root = env.root(root_id);
    let attr = root.getattr(&env.context()).unwrap();
    assert_eq!(attr.kind, core_vfs::types::FileType::Directory);
    assert_eq!(env.cas.calls().read_tree, 0);

    // A subdirectory is not hydrated until it is entered, either.
    root.lookup(&env.context(), "sub".as_ref()).unwrap();
    assert_eq!(env.cas.calls().read_tree, 1);
}

#[test]
fn stat_of_a_file_makes_no_read_file_call() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (root_id, _) = fixture(&env.cas);
    let mut root = env.root(root_id);
    let ctx = env.context();
    for name in ["a.txt", "run.sh"] {
        let Some(NewChild::File(mut file)) = root.lookup(&ctx, name.as_ref()).unwrap().new_child
        else {
            panic!("{name} is a file");
        };
        file.getattr(&ctx).unwrap();
        file.getattr(&ctx).unwrap();
    }
    assert_eq!(env.cas.calls().read_file, 0);
    // run.sh's entry had no size: one stat_file, not one per getattr.
    assert_eq!(paths(&env, Rpc::StatFile), ["run.sh"]);
}

#[test]
fn a_ten_mib_file_read_in_128_kib_pieces_calls_read_file_once() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let content = pattern(10 * 1024 * 1024);
    let root_id = env.cas.insert_tree(vec![jjfsd::cas::TreeEntry {
        name: "big".to_owned(),
        kind: jjfsd::cas::TreeEntryKind::File {
            file_id: env.cas.insert_file(&content),
            executable: false,
            size: Some(content.len() as u64),
        },
    }]);
    let mut root = env.root(root_id);
    let ctx = env.context();
    let Some(NewChild::File(mut file)) = root.lookup(&ctx, "big".as_ref()).unwrap().new_child
    else {
        panic!("big is a file");
    };
    assert_eq!(read_all(&mut *file, &ctx, 128 * 1024), content);
    assert_eq!(env.cas.calls().read_file, 1);
    assert_eq!(paths(&env, Rpc::ReadFile), ["big"]);
}

#[test]
fn an_injected_read_tree_error_gives_eio_and_is_cached() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (root_id, _) = fixture(&env.cas);
    env.cas
        .inject_error(Rpc::ReadTree, VfsError::unavailable("daemon is down"));
    let mut root = env.root(root_id);
    let ctx = env.context();
    let first = root.lookup(&ctx, "a.txt".as_ref()).err().unwrap();
    assert_eq!(first.errno(), libc::EIO);
    assert_eq!(first.kind(), VfsErrorKind::Unavailable);

    env.cas.clear_error(Rpc::ReadTree);
    let second = root.lookup(&ctx, "a.txt".as_ref()).err().unwrap();
    assert_eq!(second.errno(), libc::EIO);
    assert_eq!(env.cas.calls().read_tree, 1, "the failure is cached");
}

#[test]
fn a_file_and_a_symlink_work_without_a_directory() {
    use core_vfs::backends::FileBackend as _;
    use core_vfs::backends::SymlinkBackend as _;
    use jjfsd::backends::jj_file::JjFile;
    use jjfsd::backends::jj_symlink::JjSymlink;

    let env = Env::new(Arc::new(FakeCas::new()));
    let ctx = env.context();
    let content = pattern(300_000);
    let mut file = JjFile::clean(env.cas.insert_file(&content), "x/y".to_owned(), true, None);
    let attr = file.getattr(&ctx).unwrap();
    assert_eq!((attr.size, attr.perm), (300_000, 0o755));
    assert_eq!(env.cas.calls().read_file, 0);
    assert_eq!(read_all(&mut file, &ctx, 4096), content);
    assert_eq!(env.cas.calls().read_file, 1);
    // A read past the end is empty, not an error.
    let mut buffer = [0; 8];
    assert_eq!(file.read(&ctx, None, 400_000, &mut buffer).unwrap(), 0);
    assert!(file.read(&ctx, None, -1, &mut buffer).is_err());

    let mut link = JjSymlink::clean(env.cas.insert_symlink("../t"), "l".to_owned(), None);
    let attr = link.getattr(&ctx).unwrap();
    assert_eq!(attr.size, 4);
    assert_eq!(link.readlink().unwrap(), "../t");
    assert_eq!(paths(&env, Rpc::ReadSymlink), ["l"]);
}

#[test]
fn a_tree_larger_than_one_page_hydrates_through_every_page() {
    let cas = Arc::new(FakeCas::new());
    let env = Env::with_client(
        cas.clone(),
        Arc::new(read_support::PagingCas {
            inner: cas,
            page_size: 2,
        }),
        None,
    );
    let (root_id, expected) = fixture(&env.cas);
    let mut root = env.root(root_id);
    let mut found = BTreeMap::new();
    walk(&mut root, &env.context(), "", &mut found);
    assert_eq!(found, expected);
    // The root has four entries: two pages of two. "sub" has two, "deep" two.
    let root_pages = calls(&env, Rpc::ReadTree)
        .iter()
        .filter(|record| record.repo_path.as_deref() == Some(""))
        .count();
    assert_eq!(root_pages, 2);
    assert_eq!(env.cas.calls().read_tree, 2 + 1 + 1);
}
