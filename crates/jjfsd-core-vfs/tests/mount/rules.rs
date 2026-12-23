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
//! of the tree and the excludes of the user, which jj-daemon sends.

use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;
use std::time::SystemTime;

use jjfsd_proto::v1alpha::ControlFromDaemon;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;

use crate::checkouts::checkout;
use crate::checkouts::end_which;
use crate::checkouts::seen;
use crate::checkouts::start_which;
use crate::checkouts::with_changes;
use crate::fixture::Tree;
use crate::grpc_common::Session;
use crate::grpc_common::SettingsReply;
use crate::snapshots::attached;
use crate::snapshots::excluding;
use crate::snapshots::snapshot;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::end_with;
use crate::writable::shown;
use crate::writing::kill;

type Steps = Vec<(&'static str, String)>;

fn send_excludes(session: &Session, rules: &str) {
    let SettingsReply::Settings(settings) = excluding(rules) else {
        panic!("no settings");
    };
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::Settings(settings)),
        ..Default::default()
    });
}

fn with_excludes(tree: &Tree, rules: &str) -> Server {
    let server = Server::new(tree);
    *server.daemon.fake.settings_default.lock().unwrap() = Some(excluding(rules));
    server
}

/// Runs `session` with both and compares each step.
fn same_as_the_default(session: fn(Which) -> Steps) -> Steps {
    let (ours, legacy) = std::thread::scope(|scope| {
        let ours = scope.spawn(|| session(Which::CoreVfs));
        let legacy = scope.spawn(|| session(Which::Legacy));
        (ours.join().unwrap(), legacy.join().unwrap())
    });
    assert_eq!(ours.len(), legacy.len());
    for ((step, ours), (_, legacy)) in ours.iter().zip(&legacy) {
        assert!(ours == legacy, "{step}\nours: {ours}\nlegacy: {legacy}");
    }
    ours
}

/// Files, symlinks and hard links that rules begin and cease to ignore.
fn rules_that_change(which: Which) -> Steps {
    let base = Tree::new()
        .file(".gitignore", "*.log\nbuild/\n")
        .file("a.txt", "alpha")
        .file("committed.log", "committed")
        .file("sub/.gitignore", "*.tmp\n")
        .file("sub/f", "f");
    let mut server = with_excludes(&base, "*.user\n*.both\n");
    let place = Place::new();
    let jjfsd = start_which(which, &place, &server);
    let mut session = attached(&mut server);
    let at = |name: &str| place.mount().join(name);
    let mut steps = Vec::new();

    fs::create_dir_all(at("build/deep")).unwrap();
    for name in ["x.log", "sub/y.tmp", "z.user", "build/deep/out", "plain"] {
        fs::write(at(name), name).unwrap();
    }
    fs::write(at("committed.log"), "changed").unwrap();
    fs::set_permissions(at("z.user"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("nowhere", at("soft.user")).unwrap();
    // One file, whose names different rules ignore.
    for name in ["sub/two.both", "build/three", "four.log"] {
        fs::hard_link(at("z.user"), at(name)).unwrap();
    }
    steps.push(("ignored", seen(&server, &mut session, &place)));

    send_excludes(&session, "*.both\n");
    steps.push(("fewer excludes", seen(&server, &mut session, &place)));
    // The tracked name is a file of its own now.
    fs::write(at("z.user"), "through the tracked name").unwrap();
    fs::write(at("four.log"), "through an ignored one").unwrap();
    assert_eq!(
        fs::metadata(at("four.log")).unwrap().nlink(),
        3,
        "{which:?}"
    );
    steps.push(("both written", seen(&server, &mut session, &place)));

    fs::write(at(".gitignore"), "build/\n").unwrap();
    steps.push(("fewer rules", seen(&server, &mut session, &place)));
    // What a snapshot has reported stays tracked.
    fs::write(at(".gitignore"), "*.log\n*.new\n").unwrap();
    fs::write(at("sub/.gitignore"), "").unwrap();
    fs::write(at("late.new"), "late").unwrap();
    fs::write(at("late.log"), "late").unwrap();
    steps.push(("other rules", seen(&server, &mut session, &place)));
    send_excludes(&session, "late.*\nplain\n*.both\n");
    steps.push(("more excludes", seen(&server, &mut session, &place)));

    if which == Which::CoreVfs {
        // The default one sets aside what no checkout has applied.
        let before = shown(&place);
        kill(jjfsd);
        let jjfsd = start_which(which, &place, &server);
        assert_eq!(shown(&place), before);
        end_with(Left::Changes, which, &place, &server, jjfsd);
    } else {
        end_which(which, jjfsd);
    }
    steps
}

#[test]
fn rules_that_change_count_as_with_the_default_jjfsd() {
    if !can_mount() {
        return;
    }
    let steps = same_as_the_default(rules_that_change);
    let of = |step: &str| &steps.iter().find(|(name, _)| *name == step).unwrap().1;
    let reports = |step: &str, name: &str| of(step).contains(&format!("\"{name}\": ("));
    assert!(!reports("ignored", "z.user"));
    assert!(reports("fewer excludes", "z.user"));
    assert!(!reports("fewer excludes", "four.log"));
    assert!(reports("fewer rules", "four.log"));
}

/// Checkouts of commits with another `.gitignore`.
fn rules_that_a_checkout_brings(which: Which) -> Steps {
    let base = Tree::new()
        .file(".gitignore", "*.log\n")
        .file("a.txt", "alpha")
        .file("sub/f", "f");
    let mut server = with_excludes(&base, "*.user\n");
    let place = Place::new();
    let jjfsd = start_which(which, &place, &server);
    let mut session = attached(&mut server);
    let at = |name: &str| place.mount().join(name);
    let mut steps = Vec::new();
    for name in ["x.log", "sub/y.log", "z.user", "o.tmp"] {
        fs::write(at(name), name).unwrap();
    }
    fs::hard_link(at("x.log"), at("sub/x.user")).unwrap();
    let first = snapshot(&server, &mut session).unwrap();
    let committed = with_changes(&server, &base, &first);

    // Written after the snapshot, one of them ignored by the new rules.
    for name in ["late.tmp", "late.log", "sub/late"] {
        fs::write(at(name), name).unwrap();
    }
    let other = committed
        .clone()
        .without(".gitignore")
        .file(".gitignore", "*.tmp\n")
        .file("sub/.gitignore", "*.log\n");
    let root = other.load(&server.daemon.fake);
    let keep = Some(first.snapshot_gen);
    checkout(&server, &mut session, &root, keep, &[]).unwrap();
    steps.push(("other rules", seen(&server, &mut session, &place)));
    fs::write(at("sub/x.user"), "still ignored").unwrap();
    for name in ["new.tmp", "new.log", "sub/new.log"] {
        fs::write(at(name), name).unwrap();
    }
    let second = snapshot(&server, &mut session).unwrap();
    let committed = with_changes(&server, &other, &second);

    let bare = committed
        .clone()
        .without(".gitignore")
        .without("sub/.gitignore");
    let root = bare.load(&server.daemon.fake);
    let keep = Some(second.snapshot_gen);
    checkout(&server, &mut session, &root, keep, &[]).unwrap();
    steps.push(("no rules", seen(&server, &mut session, &place)));
    let third = snapshot(&server, &mut session).unwrap();

    let root = base.load(&server.daemon.fake);
    let keep = Some(third.snapshot_gen);
    checkout(&server, &mut session, &root, keep, &[]).unwrap();
    fs::write(at("last.log"), "last").unwrap();
    steps.push(("back", seen(&server, &mut session, &place)));
    end_which(which, jjfsd);
    steps
}

#[test]
fn rules_that_a_checkout_brings_count_as_with_the_default_jjfsd() {
    if !can_mount() {
        return;
    }
    let steps = same_as_the_default(rules_that_a_checkout_brings);
    let of = |step: usize| &steps[step].1;
    assert!(of(0).contains("\"x.log\": ("), "{}", of(0));
    assert!(!of(0).contains("\"sub/y.log\": ("), "{}", of(0));
    assert!(of(1).contains("\"sub/y.log\": ("), "{}", of(1));
    assert!(of(1).contains("still ignored"), "{}", of(1));
}

/// Nobody wrote to a name that a snapshot gives a file of its own. The default
/// jjfsd shows the time of the snapshot.
#[test]
fn a_link_that_is_not_ignored_any_more_keeps_its_time() {
    if !can_mount() {
        return;
    }
    let base = Tree::new().file(".gitignore", "build/\n");
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    for which in [Which::Legacy, Which::CoreVfs] {
        let mut server = with_excludes(&base, "*.user\n");
        let place = Place::new();
        let mut jjfsd = start_which(which, &place, &server);
        let mut session = attached(&mut server);
        let at = |name: &str| place.mount().join(name);
        fs::create_dir(at("build")).unwrap();
        fs::write(at("build/x"), "x").unwrap();
        let file = fs::File::options().write(true).open(at("build/x"));
        file.unwrap().set_modified(old).unwrap();
        fs::hard_link(at("build/x"), at("x.user")).unwrap();
        send_excludes(&session, "");
        snapshot(&server, &mut session).unwrap();
        let time = |name: &str| fs::metadata(at(name)).unwrap().modified().unwrap();
        assert_eq!(fs::metadata(at("x.user")).unwrap().nlink(), 1, "{which:?}");
        assert_eq!(time("build/x"), old, "{which:?}");
        assert_eq!(time("x.user") == old, which == Which::CoreVfs, "{which:?}");
        if which == Which::CoreVfs {
            kill(jjfsd);
            jjfsd = start_which(which, &place, &server);
            assert_eq!(time("x.user"), old);
        }
        end_with(Left::Unchecked, which, &place, &server, jjfsd);
    }
}
