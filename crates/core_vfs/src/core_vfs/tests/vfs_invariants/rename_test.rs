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

/// Source and target parent names for the overwrite cases: one directory, or
/// two.
const LAYOUTS: [(&str, &str); 2] = [("p", "p"), ("s", "t")];

/// Makes the parent directories of `layout` and returns their inodes.
fn parents(vfs: &TestVfs, (src, tgt): (&str, &str)) -> (InodeId, InodeId) {
    let src_parent = vfs.mkdir(InodeId::ROOT, src);
    let tgt_parent = if src == tgt {
        src_parent
    } else {
        vfs.mkdir(InodeId::ROOT, tgt)
    };
    (src_parent, tgt_parent)
}

fn rename_errno(vfs: &TestVfs, dirs: (InodeId, InodeId), flags: RenameFlags) -> i32 {
    vfs.try_rename(dirs.0, "a", dirs.1, "b", flags)
        .unwrap_err()
        .errno()
}

#[test]
fn rename_overwrite_nonempty_directory_returns_enotempty() {
    for layout @ (s, t) in LAYOUTS {
        let vfs = TestVfs::new();
        let dirs = parents(&vfs, layout);
        let a = vfs.mkdir(dirs.0, "a");
        let f = vfs.paths().write_file(&format!("/{t}/b/f"), "f");
        let b = vfs.paths().ino(&format!("/{t}/b"));
        vfs.clear_events();

        let errno = rename_errno(&vfs, dirs, RenameFlags::empty());

        assert_eq!(errno, libc::ENOTEMPTY, "{layout:?}");
        assert!(vfs.take_events().is_empty());
        assert_eq!(vfs.paths().ino(&format!("/{s}/a")), a);
        assert_eq!(vfs.paths().ino(&format!("/{t}/b")), b);
        assert_eq!(
            vfs.core().get_full_paths(vfs.op(), f).unwrap(),
            vec![PathBuf::from(format!("/{t}/b/f"))]
        );
    }
}

#[test]
fn rename_file_over_directory_returns_eisdir() {
    for layout @ (s, t) in LAYOUTS {
        let vfs = TestVfs::new();
        let dirs = parents(&vfs, layout);
        let file = vfs.mknod(dirs.0, "a");
        let b = vfs.mkdir(dirs.1, "b");
        vfs.clear_events();

        let errno = rename_errno(&vfs, dirs, RenameFlags::empty());

        assert_eq!(errno, libc::EISDIR, "{layout:?}");
        assert!(vfs.take_events().is_empty());
        assert_eq!(vfs.paths().ino(&format!("/{s}/a")), file);
        assert_eq!(vfs.paths().ino(&format!("/{t}/b")), b);
    }
}

#[test]
fn rename_directory_over_file_returns_enotdir() {
    for layout @ (s, t) in LAYOUTS {
        let vfs = TestVfs::new();
        let dirs = parents(&vfs, layout);
        let a = vfs.mkdir(dirs.0, "a");
        let file = vfs.mknod(dirs.1, "b");
        vfs.clear_events();

        let errno = rename_errno(&vfs, dirs, RenameFlags::empty());

        assert_eq!(errno, libc::ENOTDIR, "{layout:?}");
        assert!(vfs.take_events().is_empty());
        assert_eq!(vfs.paths().ino(&format!("/{s}/a")), a);
        assert_eq!(vfs.paths().ino(&format!("/{t}/b")), file);
    }
}

#[test]
fn rename_directory_over_empty_directory_in_another_directory_replaces_it() {
    let vfs = TestVfs::new();
    let dirs = parents(&vfs, ("s", "t"));
    let a = vfs.mkdir(dirs.0, "a");
    let b = vfs.mkdir(dirs.1, "b");

    vfs.rename(dirs.0, "a", dirs.1, "b");

    assert_eq!(vfs.paths().ino("/t/b"), a);
    assert!(vfs.readdir_names(dirs.0).is_empty());
    assert_eq!(vfs.getattr(b).nlink, 0);
}

#[test]
fn rename_exchange_swaps_a_directory_with_a_nonempty_directory() {
    for layout @ (s, t) in LAYOUTS {
        let vfs = TestVfs::new();
        let dirs = parents(&vfs, layout);
        let a = vfs.mkdir(dirs.0, "a");
        let f = vfs.paths().write_file(&format!("/{t}/b/f"), "f");
        let b = vfs.paths().ino(&format!("/{t}/b"));

        vfs.try_rename(dirs.0, "a", dirs.1, "b", RenameFlags::EXCHANGE)
            .unwrap();

        assert_eq!(vfs.paths().ino(&format!("/{s}/a")), b, "{layout:?}");
        assert_eq!(vfs.paths().ino(&format!("/{t}/b")), a);
        assert_eq!(vfs.paths().ino(&format!("/{s}/a/f")), f);
    }
}

#[test]
fn rename_noreplace_between_hardlinks_of_same_inode_returns_eexist() {
    for layout in LAYOUTS {
        let vfs = TestVfs::new();
        let dirs = parents(&vfs, layout);
        let file = vfs.mknod(dirs.0, "x");
        vfs.link(file, dirs.1, "y");
        vfs.clear_events();

        let errno = vfs
            .try_rename(dirs.0, "x", dirs.1, "y", RenameFlags::NOREPLACE)
            .unwrap_err()
            .errno();

        assert_eq!(errno, libc::EEXIST, "{layout:?}");
        assert!(vfs.take_events().is_empty());
        assert_eq!(vfs.getattr(file).nlink, 2);
    }
}

/// As Linux: the target holds the source, so it is not empty.
#[test]
fn rename_onto_the_parent_of_the_source_is_refused_as_linux_does() {
    for make_dir in [true, false] {
        let vfs = TestVfs::new();
        let a = vfs.mkdir(InodeId::ROOT, "a");
        let b = if make_dir {
            vfs.mkdir(a, "b")
        } else {
            vfs.mknod(a, "b")
        };
        let cases = [
            (RenameFlags::empty(), libc::ENOTEMPTY),
            (RenameFlags::NOREPLACE, libc::EEXIST),
            (RenameFlags::EXCHANGE, libc::EINVAL),
        ];
        vfs.clear_events();

        for (flags, expected) in cases {
            let errno = vfs
                .try_rename(a, "b", InodeId::ROOT, "a", flags)
                .unwrap_err()
                .errno();
            assert_eq!(errno, expected, "dir: {make_dir}, {flags:?}");
        }

        assert!(vfs.take_events().is_empty());
        assert_eq!(vfs.paths().ino("/a/b"), b);
    }
}

/// A create that resolved the replaced directory before the rename must not
/// put a name in it afterwards, as in a removed directory on Linux.
#[test]
fn create_in_a_directory_replaced_by_rename_returns_enoent() {
    for layout in LAYOUTS {
        let vfs = TestVfs::new();
        let dirs = parents(&vfs, layout);
        vfs.mkdir(dirs.0, "a");
        let b = vfs.mkdir(dirs.1, "b");
        vfs.rename(dirs.0, "a", dirs.1, "b");

        let mknod = vfs.core().mknod(vfs.op(), b, OsStr::new("x"), 0o644);
        let mkdir = vfs.core().mkdir(vfs.op(), b, OsStr::new("y"), 0o755);

        assert_eq!(mknod.unwrap_err().errno(), libc::ENOENT, "{layout:?}");
        assert_eq!(mkdir.unwrap_err().errno(), libc::ENOENT, "{layout:?}");
        assert!(vfs.readdir_names(b).is_empty());
    }
}

/// A parent that is not a directory is `ENOTDIR`, even once it has no name.
#[test]
fn create_in_an_unlinked_file_returns_enotdir() {
    let vfs = TestVfs::new();
    let file = vfs.mknod(InodeId::ROOT, "f");
    let fh = vfs.open_rw(file);
    vfs.unlink(InodeId::ROOT, "f");

    let mkdir = vfs.core().mkdir(vfs.op(), file, OsStr::new("d"), 0o755);

    assert_eq!(mkdir.unwrap_err().errno(), libc::ENOTDIR);
    vfs.release(file, fh);
}
