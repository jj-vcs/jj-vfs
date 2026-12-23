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

//! What a read-only jjfsd takes from the library, without a mount: it changes
//! nothing in the state directory, refuses to hide local changes, and answers
//! jj-daemon for a tree that never changes.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;
use std::time::SystemTime;

use jjfsd::cas::FileId;
use jjfsd::cas::TreeId;
use jjfsd::clean_times::CleanTimes;
use jjfsd::control::ControlFailure;
use jjfsd::control::ControlHandler;
use jjfsd::control::DirtySignal;
use jjfsd::control::SnapshotOutcome;
use jjfsd::overlay::Overlay;
use jjfsd::overlay_index;
use jjfsd::read_only_control::ReadOnlyControl;
use jjfsd::read_only_state::ReadOnlyState;

/// Every path below `dir` with its bytes and its modification time.
fn contents(dir: &Path) -> BTreeMap<String, (Vec<u8>, SystemTime)> {
    let mut found = BTreeMap::new();
    let mut todo = vec![dir.to_owned()];
    while let Some(next) = todo.pop() {
        for entry in fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let bytes = if metadata.is_dir() {
                todo.push(path.clone());
                Vec::new()
            } else {
                fs::read(&path).unwrap()
            };
            let name = path.to_str().unwrap().to_owned();
            found.insert(name, (bytes, metadata.modified().unwrap()));
        }
    }
    found
}

/// A start and a clean stop of the default jjfsd, as far as `state_dir` goes.
fn run_default(state_dir: &Path) -> io::Result<()> {
    let (signal, _receiver) = DirtySignal::new();
    Overlay::new(state_dir, TreeId::new(vec![1]), signal).map(drop)
}

/// What the default jjfsd leaves after a clean stop.
fn used_state_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    run_default(dir.path()).unwrap();
    assert!(dir.path().join("staging").is_dir());
    dir
}

/// The names in `dir` that start with `lost-`.
fn lost(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("lost-"))
        .collect()
}

#[test]
fn a_state_directory_without_local_changes_opens_and_stays_as_it_is() {
    let dir = used_state_dir();
    let before = contents(dir.path());
    drop(ReadOnlyState::open(dir.path()).unwrap());
    assert_eq!(contents(dir.path()), before);

    // A new one gets the lock file and nothing else.
    let new = tempfile::tempdir().unwrap();
    drop(ReadOnlyState::open(new.path()).unwrap());
    let names: Vec<_> = contents(new.path()).into_keys().collect();
    assert_eq!(names, [new.path().join("lock").to_str().unwrap()]);
}

/// Each is refused, left alone, and handled by the default jjfsd as the message
/// says. After that a read-only start works.
#[test]
fn local_changes_are_refused_and_left_alone() {
    const RECORD: &str = "version\t2\nset\ttarget/out\tf\t1\n";
    let moved = "moves";
    let shown = "shows them: start it with the same arguments";
    for (files, named, advice) in [
        (
            &[("staging/1", "unsaved")][..],
            "unsaved changes (staging)",
            moved,
        ),
        // An empty file is a change, too.
        (&[("staging/1", "")], "unsaved changes (staging)", moved),
        (&[("pins/1", "unsaved")], "unsaved changes (pins)", moved),
        (
            &[("manifest", "deleted\ta\n")],
            "unsaved changes (manifest)",
            moved,
        ),
        (
            &[("staging/1", ""), ("origins", "x")],
            "unsaved changes (staging, origins)",
            moved,
        ),
        (
            &[("overlay/data/1", "ignored")],
            "ignored files of no index",
            moved,
        ),
        (
            &[("overlay/data/1", "ignored"), ("overlay/index", "no index")],
            "a damaged index",
            moved,
        ),
        (
            &[("overlay/data/1", "ignored"), ("overlay/index", RECORD)],
            "1 ignored files",
            shown,
        ),
    ] {
        let dir = used_state_dir();
        for (file, bytes) in files {
            fs::write(dir.path().join(file), bytes).unwrap();
        }
        let before = contents(dir.path());
        let error = ReadOnlyState::open(dir.path()).expect_err(named);
        assert_eq!(error.kind(), io::ErrorKind::DirectoryNotEmpty, "{named}");
        let text = error.to_string();
        assert!(text.contains(named), "{named}: {text}");
        assert!(text.contains(advice), "{named}: {text}");
        assert!(text.contains("without `--read-only`"), "{named}: {text}");
        assert_eq!(contents(dir.path()), before, "{named}");

        run_default(dir.path()).unwrap();
        if advice == shown {
            assert!(!text.contains("lost-"), "{text}");
            assert!(lost(dir.path()).is_empty());
            ReadOnlyState::open(dir.path()).expect_err(named);
        } else {
            assert!(!text.contains(shown), "{named}: {text}");
            assert_eq!(lost(dir.path()).len(), 1, "{named}");
            drop(ReadOnlyState::open(dir.path()).expect(named));
        }
    }
}

/// An index with a line that was cut short keeps the lines before it.
#[test]
fn a_damaged_index_that_still_names_files_says_both() {
    let dir = used_state_dir();
    fs::write(dir.path().join("overlay/data/1"), "ignored").unwrap();
    let index = "version\t2\nset\ttarget/out\tf\t1\nset\ttar";
    fs::write(dir.path().join("overlay/index"), index).unwrap();
    let text = ReadOnlyState::open(dir.path()).unwrap_err().to_string();
    for part in ["1 ignored files", "damaged", "lost-<seconds>"] {
        assert!(text.contains(part), "{text}");
    }
}

/// Whatever the default jjfsd can leave behind when it is killed at a bad
/// moment, and that holds no change that is shown.
#[test]
fn everything_that_the_default_jjfsd_makes_is_known() {
    let dir = used_state_dir();
    for name in [
        "clean-times",
        "clean-times.tmp",
        "lent",
        "lock",
        "manifest.new",
        "modes.tmp",
        "overlay/index.reserve",
        "overlay/index.tmp",
    ] {
        fs::write(dir.path().join(name), "").unwrap();
    }
    for name in ["lost-1766448000", "lost-1766448000-1"] {
        fs::create_dir(dir.path().join(name)).unwrap();
    }
    drop(ReadOnlyState::open(dir.path()).unwrap());
}

#[test]
fn a_state_directory_in_use_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (signal, _receiver) = DirtySignal::new();
    let overlay = Overlay::new(dir.path(), TreeId::new(vec![1]), signal).unwrap();
    let error = ReadOnlyState::open(dir.path()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    drop(overlay);

    let _held = ReadOnlyState::open(dir.path()).unwrap();
    let error = ReadOnlyState::open(dir.path()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
}

#[test]
fn read_only_times_show_the_recorded_ones_and_write_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let at = |seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    let id = FileId::new(vec![7]);
    CleanTimes::open(dir.path()).put("a", &id, false, at(5));
    let before = contents(dir.path());

    let times = CleanTimes::open_read_only(dir.path());
    assert_eq!(times.get("a", &id, false), Some(at(5)));
    // Enough of them for a compaction, which writes a new file.
    for n in 0..5_000 {
        times.put("b", &id, false, at(n));
    }
    assert_eq!(times.get("b", &id, false), Some(at(4_999)));
    drop(times);
    assert_eq!(contents(dir.path()), before);
}

/// Nothing can have changed, so a snapshot says so. It names the tree that is
/// shown, also when jj-daemon thinks that it is another one.
#[test]
fn a_snapshot_says_that_nothing_changed() {
    let root = TreeId::new(vec![1]);
    let control = ReadOnlyControl::new(root.clone());
    let nothing = SnapshotOutcome {
        snapshot_gen: 0,
        base_root_tree_id: root.clone(),
        entries: Vec::new(),
    };
    assert_eq!(control.snapshot(), Ok(nothing.clone()));
    control.checkout(&TreeId::new(vec![2]), None).unwrap_err();
    assert_eq!(control.snapshot(), Ok(nothing));
    assert_eq!(control.current_root(), root);
    assert!(!control.has_dirty_entries());
}

#[test]
fn only_a_checkout_to_another_tree_is_refused() {
    let root = TreeId::new(vec![1]);
    let other = TreeId::new(vec![2]);
    let control = ReadOnlyControl::new(root.clone());
    let kept = ["a".to_owned()];
    let requests: [(Option<u64>, &[String]); 4] =
        [(None, &[]), (Some(0), &[]), (Some(3), &[]), (None, &kept)];
    for (keep_after, keep_paths) in requests {
        let checkout = |tree| control.checkout_keeping(tree, keep_after, keep_paths);
        assert_eq!(checkout(&root), Ok(()));
        // After `Dirty`, jj-daemon would ask again every second.
        let Err(ControlFailure::Internal(message)) = checkout(&other) else {
            panic!("not refused as it should be");
        };
        assert!(message.contains("read-only"), "{message}");
        assert!(message.contains("--ignore-working-copy"), "{message}");
        assert!(message.contains("without `--read-only`"), "{message}");
        assert_eq!(control.current_root(), root);
    }
    assert!(!control.keeps_paths());
}

/// A newer jjfsd may keep writes under a name that this one does not know. The
/// module says "when in doubt, refuse".
#[test]
fn a_name_that_this_jjfsd_does_not_know_is_refused() {
    let dir = used_state_dir();
    fs::write(dir.path().join("journal"), "a write of a newer jjfsd").unwrap();
    let error = ReadOnlyState::open(dir.path()).expect_err("an unknown file");
    assert_eq!(error.kind(), io::ErrorKind::DirectoryNotEmpty);
    assert!(error.to_string().contains("journal"), "{error}");
    // Empty or not, and next to the ignored files too.
    let dir = used_state_dir();
    fs::create_dir(dir.path().join("overlay/chunks")).unwrap();
    let error = ReadOnlyState::open(dir.path()).expect_err("an unknown directory");
    assert!(error.to_string().contains("overlay/chunks"), "{error}");
}

/// Ignored files or staging files moved to another disk that is not there now.
/// The default jjfsd refuses to start on it ("File exists").
#[test]
fn a_link_that_leads_nowhere_is_not_an_empty_directory() {
    for name in ["overlay", "staging", "pins", "overlay/data"] {
        let dir = used_state_dir();
        fs::remove_dir_all(dir.path().join(name)).unwrap();
        std::os::unix::fs::symlink("/nonexistent/disk", dir.path().join(name)).unwrap();
        run_default(dir.path()).expect_err(name);
        let error = ReadOnlyState::open(dir.path()).expect_err(name);
        assert!(error.to_string().contains(name), "{error}");
    }
    // Files of which the default jjfsd makes new ones, or takes as missing.
    for name in ["manifest", "origins", "overlay/index", "clean-times"] {
        let dir = used_state_dir();
        let _ = fs::remove_file(dir.path().join(name));
        std::os::unix::fs::symlink("/nonexistent/disk", dir.path().join(name)).unwrap();
        let error = ReadOnlyState::open(dir.path()).expect_err(name);
        assert!(error.to_string().contains(name), "{error}");
    }
}

/// What the message counts is what the next start of the default jjfsd does.
#[test]
fn a_refusal_tells_apart_what_the_default_jjfsd_does_with_each_ignored_file() {
    const SHOWN: &str = "ignored files, links and directories";
    const MOVED: &str = "ignored files of no index entry";
    const DROPPED: &str = "index entries without their bytes";
    // The index, its files, and how many are shown, moved and dropped.
    let cases: [(&str, &[&str], [usize; 3]); 6] = [
        // One was made just before the crash.
        ("set\tout\tf\t1\n", &["1", "2"], [1, 1, 0]),
        // The bytes of one are gone.
        ("set\tout\tf\t1\nset\tdir\td\t\n", &[], [1, 0, 1]),
        ("set\tout\tf\t1\n", &[], [0, 0, 1]),
        ("set\ta\tf\t1\nset\tb\tf\t2\n", &["2", "3"], [1, 1, 1]),
        // A rename that did not finish: the entry goes back.
        ("set\t/aside-5\0out\0\0\tf\t1\n", &["1"], [1, 0, 0]),
        // The same, but nothing says where it was.
        (
            "set\t/aside-5\tf\t1\nset\ta\tf\t2\n",
            &["1", "2"],
            [1, 1, 0],
        ),
    ];
    for (index, files, counts) in cases {
        let dir = used_state_dir();
        for file in files {
            fs::write(dir.path().join("overlay/data").join(file), "ignored").unwrap();
        }
        let path = dir.path().join("overlay/index");
        fs::write(&path, format!("version\t2\n{index}")).unwrap();
        let before = contents(dir.path());
        let text = ReadOnlyState::open(dir.path()).unwrap_err().to_string();
        assert_eq!(contents(dir.path()), before);
        for (count, what) in counts.into_iter().zip([SHOWN, MOVED, DROPPED]) {
            let line = format!("* {count} {what}");
            assert_eq!(text.contains(&line), count > 0, "{index}: {line}: {text}");
            assert_eq!(text.contains(what), count > 0, "{index}: {what}: {text}");
        }

        run_default(dir.path()).unwrap();
        let shown = overlay_index::load(&path).unwrap();
        let moved = lost(dir.path())
            .iter()
            .map(|lost| dir.path().join(lost).join("overlay"))
            .map(|moved| fs::read_dir(moved).unwrap().count())
            .sum::<usize>();
        assert_eq!([shown.len(), moved], counts[..2], "{index}");
    }
}

/// Neither says anything about which files there are.
#[test]
fn an_index_that_cannot_be_read_is_refused_with_advice() {
    let newer = used_state_dir();
    fs::write(newer.path().join("overlay/index"), "version\t99\n").unwrap();
    let unreadable = used_state_dir();
    let _ = fs::remove_file(unreadable.path().join("overlay/index"));
    fs::create_dir(unreadable.path().join("overlay/index")).unwrap();
    for (dir, advice) in [
        (newer, "Start the newer `jjfsd` that made them"),
        (unreadable, "does not start on them either until that works"),
    ] {
        run_default(dir.path()).expect_err(advice);
        let error = ReadOnlyState::open(dir.path()).expect_err(advice);
        assert_eq!(error.kind(), io::ErrorKind::DirectoryNotEmpty, "{error}");
        assert!(error.to_string().contains(advice), "{error}");
        assert!(!error.to_string().contains("lost-"), "{error}");
    }
}

/// Each name is said to hold what it holds.
#[test]
fn unsaved_changes_are_described_by_what_is_there() {
    let dir = used_state_dir();
    fs::write(dir.path().join("manifest"), "deleted\ta\n").unwrap();
    let text = ReadOnlyState::open(dir.path()).unwrap_err().to_string();
    assert!(text.contains("deletions"), "{text}");
    assert!(!text.contains("bytes"), "{text}");
    fs::write(dir.path().join("staging/1"), "unsaved").unwrap();
    let text = ReadOnlyState::open(dir.path()).unwrap_err().to_string();
    assert!(text.contains("staging has the bytes"), "{text}");
}

/// Locking it as it is would make a file somewhere else, or wait for a reader.
#[test]
fn a_lock_that_is_no_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("lock");
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("made");
    std::os::unix::fs::symlink(&target, &lock).unwrap();
    let error = ReadOnlyState::open(dir.path()).unwrap_err();
    assert!(!target.exists());
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("leads nowhere"), "{error}");

    // One that leads to a file is the lock for every jjfsd.
    fs::write(&target, "").unwrap();
    drop(ReadOnlyState::open(dir.path()).unwrap());

    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    let error = ReadOnlyState::open(dir.path()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

/// A file mode the default jjfsd recorded is no unknown name: its store is
/// one of the state directory's own files.
#[test]
fn a_state_directory_with_recorded_modes_is_not_an_unknown_name() {
    let dir = tempfile::tempdir().unwrap();
    let (signal, _receiver) = DirtySignal::new();
    let overlay = Overlay::new(dir.path(), TreeId::new(vec![1]), signal).unwrap();
    drop(overlay);
    let modes = jjfsd::mode_store::ModeStore::open(dir.path()).unwrap();
    modes
        .set("key.pem", &FileId::new(vec![7]), false, 0o600)
        .unwrap();
    drop(modes);
    assert!(dir.path().join(jjfsd::mode_store::FILE_NAME).is_file());
    match ReadOnlyState::open(dir.path()) {
        Ok(state) => drop(state),
        Err(error) => {
            let text = error.to_string();
            assert!(!text.contains("does not know that name"), "{text}");
        }
    }
}
