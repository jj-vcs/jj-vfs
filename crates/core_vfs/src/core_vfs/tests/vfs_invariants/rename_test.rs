// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::PathBuf;

use crate::core_vfs::fs_observer::RenameDestination;
use crate::core_vfs::tests::support::test_vfs::TestVfs;
use crate::core_vfs::tests::support::vfs_stubs::ObservedEvent;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::RenameFlags;

#[test]
fn rename_within_directory_moves_entry_to_new_name() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/old", "data");

    vfs.rename(InodeId::ROOT, "old", InodeId::ROOT, "new");

    assert_eq!(
        vfs.readdir_names(InodeId::ROOT),
        vec![OsString::from("new")]
    );
    assert_eq!(vfs.paths().ino("/new"), file);
    assert_eq!(vfs.paths().read_file("/new"), b"data");
}

#[test]
fn rename_file_across_directories_moves_entry_between_parents() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/src/f", "data");
    let src = vfs.paths().ino("/src");
    let dst = vfs.mkdir(InodeId::ROOT, "dst");

    vfs.rename(src, "f", dst, "g");

    assert!(vfs.readdir_names(src).is_empty());
    assert_eq!(vfs.readdir_names(dst), vec![OsString::from("g")]);
    assert_eq!(vfs.paths().ino("/dst/g"), file);
    assert_eq!(vfs.getattr(file).nlink, 1);
}

#[test]
fn rename_directory_moves_subtree_and_repoints_dotdot() {
    let vfs = TestVfs::new();
    let leaf = vfs.paths().write_file("/a/sub/leaf", "data");
    let a = vfs.paths().ino("/a");
    let sub = vfs.paths().ino("/a/sub");
    let b = vfs.mkdir(InodeId::ROOT, "b");

    vfs.rename(a, "sub", b, "moved");
    let fh = vfs.opendir(sub);
    let dot_entries = vfs.readdir_page(sub, fh, 0, 2);
    vfs.releasedir(sub, fh);

    assert_eq!(vfs.paths().ino("/b/moved/leaf"), leaf);
    assert_eq!(
        dot_entries[1],
        (b, 2, FileType::Directory, OsString::from(".."))
    );
    assert!(vfs.readdir_names(a).is_empty());
}

#[test]
fn rename_over_existing_file_replaces_and_unlinks_target() {
    let vfs = TestVfs::new();
    let src = vfs.paths().write_file("/src", "new");
    let tgt = vfs.paths().write_file("/tgt", "old");
    vfs.clear_events();

    vfs.rename(InodeId::ROOT, "src", InodeId::ROOT, "tgt");

    assert_eq!(
        vfs.take_events(),
        vec![ObservedEvent::Renamed {
            from_ino: InodeId::ROOT,
            from_path: None,
            from_name: OsString::from("src"),
            to_ino: InodeId::ROOT,
            to_path: None,
            to_name: OsString::from("tgt"),
            moved_ino: src,
            destination: RenameDestination::Overwritten {
                ino: tgt,
                was_last_link: true,
            },
        }]
    );
    assert_eq!(
        vfs.readdir_names(InodeId::ROOT),
        vec![OsString::from("tgt")]
    );
    assert_eq!(vfs.paths().read_file("/tgt"), b"new");
    assert_eq!(vfs.getattr(tgt).nlink, 0);
}

#[test]
fn rename_over_hardlinked_file_keeps_its_other_name() {
    let vfs = TestVfs::new();
    let src = vfs.paths().write_file("/src", "new");
    let tgt = vfs.paths().write_file("/tgt", "old");
    vfs.link(tgt, InodeId::ROOT, "tgt_link");
    vfs.clear_events();

    vfs.rename(InodeId::ROOT, "src", InodeId::ROOT, "tgt");

    assert_eq!(
        vfs.take_events(),
        vec![ObservedEvent::Renamed {
            from_ino: InodeId::ROOT,
            from_path: None,
            from_name: OsString::from("src"),
            to_ino: InodeId::ROOT,
            to_path: None,
            to_name: OsString::from("tgt"),
            moved_ino: src,
            destination: RenameDestination::Overwritten {
                ino: tgt,
                was_last_link: false,
            },
        }]
    );
    assert_eq!(vfs.paths().read_file("/tgt_link"), b"old");
    assert_eq!(vfs.getattr(tgt).nlink, 1);
}

#[test]
fn rename_directory_over_empty_directory_replaces_it() {
    let vfs = TestVfs::new();
    let leaf = vfs.paths().write_file("/src/leaf", "data");
    let src = vfs.paths().ino("/src");
    let tgt = vfs.mkdir(InodeId::ROOT, "tgt");
    vfs.clear_events();

    vfs.rename(InodeId::ROOT, "src", InodeId::ROOT, "tgt");

    assert_eq!(
        vfs.take_events(),
        vec![ObservedEvent::Renamed {
            from_ino: InodeId::ROOT,
            from_path: None,
            from_name: OsString::from("src"),
            to_ino: InodeId::ROOT,
            to_path: None,
            to_name: OsString::from("tgt"),
            moved_ino: src,
            destination: RenameDestination::Overwritten {
                ino: tgt,
                was_last_link: true,
            },
        }]
    );
    assert_eq!(
        vfs.readdir_names(InodeId::ROOT),
        vec![OsString::from("tgt")]
    );
    assert_eq!(vfs.paths().ino("/tgt/leaf"), leaf);
    assert_eq!(vfs.getattr(tgt).nlink, 0);
}

#[test]
fn rename_exchange_swaps_entries_across_directories() {
    let vfs = TestVfs::new();
    let a = vfs.paths().write_file("/d1/a", "a");
    let b = vfs.paths().write_file("/d2/b", "b");
    let d1 = vfs.paths().ino("/d1");
    let d2 = vfs.paths().ino("/d2");
    vfs.clear_events();

    vfs.core()
        .rename(
            vfs.op(),
            d1,
            OsStr::new("a"),
            d2,
            OsStr::new("b"),
            RenameFlags::EXCHANGE,
        )
        .unwrap();

    assert_eq!(
        vfs.take_events(),
        vec![ObservedEvent::Renamed {
            from_ino: d1,
            from_path: None,
            from_name: OsString::from("a"),
            to_ino: d2,
            to_path: None,
            to_name: OsString::from("b"),
            moved_ino: a,
            destination: RenameDestination::Exchanged { ino: b },
        }]
    );
    assert_eq!(vfs.paths().ino("/d1/a"), b);
    assert_eq!(vfs.paths().ino("/d2/b"), a);
    assert_eq!(
        vfs.core().get_full_paths(vfs.op(), a).unwrap(),
        vec![PathBuf::from("/d2/b")]
    );
    assert_eq!(
        vfs.core().get_full_paths(vfs.op(), b).unwrap(),
        vec![PathBuf::from("/d1/a")]
    );
}

#[test]
fn rename_exchange_with_missing_target_returns_enoent() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/a", "a");
    vfs.clear_events();

    let err = vfs
        .core()
        .rename(
            vfs.op(),
            InodeId::ROOT,
            OsStr::new("a"),
            InodeId::ROOT,
            OsStr::new("missing"),
            RenameFlags::EXCHANGE,
        )
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOENT);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.paths().ino("/a"), file);
}

#[test]
fn rename_noreplace_existing_target_returns_eexist() {
    let vfs = TestVfs::new();
    let src = vfs.paths().write_file("/src", "src");
    let tgt = vfs.paths().write_file("/tgt", "tgt");
    vfs.clear_events();

    let err = vfs
        .core()
        .rename(
            vfs.op(),
            InodeId::ROOT,
            OsStr::new("src"),
            InodeId::ROOT,
            OsStr::new("tgt"),
            RenameFlags::NOREPLACE,
        )
        .unwrap_err();

    assert_eq!(err.errno(), libc::EEXIST);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.paths().ino("/src"), src);
    assert_eq!(vfs.paths().ino("/tgt"), tgt);
}

#[test]
fn rename_missing_source_returns_enoent() {
    let vfs = TestVfs::new();
    vfs.clear_events();

    let err = vfs
        .core()
        .rename(
            vfs.op(),
            InodeId::ROOT,
            OsStr::new("missing"),
            InodeId::ROOT,
            OsStr::new("new"),
            RenameFlags::empty(),
        )
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOENT);
    assert!(vfs.take_events().is_empty());
}

#[test]
fn rename_entry_onto_itself_is_noop() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "data");
    vfs.clear_events();

    vfs.rename(InodeId::ROOT, "f", InodeId::ROOT, "f");

    assert_eq!(
        vfs.take_events(),
        vec![ObservedEvent::Renamed {
            from_ino: InodeId::ROOT,
            from_path: None,
            from_name: OsString::from("f"),
            to_ino: InodeId::ROOT,
            to_path: None,
            to_name: OsString::from("f"),
            moved_ino: file,
            destination: RenameDestination::NoOp,
        }]
    );
    assert_eq!(vfs.paths().ino("/f"), file);
}

#[test]
fn rename_between_hardlinks_of_same_inode_keeps_both_names() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/d1/x", "data");
    let d1 = vfs.paths().ino("/d1");
    let d2 = vfs.mkdir(InodeId::ROOT, "d2");
    vfs.link(file, d2, "y");

    vfs.rename(d1, "x", d2, "y");

    assert_eq!(vfs.paths().ino("/d1/x"), file);
    assert_eq!(vfs.paths().ino("/d2/y"), file);
    assert_eq!(vfs.getattr(file).nlink, 2);
}

#[test]
fn rename_directory_into_its_own_child_returns_einval() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "dir");
    vfs.clear_events();

    let err = vfs
        .core()
        .rename(
            vfs.op(),
            InodeId::ROOT,
            OsStr::new("dir"),
            dir,
            OsStr::new("inside"),
            RenameFlags::empty(),
        )
        .unwrap_err();

    assert_eq!(err.errno(), libc::EINVAL);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.paths().ino("/dir"), dir);
}

#[test]
fn rename_symlink_moves_link_and_keeps_target() {
    let vfs = TestVfs::new();
    vfs.paths().write_file("/target", "data");
    let link = vfs.symlink(InodeId::ROOT, "link", "target");

    vfs.rename(InodeId::ROOT, "link", InodeId::ROOT, "moved");

    assert_eq!(vfs.paths().ino("/moved"), link);
    assert_eq!(vfs.readlink(link), OsString::from("target"));
    assert_eq!(vfs.paths().read_file("/target"), b"data");
}
