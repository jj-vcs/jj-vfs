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

//! The overlay's generation counter, dirty signal and staging paths.

use jjfsd::cas::TreeId;
use jjfsd::control::DirtySignal;
use jjfsd::overlay::OVERLAY_DIR_NAME;
use jjfsd::overlay::Overlay;

fn overlay(dir: &std::path::Path) -> (Overlay, jjfsd::control::DirtyReceiver) {
    let (signal, receiver) = DirtySignal::new();
    let overlay = Overlay::new(dir, TreeId::new(vec![1]), signal).unwrap();
    (overlay, receiver)
}

#[test]
fn generations_count_up_from_one() {
    let dir = tempfile::tempdir().unwrap();
    let (overlay, _receiver) = overlay(dir.path());
    assert_eq!(overlay.current_generation(), 0);
    assert_eq!(overlay.record_mutation(), 1);
    assert_eq!(overlay.record_mutation(), 2);
    assert_eq!(overlay.current_generation(), 2);
}

#[test]
fn the_dirty_signal_is_raised_once_until_a_snapshot_starts() {
    let dir = tempfile::tempdir().unwrap();
    let (overlay, mut receiver) = overlay(dir.path());
    overlay.record_mutation();
    overlay.record_mutation();
    assert!(receiver.try_recv().is_some());
    assert!(receiver.try_recv().is_none(), "announced only once");

    let start = overlay.begin_snapshot();
    assert_eq!(start.snapshot_gen, 2);
    assert_eq!(start.base_root_tree_id, TreeId::new(vec![1]));
    assert!(
        receiver.try_recv().is_none(),
        "a snapshot announces nothing"
    );

    // A mutation after the walk started announces itself again and lands in
    // the next generation.
    assert_eq!(overlay.record_mutation(), 3);
    assert!(receiver.try_recv().is_some());
    assert!(receiver.try_recv().is_none());
}

#[test]
fn the_root_tree_follows_checkouts() {
    let dir = tempfile::tempdir().unwrap();
    let (overlay, _receiver) = overlay(dir.path());
    overlay.set_root_tree_id(TreeId::new(vec![2]));
    assert_eq!(overlay.root_tree_id(), TreeId::new(vec![2]));
    assert_eq!(
        overlay.begin_snapshot().base_root_tree_id,
        TreeId::new(vec![2])
    );
}

#[test]
fn staging_paths_are_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let (overlay, _receiver) = overlay(dir.path());
    let a = overlay.new_staging_path();
    let b = overlay.new_staging_path();
    let pin = overlay.new_pin_path();
    assert_ne!(a, b);
    assert!(a.starts_with(dir.path().join("staging")));
    assert!(pin.starts_with(dir.path().join("pins")));
    assert!(pin.parent().unwrap().is_dir());
}

#[test]
fn leftovers_of_an_earlier_run_are_moved_aside_not_deleted() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("staging")).unwrap();
    std::fs::create_dir_all(dir.path().join("pins")).unwrap();
    std::fs::write(dir.path().join("staging").join("7"), b"unsnapshotted").unwrap();
    std::fs::write(dir.path().join("pins").join("8"), b"pinned").unwrap();

    let (overlay, _receiver) = overlay(dir.path());
    let lost: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("lost-")
        })
        .collect();
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert_eq!(
        std::fs::read(lost[0].join("staging").join("7")).unwrap(),
        b"unsnapshotted"
    );
    assert_eq!(
        std::fs::read(lost[0].join("pins").join("8")).unwrap(),
        b"pinned"
    );
    // The new run starts with empty directories.
    assert_eq!(
        std::fs::read_dir(dir.path().join("staging"))
            .unwrap()
            .count(),
        0
    );
    assert!(overlay.new_staging_path().parent().unwrap().is_dir());
}

#[test]
fn the_paths_of_the_staging_files_move_aside_with_them() {
    let dir = tempfile::tempdir().unwrap();
    {
        let (overlay, _receiver) = overlay(dir.path());
        let staging = overlay.new_staging_path();
        std::fs::write(&staging, b"unsnapshotted").unwrap();
        overlay.note_staging_origin(&staging, jjfsd::manifest::Origin::Committed("src/lib.rs"));
        overlay.write_manifest("root-tree\t01\n");
    }
    let (_overlay, _receiver) = overlay(dir.path());
    let lost: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("lost-")
        })
        .collect();
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert_eq!(
        std::fs::read_to_string(lost[0].join("origins")).unwrap(),
        "staging/1\tcommitted\tsrc/lib.rs\n"
    );
    assert_eq!(
        std::fs::read(lost[0].join("staging").join("1")).unwrap(),
        b"unsnapshotted"
    );
    assert_eq!(
        std::fs::read_to_string(lost[0].join("manifest")).unwrap(),
        "root-tree\t01\n"
    );
    assert!(!dir.path().join("origins").exists());
    assert!(!dir.path().join("manifest").exists());
}

#[test]
fn an_empty_origins_file_is_no_leftover() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("origins"), b"").unwrap();
    drop(overlay(dir.path()));
    assert!(!dir.path().join("origins").exists());
    let lost = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("lost-")
        })
        .count();
    assert_eq!(lost, 0);
}

#[test]
fn a_restart_keeps_the_overlay_directory_and_moves_staging_aside() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir
        .path()
        .join(OVERLAY_DIR_NAME)
        .join("target")
        .join("debug")
        .join("app");
    std::fs::create_dir_all(app.parent().unwrap()).unwrap();
    std::fs::write(&app, b"build output").unwrap();
    std::fs::create_dir_all(dir.path().join("staging")).unwrap();
    std::fs::write(dir.path().join("staging").join("7"), b"unsnapshotted").unwrap();

    let (_overlay, _receiver) = overlay(dir.path());

    assert_eq!(std::fs::read(&app).unwrap(), b"build output");
    let lost: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("lost-")
        })
        .collect();
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert_eq!(
        std::fs::read(lost[0].join("staging").join("7")).unwrap(),
        b"unsnapshotted"
    );
    assert!(!lost[0].join(OVERLAY_DIR_NAME).exists());
}

#[test]
fn empty_leftovers_leave_no_lost_directory() {
    let dir = tempfile::tempdir().unwrap();
    drop(overlay(dir.path()));
    drop(overlay(dir.path()));
    let lost = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("lost-")
        })
        .count();
    assert_eq!(lost, 0);
}

#[test]
fn a_second_overlay_on_the_same_state_dir_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (first, _receiver) = overlay(dir.path());
    std::fs::write(first.new_staging_path(), b"live").unwrap();
    let (signal, _receiver2) = DirtySignal::new();
    let error = Overlay::new(dir.path(), TreeId::new(vec![1]), signal)
        .err()
        .expect("a second instance must fail");
    assert!(error.to_string().contains("another jjfsd"), "{error}");
    // The live instance's files are untouched.
    assert_eq!(
        std::fs::read_dir(dir.path().join("staging"))
            .unwrap()
            .count(),
        1
    );
    drop(first);
    // Once the first one is gone, the directory can be used again.
    let (signal, _receiver3) = DirtySignal::new();
    assert!(Overlay::new(dir.path(), TreeId::new(vec![1]), signal).is_ok());
}

#[test]
fn a_failed_snapshot_announces_the_workspace_again() {
    let dir = tempfile::tempdir().unwrap();
    let (overlay, mut receiver) = overlay(dir.path());
    overlay.record_mutation();
    assert!(receiver.try_recv().is_some());
    overlay.begin_snapshot();
    overlay.reannounce();
    assert!(receiver.try_recv().is_some());
    // Announced, so the next mutation stays quiet.
    overlay.record_mutation();
    assert!(receiver.try_recv().is_none());
}

#[test]
fn orphans_are_taken_once() {
    let dir = tempfile::tempdir().unwrap();
    let (overlay, _receiver) = overlay(dir.path());
    let ino = core_vfs_reimpl::types::INodeNo::from(7);
    overlay.add_orphan(ino);
    overlay.add_orphan(ino);
    assert_eq!(overlay.take_orphans(), vec![ino]);
    assert!(overlay.take_orphans().is_empty());
}
