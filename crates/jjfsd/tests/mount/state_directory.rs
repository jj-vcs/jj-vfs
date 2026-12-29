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

//! Start on a state directory that the default `jjfsd` has used, and the other
//! way round. Also a read-only mount after a writable one, and that the other
//! way round.

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::jjfsd_guard::Jjfsd;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::contents;
use crate::subject::end;
use crate::subject::end_default;
use crate::subject::exit_within;
use crate::subject::expect_in_use;
use crate::subject::mounted_source;
use crate::subject::stop;
use crate::subject::stop_and_hear_of;
use crate::writable;
use crate::writing::kill;

/// Expects that ours refuses to start, says `why`, and touches nothing.
pub fn expect_refused(place: &Place, server: &Server, why: &str) {
    let before = contents(&place.state());
    let mut command = place.command(Which::CoreVfs, server);
    let mut jjfsd = Jjfsd::spawn(&mut command, &place.mount());
    let status = exit_within(&mut jjfsd, Duration::from_secs(20));
    let text = place.log();
    assert_eq!(status.code(), Some(1), "{text}");
    assert!(text.contains(why), "{text}");
    assert!(!text.contains("does not know that name"), "{text}");
    assert_eq!(mounted_source(&place.mount()), None);
    assert_eq!(contents(&place.state()), before);
}

/// The directories in `state` whose names start with `lost-`.
pub fn lost(state: &Path) -> Vec<PathBuf> {
    fs::read_dir(state)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap();
            name.to_str().unwrap().starts_with("lost-")
        })
        .collect()
}

/// What is there that was in a file. A stop that leaves changes behind writes
/// two lists of them, which the next start puts there, too.
pub fn lost_bytes(state: &Path) -> Vec<PathBuf> {
    let files = lost(state).into_iter().flat_map(|dir| contents(&dir));
    let files = files.filter(|(path, _)| !path.is_dir());
    let list = |path: &PathBuf| path.ends_with("manifest") || path.ends_with("origins");
    files
        .map(|(path, _)| path)
        .filter(|path| !list(path))
        .collect()
}

#[test]
fn after_a_clean_stop_of_jjfsd_it_starts_and_shows_the_same_times() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let times = || {
        ["a.txt", "src", "src/lib.rs", "link"].map(|name| {
            let stat = fs::symlink_metadata(place.mount().join(name)).unwrap();
            stat.modified().unwrap()
        })
    };
    let legacy = place.start(Which::Legacy, &server);
    let shown = times();
    end_default(legacy);

    let state = || {
        let mut state = contents(&place.state());
        state.remove(&place.state().join("clean-times"));
        state
    };
    let before = state();
    let new = || {
        let path = place.mount().join("src/main.rs");
        fs::metadata(path).unwrap().modified().unwrap()
    };
    let core = place.start(Which::CoreVfs, &server);
    assert_eq!(times(), shown);
    // A file that the first one never showed.
    let first = new();
    stop(core);
    // It keeps times, and nothing else.
    assert_eq!(state(), before);

    let core = place.start(Which::CoreVfs, &server);
    assert_eq!(new(), first);
    stop(core);
    let legacy = place.start(Which::Legacy, &server);
    assert_eq!(times(), shown);
    assert_eq!(new(), first);
    end_default(legacy);
    assert!(lost(&place.state()).is_empty());
}

/// A launcher can give the state directory of one workspace to another.
#[test]
fn neither_starts_on_the_state_directory_of_another_workspace() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = writable::start(&place, &server);
    fs::write(place.mount().join("a.txt"), "changed").unwrap();
    kill(ours);
    let owner = place.state().join("workspace");
    assert_eq!(fs::read_to_string(&owner).unwrap(), "repo/ws\n");
    // As the one of the server is `repo/ws`, let the directory be the other.
    fs::write(&owner, "repo/other\n").unwrap();

    let before = contents(&place.state());
    let socket = &server.daemon.socket;
    for mut command in [
        place.writable_command_to(socket, &place.state()),
        place.command(Which::Legacy, &server),
    ] {
        let log = place.log().len();
        let mut jjfsd = Jjfsd::spawn(&mut command, &place.mount());
        let status = exit_within(&mut jjfsd, Duration::from_secs(20));
        let text = &place.log()[log..];
        assert_eq!(status.code(), Some(1), "{text}");
        assert!(text.contains("of the workspace \"repo/other\""), "{text}");
        assert_eq!(mounted_source(&place.mount()), None);
        assert_eq!(contents(&place.state()), before);
    }
}

/// `make` compares times, so a file that changed must never look older than it
/// did in between, whichever jjfsd showed it.
#[test]
fn a_file_that_changed_under_ours_does_not_show_its_older_time_again() {
    if !can_mount() {
        return;
    }
    let old = Server::new(&Tree::new().file("a.txt", "one"));
    let new = Server::new(&Tree::new().file("a.txt", "two"));
    let place = Place::new();
    let shown = [
        (Which::Legacy, &old),
        (Which::CoreVfs, &new),
        (Which::Legacy, &old),
    ]
    .map(|(which, server)| {
        let jjfsd = place.start(which, server);
        let stat = fs::metadata(place.mount().join("a.txt")).unwrap();
        end(which, jjfsd);
        stat.modified().unwrap()
    });
    assert!(shown[0] < shown[1] && shown[1] < shown[2], "{shown:?}");
}

/// The refusal says where the bytes are and what the default jjfsd does with
/// them. Do what it says, and find them there.
#[test]
fn unsaved_changes_of_a_killed_jjfsd_are_refused_and_can_still_be_saved() {
    if !can_mount() {
        return;
    }
    for (what, name, bytes) in [
        ("a new file", "new", "new"),
        ("a changed file", "a.txt", "changed"),
        ("an empty new file", "new", ""),
    ] {
        let server = Server::new(&workspace_tree());
        let place = Place::new();
        let mut legacy = place.start(Which::Legacy, &server);
        fs::write(place.mount().join(name), bytes).unwrap();
        legacy.kill().unwrap();
        // The guard removes the dead mount.
        drop(legacy);

        eprintln!("after {what}");
        expect_refused(&place, &server, "unsaved changes");
        let staging = place.state().join("staging");
        assert!(place.log().contains(staging.to_str().unwrap()));
        assert!(place.log().contains("lost-<seconds>"));
        assert!(!place.log().contains("shows them: start it"));
        end_default(place.start(Which::Legacy, &server));

        let lost = lost(&place.state());
        let [lost] = &lost[..] else {
            panic!("{what}: {lost:?}")
        };
        let origins = fs::read_to_string(lost.join("origins")).unwrap();
        let mut fields = origins.trim_end().split('\t');
        let kept = fields.next().unwrap();
        assert_eq!(fields.next_back(), Some(name), "{what}: {origins}");
        // A file that nobody wrote to has no bytes file.
        let found = fs::read_to_string(lost.join(kept));
        assert!(found.is_ok() || bytes.is_empty(), "{what}: {found:?}");
        assert_eq!(found.unwrap_or_default(), bytes);

        // Ours starts then, and does not keep quiet about them.
        assert!(!place.log().contains("copy back by hand what you need"));
        let core = place.start(Which::CoreVfs, &server);
        let shown = fs::read(place.mount().join("a.txt")).unwrap();
        assert_eq!(shown, b"alpha");
        assert!(place.log().contains(lost.to_str().unwrap()));
        assert!(place.log().contains("copy back by hand what you need"));
        stop(core);
    }
}

/// A deletion that no snapshot has seen leaves no trace if jjfsd is killed. The
/// default jjfsd shows the file again after a restart, too, so ours hides
/// nothing that it would show.
#[test]
fn a_lost_deletion_is_shown_as_the_default_jjfsd_shows_it() {
    if !can_mount() {
        return;
    }
    let changes: [fn(&Path); 2] = [
        |mount| fs::remove_file(mount.join("a.txt")).unwrap(),
        |mount| fs::rename(mount.join("a.txt"), mount.join("b.txt")).unwrap(),
    ];
    for change in changes {
        let server = Server::new(&workspace_tree());
        let place = Place::new();
        let mut legacy = place.start(Which::Legacy, &server);
        change(&place.mount());
        legacy.kill().unwrap();
        drop(legacy);
        let shown = [Which::CoreVfs, Which::Legacy].map(|which| {
            let jjfsd = place.start(which, &server);
            let names = ["a.txt", "b.txt"].map(|name| place.mount().join(name).exists());
            end(which, jjfsd);
            names
        });
        assert_eq!(shown[0], shown[1]);
        assert_eq!(shown[0], [true, false]);
    }
}

#[test]
fn ignored_files_are_refused_and_kept() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let output = place.mount().join("target/out");
    let legacy = place.start(Which::Legacy, &server);
    fs::create_dir(place.mount().join("target")).unwrap();
    fs::write(&output, "built").unwrap();
    end_default(legacy);

    expect_refused(
        &place,
        &server,
        "shows them: start it with the same arguments",
    );
    assert!(!place.log().contains("lost-"), "{}", place.log());
    let legacy = place.start(Which::Legacy, &server);
    assert_eq!(fs::read(&output).unwrap(), b"built");
    end_default(legacy);
}

#[test]
fn a_state_directory_in_use_is_refused_both_ways() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    for (first, second) in [
        (Which::Legacy, Which::CoreVfs),
        (Which::CoreVfs, Which::Legacy),
    ] {
        let place = Place::new();
        let running = place.start(first, &server);
        expect_in_use(second, &server, &place.state());
        assert_eq!(fs::read(place.mount().join("a.txt")).unwrap(), b"alpha");
        end(first, running);
    }
}

#[test]
fn nothing_is_mounted_before_the_settings() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let replies = &server.daemon.fake.settings_replies;
    let other = crate::grpc_common::SettingsReply::version("0.0.1");
    replies.lock().unwrap().push_back(other);
    let mut command = place.command(Which::CoreVfs, &server);
    let mut jjfsd = Jjfsd::spawn(&mut command, &place.mount());
    let status = exit_within(&mut jjfsd, Duration::from_secs(20));
    assert_eq!(status.code(), Some(1));
    assert!(place.log().contains("0.0.1"), "{}", place.log());
    assert!(!place.log().contains("mounted"), "{}", place.log());
}

/// Whatever fails at the first attach ends the start, instead of a process that
/// tries again without end and serves nothing.
#[test]
fn a_control_stream_that_never_attaches_ends_the_start() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    *server.daemon.fake.control_fail.lock().unwrap() = Some(tonic::Code::Unavailable);
    let place = Place::new();
    let mut command = place.command(Which::CoreVfs, &server);
    let mut jjfsd = Jjfsd::spawn(&mut command, &place.mount());
    let status = exit_within(&mut jjfsd, Duration::from_secs(20));
    assert_eq!(status.code(), Some(1));
    assert!(!place.log().contains("mounted"), "{}", place.log());
}

/// The modification times of some names of [`workspace_tree`].
fn times(place: &Place) -> [SystemTime; 4] {
    ["a.txt", "src", "src/lib.rs", "link"].map(|name| {
        let stat = fs::symlink_metadata(place.mount().join(name)).unwrap();
        stat.modified().unwrap()
    })
}

#[test]
fn a_writable_mount_shows_the_times_of_the_read_only_one_before_it() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let set_aside = place.state().join("lost-1/staging/1");
    fs::create_dir_all(set_aside.parent().unwrap()).unwrap();
    fs::write(&set_aside, "aside").unwrap();

    let read_only = place.start(Which::CoreVfs, &server);
    let shown = times(&place);
    stop(read_only);
    let mut names: Vec<_> = fs::read_dir(place.state())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["clean-times", "lock", "lost-1"]);

    let ours = writable::start(&place, &server);
    assert_eq!(times(&place), shown);
    assert!(!place.log().contains(BROUGHT_BACK), "{}", place.log());
    stop(ours);
    stop(place.start(Which::CoreVfs, &server));
    assert_eq!(fs::read(&set_aside).unwrap(), b"aside");
    assert_eq!(lost(&place.state()).len(), 1);
}

/// What a writable start says if it shows changes that no commit has.
const BROUGHT_BACK: &str = "are at their places again";

/// It leaves files of its own in the state directory. None is a change.
#[test]
fn a_read_only_mount_follows_a_writable_one_without_changes() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = writable::start(&place, &server);
    let shown = times(&place);
    let target = place.mount().join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("out"), "built").unwrap();
    fs::remove_dir_all(&target).unwrap();
    stop(ours);

    let read_only = place.start(Which::CoreVfs, &server);
    assert_eq!(times(&place), shown);
    assert!(!target.exists());
    stop(read_only);
}

#[test]
fn a_read_only_mount_refuses_what_a_writable_one_left() {
    if !can_mount() {
        return;
    }
    for (name, is_change) in [("new", true), ("a.txt", true), ("target/out", false)] {
        for killed in [true, false] {
            eprintln!("{name}, killed: {killed}");
            let server = Server::new(&workspace_tree());
            let place = Place::new();
            let path = place.mount().join(name);
            let ours = writable::start(&place, &server);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "left").unwrap();
            match (killed, is_change) {
                (true, _) => kill(ours),
                (false, true) => stop_and_hear_of(Left::Changes, &place, ours),
                (false, false) => stop(ours),
            }
            expect_refused(&place, &server, "it holds, or may hold, local changes");

            let ours = writable::start(&place, &server);
            assert_eq!(fs::read(&path).unwrap(), b"left");
            // It says so once, after a look that can take a moment.
            let told = || place.log().matches(BROUGHT_BACK).count();
            let begun = Instant::now();
            while is_change && told() == 0 && begun.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(told(), usize::from(is_change), "{}", place.log());
            kill(ours);
        }
    }
}
