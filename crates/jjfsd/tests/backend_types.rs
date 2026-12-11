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

//! The backend types that the snapshot walk (package A6) reaches through
//! `as_any`: their state is visible without any call to jj-daemon.

use std::path::PathBuf;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::FileBackend;
use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileType;
use jjfsd::backends::jj_directory::JjDirectory;
use jjfsd::backends::jj_directory::JjHydrator;
use jjfsd::backends::jj_directory::JjNotHydrated;
use jjfsd::backends::jj_file::JjFile;
use jjfsd::backends::jj_symlink::JjSymlink;
use jjfsd::cas::FileId;
use jjfsd::cas::SymlinkId;
use jjfsd::cas::TreeId;

#[test]
fn an_unhydrated_jj_directory_downcasts_and_shows_its_origin() {
    let attr = BackendAttr {
        kind: FileType::Directory,
        ..BackendAttr::default_for_file()
    };
    let not_hydrated = JjNotHydrated {
        origin_path: "src/lib".to_owned(),
        tree_id: TreeId::new(vec![1, 2]),
    };
    let mut boxed: Box<dyn DirectoryBackend> =
        Box::new(JjDirectory::new(not_hydrated, attr, JjHydrator));
    let directory = boxed
        .as_any_mut()
        .and_then(|any| any.downcast_mut::<JjDirectory>())
        .expect("a JjDirectory");
    assert!(!directory.is_hydrated());
    let state = directory.not_hydrated().unwrap();
    assert_eq!(state.origin_path, "src/lib");
    assert_eq!(state.tree_id, TreeId::new(vec![1, 2]));
}

#[test]
fn a_clean_file_reports_its_origin_and_no_gen() {
    let file = JjFile::clean(FileId::new(vec![7]), "src/a.rs".to_owned(), false, Some(3));
    assert!(!file.is_dirty());
    assert_eq!(file.generation(), None);
    assert_eq!(file.origin_path(), Some("src/a.rs"));
    let mut boxed: Box<dyn FileBackend> = Box::new(file);
    assert!(
        boxed
            .as_any_mut()
            .and_then(|any| any.downcast_mut::<JjFile>())
            .is_some()
    );
}

#[test]
fn a_dirty_file_reports_its_gen_and_no_origin() {
    let file = JjFile::dirty(PathBuf::from("/state/staging/1"), 42, true);
    assert!(file.is_dirty());
    assert_eq!(file.generation(), Some(42));
    assert_eq!(file.origin_path(), None);
}

#[test]
fn symlinks_report_their_target_and_state() {
    let clean = JjSymlink::clean(
        SymlinkId::new(vec![9]),
        "l".to_owned(),
        Some("t".to_owned()),
    );
    assert!(!clean.is_dirty());
    assert_eq!(clean.target(), Some("t"));
    assert_eq!(clean.origin_path(), Some("l"));
    let local = JjSymlink::local("u".to_owned(), 5);
    assert!(local.is_dirty());
    assert_eq!(local.generation(), Some(5));
    assert_eq!(local.target(), Some("u"));
    let boxed: Box<dyn SymlinkBackend> = Box::new(local);
    assert!(boxed.as_any().is_some_and(|any| any.is::<JjSymlink>()));
}
