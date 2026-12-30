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

//! A mount that takes changes: the changes that an earlier jjfsd left are
//! served, and what is not supported is refused. [`crate::writing`] has the
//! changes of files, [`crate::naming`] those of names.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use jjfsd_proto::v1alpha::CheckoutRequest;
use jjfsd_proto::v1alpha::ControlFromDaemon;
use jjfsd_proto::v1alpha::SnapshotRequest;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromJjfsd;
use tokio::sync::Notify;

use crate::changes_refused::attempts;
use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::grpc_common::Session;
use crate::grpc_common::SettingsReply;
use crate::jjfsd_guard::Jjfsd;
use crate::left_behind::left;
use crate::state_directory::lost;
use crate::state_directory::lost_bytes;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::contents;
use crate::subject::end_default;
use crate::subject::exit_within;
use crate::subject::expect_in_use;
use crate::subject::mounted_source;
use crate::subject::stop;
use crate::subject::stop_with;
use crate::writing::kill;

pub fn command(place: &Place, server: &Server) -> Command {
    place.writable_command_to(&server.daemon.socket, &place.state())
}

/// Its stop does not wait long, as no test here takes a snapshot meanwhile.
pub fn start(place: &Place, server: &Server) -> Jjfsd {
    let mut command = command(place, server);
    place.start_command(Which::CoreVfs, command.args(["--shutdown-wait", "1"]))
}

/// A place with ignored files in `target`, as [`with_ignored_files`] makes
/// them.
fn with_recorded_files() -> Place {
    left("built")
}

/// A place where the default jjfsd has made ignored files, in `target`.
fn with_ignored_files(server: &Server) -> Place {
    let place = Place::new();
    let legacy = place.start(Which::Legacy, server);
    let target = place.mount().join("target");
    fs::create_dir_all(target.join("deep")).unwrap();
    fs::write(target.join("out"), "built").unwrap();
    fs::write(target.join("deep/secret"), "mine").unwrap();
    let private = fs::Permissions::from_mode(0o600);
    fs::set_permissions(target.join("deep/secret"), private).unwrap();
    fs::hard_link(target.join("out"), target.join("deep/again")).unwrap();
    std::os::unix::fs::symlink("out", target.join("latest")).unwrap();
    fs::write(target.join("large"), vec![7; 3 << 20]).unwrap();
    end_default(legacy);
    place
}

/// Every path below the mount, with its mode, link count, and bytes.
pub fn shown(place: &Place) -> Vec<(String, u32, u64, Vec<u8>)> {
    let mount = place.mount();
    contents(&mount)
        .into_iter()
        .map(|(path, (bytes, _))| {
            let stat = fs::symlink_metadata(&path).unwrap();
            let name = path.strip_prefix(&mount).unwrap().display().to_string();
            (name, stat.mode(), stat.nlink(), bytes)
        })
        .collect()
}

#[test]
fn ignored_files_are_served_and_unfinished_changes_are_refused() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = with_recorded_files();
    let legacy = place.start(Which::Legacy, &server);
    let expected = shown(&place);
    // The kernel looks at the mode of `.jj` before it asks for the change. It
    // does not stop root, who gets the refusal of the jjfsd that runs.
    let in_jj = if rustix::process::geteuid().is_root() {
        libc::EPERM
    } else {
        libc::EACCES
    };
    let jj = place.mount().join(".jj");
    for name in ["new", "working_copy/type"] {
        let error = fs::write(jj.join(name), "").unwrap_err();
        assert_eq!(error.raw_os_error(), Some(in_jj), "{name}");
    }
    end_default(legacy);
    let secret = expected
        .iter()
        .find(|(name, ..)| name == "target/deep/secret");
    let (_, mode, _, bytes) = secret.unwrap();
    assert_eq!((mode & 0o777, &bytes[..]), (0o600, &b"mine"[..]));

    let ours = start(&place, &server);
    let target = place.mount().join("target");
    assert_eq!(shown(&place), expected);
    let mut attempts = attempts(&place.mount());
    attempts.push((
        "fsync an ignored file",
        fs::File::open(target.join("out")).and_then(|file| file.sync_all()),
    ));
    for (what, result) in attempts {
        if CHANGES_OF_A_FILE.contains(&what) {
            result.expect(what);
            continue;
        }
        let error: io::Error = result.expect_err(what);
        let expected = match what {
            // As by the default one: `a.txt` is not ignored.
            "hard link" => libc::EPERM,
            "write into .jj" | "create in .jj" => in_jj,
            _ => libc::EACCES,
        };
        assert_eq!(error.raw_os_error(), Some(expected), "{what}");
    }
    // The truncating open and the chmod among them.
    let mut expected = expected;
    let changed = expected.iter_mut().find(|(name, ..)| name == "a.txt");
    let (_, mode, _, bytes) = changed.unwrap();
    (*mode, *bytes) = (libc::S_IFREG | 0o755, Vec::new());
    assert_eq!(shown(&place), expected);
    let log = place.log();
    assert!(!log.contains("unfinished"), "{log}");
    expect_in_use(Which::Legacy, &server, &place.state());
    expect_in_use(Which::CoreVfs, &server, &place.state());
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);

    let legacy = place.start(Which::Legacy, &server);
    assert_eq!(shown(&place), expected);
    expect_in_use_by_writable(&server, &place.state());
    end_default(legacy);
    assert!(lost_bytes(&place.state()).is_empty());
}

/// Those of [`attempts`] that leave every name as it is.
const CHANGES_OF_A_FILE: [&str; 7] = [
    "write",
    "read and write",
    "append",
    "truncating open",
    "chmod",
    "set times",
    "fsync an ignored file",
];

fn expect_in_use_by_writable(server: &Server, state: &Path) {
    let own = Place::new();
    let mut command = own.writable_command_to(&server.daemon.socket, state);
    let mut jjfsd = Jjfsd::spawn(&mut command, &own.mount());
    let status = exit_within(&mut jjfsd, Duration::from_secs(20));
    assert_eq!(status.code(), Some(1), "{}", own.log());
    assert!(own.log().contains("another jjfsd uses"), "{}", own.log());
}

/// "Nothing changed" would be a lie that costs the change.
/// The same id would tell jj-daemon that this process still has every change
/// of the one before. Deletions are in no record, so it may not have them, as
/// with the default jjfsd.
#[test]
fn each_start_attaches_with_another_instance_id() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&workspace_tree());
    let place = Place::new();
    let mut ids = Vec::new();
    for which in [Which::Legacy, Which::CoreVfs, Which::CoreVfs, Which::Legacy] {
        let mut jjfsd = match which {
            Which::Legacy => place.start(which, &server),
            Which::CoreVfs => start(&place, &server),
        };
        let attach = server.runtime.block_on(async {
            let mut session = server.daemon.next_session().await;
            session.next().await.msg
        });
        let Some(FromJjfsd::Attach(attach)) = attach else {
            panic!("expected attach, got {attach:?}");
        };
        assert_eq!(attach.instance_id.len(), 32);
        assert!(!ids.contains(&attach.instance_id), "{which:?} kept its id");
        ids.push(attach.instance_id);
        jjfsd.kill().unwrap();
    }
}

/// The attach of `session`, and whether a change is announced after it.
pub async fn attach_announces(session: &mut Session) -> bool {
    let attach = session.next().await.msg;
    assert!(matches!(attach, Some(FromJjfsd::Attach(_))), "{attach:?}");
    let Ok(message) = tokio::time::timeout(Duration::from_secs(2), session.next()).await else {
        return false;
    };
    let is_announcement = matches!(message.msg, Some(FromJjfsd::WorkspaceDirty(_)));
    assert!(is_announcement, "{message:?}");
    true
}

/// The settings come late, and once more after the stream broke.
#[test]
fn only_a_change_that_was_left_is_announced() {
    if !can_mount() {
        return;
    }
    for (name, expected) in [("target/more", false), ("new.txt", true)] {
        let mut server = Server::new(&workspace_tree());
        let place = with_recorded_files();
        let ours = start(&place, &server);
        fs::write(place.mount().join(name), "left").unwrap();
        kill(ours);
        server.runtime.block_on(server.daemon.next_session());
        let late = Arc::new(Notify::new());
        let replies = &server.daemon.fake.settings_replies;
        let held = SettingsReply::Held(late.clone());
        replies.lock().unwrap().push_back(held);
        let mut ours = Jjfsd::spawn(&mut command(&place, &server), &place.mount());
        server.runtime.block_on(async {
            let mut session = server.daemon.next_session().await;
            let attach = session.next().await.msg;
            assert!(matches!(attach, Some(FromJjfsd::Attach(_))), "{attach:?}");
            let silent = session.silent_for(Duration::from_millis(500)).await;
            assert!(silent, "{name}: before the settings");
            late.notify_one();
            let silent = session.silent_for(Duration::from_secs(2)).await;
            assert_eq!(silent, !expected, "{name}");
            session.break_stream();
            let mut session = server.daemon.next_session().await;
            let announced = attach_announces(&mut session).await;
            assert_eq!(announced, expected, "{name}: after the stream broke");
        });
        ours.kill().unwrap();
        ours.wait().unwrap();
    }
}

#[test]
fn ignored_files_that_were_left_are_neither_announced_nor_reported() {
    if !can_mount() {
        return;
    }
    let tree = workspace_tree();
    let mut server = Server::new(&tree);
    let place = with_ignored_files(&server);
    server.runtime.block_on(server.daemon.next_session());
    let root = tree.load(&server.daemon.fake);
    let ours = start(&place, &server);
    let requests = [
        ToJjfsd::SnapshotRequest(SnapshotRequest {
            request_id: 7,
            workspace: None,
        }),
        ToJjfsd::CheckoutRequest(CheckoutRequest {
            request_id: 7,
            root_tree_id: root,
            ..Default::default()
        }),
    ];
    server.runtime.block_on(async {
        let mut session = server.daemon.next_session().await;
        assert!(matches!(
            session.next().await.msg,
            Some(FromJjfsd::Attach(_))
        ));
        assert!(session.silent_for(Duration::from_secs(2)).await);
        for request in requests {
            session.send(ControlFromDaemon {
                msg: Some(request.clone()),
                ..Default::default()
            });
            let answer = session.next().await.msg;
            if matches!(request, ToJjfsd::SnapshotRequest(_)) {
                // What was left are ignored files.
                let Some(FromJjfsd::SnapshotResult(result)) = answer else {
                    panic!("no snapshot: {answer:?}");
                };
                assert_eq!(result.entries, []);
                continue;
            }
            let Some(FromJjfsd::CheckoutDone(done)) = answer else {
                panic!("no checkout: {answer:?}");
            };
            assert_eq!(done.request_id, 7);
        }
    });
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
}

/// The default jjfsd refuses these, too, and neither changes them.
#[test]
fn an_index_that_cannot_be_read_ends_the_start() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = with_recorded_files();
    let index = place.state().join("overlay/index");
    let good = fs::read(&index).unwrap();
    let refused = |why: &str| {
        let before = contents(&place.state());
        let mut jjfsd = Jjfsd::spawn(&mut command(&place, &server), &place.mount());
        let status = exit_within(&mut jjfsd, Duration::from_secs(20));
        assert_eq!(status.code(), Some(1), "{}", place.log());
        assert!(place.log().contains(why), "{}", place.log());
        assert_eq!(mounted_source(&place.mount()), None);
        assert_eq!(contents(&place.state()), before);
    };
    let text = String::from_utf8(good.clone()).unwrap();
    let (first, rest) = text.split_once('\n').unwrap();
    let digit = first.rfind(|c: char| c.is_ascii_digit()).unwrap();
    let newer = format!("{}9{}\n{rest}", &first[..digit], &first[digit + 1..]);
    fs::write(&index, newer).unwrap();
    refused("newer");
    fs::write(&index, &good).unwrap();
    fs::set_permissions(&index, fs::Permissions::from_mode(0o0)).unwrap();
    if fs::File::open(&index).is_err() {
        let before = place.log().len();
        let mut jjfsd = Jjfsd::spawn(&mut command(&place, &server), &place.mount());
        let status = exit_within(&mut jjfsd, Duration::from_secs(20));
        assert_eq!(status.code(), Some(1));
        assert!(
            place.log()[before..].contains("ermission denied"),
            "{}",
            place.log()
        );
    }
    fs::set_permissions(&index, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read(&index).unwrap(), good);
    let ours = start(&place, &server);
    assert_eq!(
        fs::read(place.mount().join("target/out")).unwrap(),
        b"built"
    );
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
}

/// However far a start gets, the next one finds everything.
#[test]
fn a_start_that_is_killed_loses_nothing() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = with_recorded_files();
    let ours = start(&place, &server);
    let expected = shown(&place);
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
    let mut mounted = 0;
    for step in 0..30 {
        let mut ours = Jjfsd::spawn(&mut command(&place, &server), &place.mount());
        std::thread::sleep(Duration::from_millis(step * 4));
        mounted += usize::from(mounted_source(&place.mount()).is_some());
        ours.kill().unwrap();
        // The guard removes the dead mount.
        drop(ours);
    }
    eprintln!("{mounted} of 30 were mounted when they were killed");
    let ours = start(&place, &server);
    assert_eq!(shown(&place), expected);
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
    assert!(lost(&place.state()).is_empty());
}

/// With too few descriptors it does not start, or a read fails. It never shows
/// less than there is.
#[test]
fn too_few_open_files_hide_nothing() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = with_recorded_files();
    let ours = start(&place, &server);
    let expected = shown(&place);
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
    let mut ran = 0;
    for limit in [8, 12, 16, 20, 24, 28, 32, 40] {
        let plain = command(&place, &server);
        let mut limited = Command::new("prlimit");
        limited.arg(format!("--nofile={limit}:{limit}")).arg("--");
        limited.arg(plain.get_program()).args(plain.get_args());
        limited.stderr(
            fs::File::options()
                .append(true)
                .open(place.log_path())
                .unwrap(),
        );
        let mut ours = Jjfsd::spawn(&mut limited, &place.mount());
        let since = std::time::Instant::now();
        let ended = loop {
            if let Some(status) = ours.try_wait().unwrap() {
                break Some(status);
            }
            if mounted_source(&place.mount()).is_some() {
                break None;
            }
            assert!(
                since.elapsed() < Duration::from_secs(30),
                "{limit}: neither"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        if ended.is_none() {
            ran += 1;
            for (name, _, _, bytes) in &expected {
                let path = place.mount().join(name);
                match fs::symlink_metadata(&path) {
                    Ok(stat) if stat.is_file() => match fs::read(&path) {
                        Ok(read) => assert_eq!(&read, bytes, "{limit}: {name}"),
                        Err(error) => eprintln!("{limit}: {name}: {error}"),
                    },
                    Ok(_) => {}
                    Err(error) => {
                        assert_ne!(error.kind(), io::ErrorKind::NotFound, "{limit}: {name}");
                    }
                }
            }
        }
        eprintln!("limit {limit}: {ended:?}");
        ours.kill().unwrap();
        drop(ours);
        assert!(lost(&place.state()).is_empty(), "{limit}: {}", place.log());
    }
    assert!(ran > 0, "none was mounted");
    let ours = start(&place, &server);
    assert_eq!(shown(&place), expected);
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
}

/// An unread directory with ignored files needs jj-daemon at the start only for
/// link counts, so one that does not answer must not hold it up for long.
#[test]
fn an_unreadable_directory_does_not_end_the_start() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = with_recorded_files();
    let fails = &server.daemon.fake.read_tree_status;
    *fails.lock().unwrap() = Some(tonic::Code::Unavailable);
    let ours = start(&place, &server);
    assert!(
        fs::read_dir(place.mount())
            .and_then(|mut dir| dir.next().unwrap())
            .is_err()
    );
    *fails.lock().unwrap() = None;
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(
        fs::read(place.mount().join("target/deep/again")).unwrap(),
        b"built"
    );
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
}

/// An edit that the index has is served on top of the tree. Of a file with
/// several names the tree's one wins, and the others keep the bytes.
#[test]
fn an_ignored_file_that_the_tree_has_now_is_served_as_a_change() {
    if !can_mount() {
        return;
    }
    let place = with_recorded_files();
    let tracked = Tree::new()
        .file("target/large", "committed")
        .file("target/out", "committed")
        .file("target/b", "b");
    let server = Server::new(&tracked);
    let ours = start(&place, &server);
    let read = |name: &str| fs::read(place.mount().join("target").join(name)).unwrap();
    assert_eq!(read("large"), vec![7; 3 << 20]);
    assert_eq!(read("out"), b"committed");
    assert_eq!(read("deep/again"), b"built");
    assert_eq!(read("b"), b"b");
    let expected = shown(&place);
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
    let legacy = place.start(Which::Legacy, &server);
    assert_eq!(shown(&place), expected);
    end_default(legacy);
}

/// No record names a change that the default jjfsd took and no snapshot saw. It
/// is not served, but the bytes stay, and the log says where they are.
#[test]
fn changes_without_a_record_are_kept_and_named_in_the_log() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = left("two-changes");
    let ours = start(&place, &server);
    let dirs = lost(&place.state());
    let [dir] = &dirs[..] else { panic!("{dirs:?}") };
    let log = place.log();
    assert!(log.contains(dir.to_str().unwrap()), "{log}");
    let origins = fs::read_to_string(dir.join("origins")).unwrap();
    let mut kept: Vec<_> = origins
        .lines()
        .map(|line| {
            let (file, _) = line.split_once('\t').unwrap();
            let (_, name) = line.rsplit_once('\t').unwrap();
            (name, fs::read_to_string(dir.join(file)).unwrap())
        })
        .collect();
    kept.sort();
    let expected = [("a.txt", "changed"), ("new", "new bytes")];
    assert_eq!(kept, expected.map(|(name, bytes)| (name, bytes.to_owned())));
    assert_eq!(fs::read(place.mount().join("a.txt")).unwrap(), b"alpha");
    stop(ours);

    // A second start neither moves nor removes them.
    stop(start(&place, &server));
    assert_eq!(lost(&place.state()), dirs);
    assert_eq!(fs::read_to_string(dir.join("origins")).unwrap(), origins);
}

/// A crash can cut the last line that was written. The lines before it count,
/// and the bytes of the one that is gone are kept.
#[test]
fn an_index_with_a_cut_last_line_keeps_the_others() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = with_recorded_files();
    let ours = start(&place, &server);
    let mut expected = shown(&place);
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
    let index = place.state().join("overlay/index");
    let good = fs::read(&index).unwrap();

    // A fragment of one more line changes nothing.
    fs::write(&index, [&good[..], b"f\tcut"].concat()).unwrap();
    let ours = start(&place, &server);
    assert_eq!(shown(&place), expected);
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
    assert!(lost(&place.state()).is_empty());

    // The record of the large file, last and without its end.
    let text = String::from_utf8(good).unwrap();
    let (large, others): (Vec<_>, Vec<_>) = text.lines().partition(|line| line.contains("large"));
    let [large] = large[..] else { panic!("{text}") };
    let cut = format!("{}\n{}", others.join("\n"), &large[..large.len() - 3]);
    fs::write(&index, cut).unwrap();
    let ours = start(&place, &server);
    expected.retain(|(name, ..)| name != "target/large");
    assert_eq!(shown(&place), expected);
    let dirs = lost(&place.state());
    let [dir] = &dirs[..] else { panic!("{dirs:?}") };
    assert!(place.log().contains(dir.to_str().unwrap()));
    let kept = contents(dir);
    assert!(kept.values().any(|(bytes, _)| *bytes == vec![7; 3 << 20]));
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
}

/// The start sets the mode of the state directory itself, but not of what is in
/// it.
#[test]
fn a_state_directory_that_cannot_be_opened_ends_the_start() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = with_recorded_files();
    for closed in ["lock", "overlay", "overlay/data"] {
        eprintln!("without access to {closed}");
        let closed = place.state().join(closed);
        let mode = fs::metadata(&closed).unwrap().permissions();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o0)).unwrap();
        // For root it is open all the same.
        let applies = fs::File::open(&closed).is_err();
        if applies {
            let before = place.log().len();
            let mut jjfsd = Jjfsd::spawn(&mut command(&place, &server), &place.mount());
            let status = exit_within(&mut jjfsd, Duration::from_secs(20));
            let log = place.log()[before..].to_owned();
            fs::set_permissions(&closed, mode.clone()).unwrap();
            assert_eq!(status.code(), Some(1), "{log}");
            assert!(log.contains("ermission denied"), "{log}");
            assert_eq!(mounted_source(&place.mount()), None);
        }
        fs::set_permissions(&closed, mode).unwrap();
    }
    let ours = start(&place, &server);
    let out = fs::read(place.mount().join("target/out")).unwrap();
    assert_eq!(out, b"built");
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
    assert!(lost(&place.state()).is_empty());
}

/// Without a listing of the directory with the other name. The tree has that
/// directory, so it is not brought back with what is above it.
#[test]
fn a_link_count_is_right_at_the_first_look() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = left("linked");
    let one = place.mount().join("src/one.env");
    let two = place.mount().join("src/deep/two.env");
    let ours = start(&place, &server);
    let first = fs::metadata(&one).unwrap();
    assert_eq!(first.nlink(), 2);
    assert_eq!(fs::metadata(&two).unwrap().ino(), first.ino());
    assert_eq!(fs::read(&two).unwrap(), b"bytes");
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
}

#[test]
fn the_cause_of_an_unusable_state_directory_is_said_once() {
    if !can_mount() || rustix::process::geteuid().is_root() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = with_recorded_files();
    let closed = place.state().join("lock");
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let mut jjfsd = Jjfsd::spawn(&mut command(&place, &server), &place.mount());
    assert!(!exit_within(&mut jjfsd, Duration::from_secs(20)).success());
    let log = place.log();
    assert!(log.contains("cannot use --state-dir"), "{log}");
    assert_eq!(log.matches("Permission denied").count(), 1, "{log}");
}
