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

//! What the binary says about itself, and the arguments it refuses.

use std::fs;
use std::fs::File;
use std::path::Path;
use std::process::Command;
use std::process::Output;
use std::time::Duration;
use std::time::UNIX_EPOCH;

use crate::fixture::Tree;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::both_as_recorded;
use crate::subject::can_mount;
use crate::subject::check_fresh;
use crate::subject::output_of;
use crate::subject::stop;
use crate::writing::kill;

fn run(which: Which, args: &[&str]) -> Output {
    output_of(Command::new(which.binary()).args(args))
}

const WORKSPACE: [&str; 6] = [
    "--daemon-socket",
    "/nonexistent/daemon.sock",
    "--workspace",
    "repo/ws",
    "--mount",
    "/nonexistent",
];

#[test]
fn the_version_names_the_dispatcher() {
    let output = run(Which::CoreVfs, &["--version"]);
    assert_eq!(output.status.code(), Some(0));
    let text = String::from_utf8(output.stdout).unwrap();
    let expected = format!(
        "jjfsd {}\ndispatcher: core_vfs\njj-lib: {}\n",
        env!("CARGO_PKG_VERSION"),
        jjfsd::settings::JJ_LIB_VERSION
    );
    assert_eq!(text, expected);
}

fn help(which: Which) -> String {
    String::from_utf8(run(which, &["--help"]).stdout).unwrap()
}

#[test]
fn both_binaries_take_the_same_options() {
    const READ_ONLY: &str = "--read-only";
    let options = |which| -> Vec<String> {
        help(which)
            .lines()
            .map(str::trim_start)
            .filter(|line| line.starts_with('-'))
            .map(str::to_owned)
            .collect()
    };
    let mut ours = options(Which::CoreVfs);
    // Only this one has a mode that takes no changes.
    assert!(ours.iter().any(|option| option == READ_ONLY), "{ours:?}");
    ours.retain(|option| option != READ_ONLY);
    // Seven, and those for the help and the version.
    assert_eq!(ours.len(), 9, "{ours:?}");
    let text = |options: Vec<String>| options.join("\n") + "\n";
    both_as_recorded("options", &text(options(Which::Legacy)), &text(ours));
}

/// What the help of `jjfsd` promises and this binary does not do.
#[test]
fn the_help_is_about_this_binary() {
    let text = help(Which::CoreVfs);
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for wrong in ["staging", "lost-", "by default on Linux", "Changes nothing"] {
        assert!(!words.contains(wrong), "{wrong}: {text}");
    }
    for right in [
        "status is 3",
        "shows new and edited files again",
        "for reading only",
        "take none of them",
        "Turns FUSE passthrough off, so that jjfsd serves the reads and writes of ignored files",
        "Without this option it is on wherever the kernel allows it",
    ] {
        assert!(words.contains(right), "{right}: {text}");
    }
}

/// Whoever starts it without options works on the mount.
#[test]
fn a_mount_takes_changes_unless_it_is_told_only_to_read() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("file", "content"));
    let place = Place::new();
    let file = place.mount().join("file");
    let mut command = place.writable_command_to(&server.daemon.socket, &place.state());
    let jjfsd = place.start_command(Which::CoreVfs, &mut command);
    fs::write(&file, "changed").unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"changed");
    let log = place.log();
    assert!(log.contains("mounted read-write"), "{log}");
    assert!(!log.contains("unfinished"), "{log}");
    kill(jjfsd);

    let place = Place::new();
    let file = place.mount().join("file");
    let mut command = place.writable_command_to(&server.daemon.socket, &place.state());
    let jjfsd = place.start_command(Which::CoreVfs, command.arg("--read-only"));
    let refused = fs::write(&file, "changed").unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::EROFS));
    assert!(place.log().contains("mounted read-only"));
    stop(jjfsd);
}

#[test]
fn the_help_shows_how_to_only_read_and_the_old_option_is_an_error() {
    let text = help(Which::CoreVfs);
    let mut options = text.lines().map(str::trim_start);
    assert!(
        options.any(|line| line.starts_with("--read-only")),
        "{text}"
    );
    assert!(!text.contains("--writable"), "{text}");
    let output = run(Which::CoreVfs, &[&WORKSPACE[..], &["--writable"]].concat());
    let text = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(2), "{text}");
    assert!(text.contains("'--writable'"), "{text}");
}

/// The threads of fuser that read requests. It names them `fuser-<number>`.
fn request_threads(process: u32) -> usize {
    fs::read_dir(format!("/proc/{process}/task"))
        .unwrap()
        .filter_map(|task| fs::read_to_string(task.unwrap().path().join("comm")).ok())
        .filter(|name| {
            let number = name.trim().strip_prefix("fuser-");
            number.is_some_and(|number| number.parse::<u16>().is_ok())
        })
        .count()
}

#[test]
fn as_many_threads_read_requests_as_asked_for() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("file", "content"));
    for (threads, expected) in [(Some("1"), 1), (Some("3"), 3), (None, 8)] {
        let place = Place::new();
        let mut command = place.command_with_threads(Which::CoreVfs, &server, threads);
        let jjfsd = place.start_command(Which::CoreVfs, &mut command);
        assert_eq!(fs::read(place.mount().join("file")).unwrap(), b"content");
        assert_eq!(request_threads(jjfsd.id()), expected, "{threads:?}");
        stop(jjfsd);
    }
}

#[test]
fn a_number_of_threads_out_of_range_is_refused() {
    for threads in ["0", "65", "many"] {
        let args = [&WORKSPACE[..], &["--fuse-threads", threads]].concat();
        let output = run(Which::CoreVfs, &args);
        let text = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(2), "{text}");
    }
}

/// Whoever passes the default that `--help` prints gets what the default gives.
#[test]
fn the_defaults_that_the_help_prints_are_accepted() {
    let help = help(Which::CoreVfs);
    let (_, threads) = help.split_once("--fuse-threads <N>").unwrap();
    let (_, default) = threads.split_once("[default: ").unwrap();
    let (default, _) = default.split_once(']').unwrap();
    let args = [&WORKSPACE[..], &["--fuse-threads", default]].concat();
    let output = run(Which::CoreVfs, &args);
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(!text.contains("is not supported"), "{text}");
}

/// Cargo builds `jjfsd-legacy` only when it is asked to.
#[test]
fn a_default_jjfsd_from_older_sources_is_not_used() {
    let dir = tempfile::tempdir().unwrap();
    let (binary, sources) = (dir.path().join("jjfsd"), dir.path().join("src"));
    let set = |path: &Path, seconds| {
        let file = File::create(path).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    };
    let check = || check_fresh(&binary, std::slice::from_ref(&sources));
    fs::create_dir_all(sources.join("backends/tests")).unwrap();
    check().unwrap_err();
    set(&binary, 20);
    set(&sources.join("backends/file.rs"), 10);
    set(&sources.join("backends/tests/file.rs"), 30);
    assert_eq!(check(), Ok(()));
    set(&sources.join("backends/file.rs"), 30);
    let why = check().unwrap_err();
    assert!(why.contains("backends/file.rs"), "{why}");
}

/// Nobody can start the jjfsd of before by accident: what it mounts with is
/// not in the program at all, so no option and no variable can lead there.
#[test]
fn the_program_has_nothing_that_mounts_with_the_legacy_dispatcher() {
    // Its mount, its backends, its gate for changes and its `Control` handler.
    const LEGACY: [&str; 4] = [
        "fuser_adapter",
        "jj_directory",
        "GatedFilesystem",
        "JjControlHandler",
    ];
    let dir = tempfile::tempdir().unwrap();
    let found = |which: Which| {
        // The debug information of an incremental build has names of code that
        // is not in the program.
        let stripped = dir.path().join(format!("{which:?}"));
        let mut strip = Command::new("strip");
        strip.arg("--strip-debug").arg("-o").arg(&stripped);
        output_of(strip.arg(which.binary()));
        let program = fs::read(&stripped).unwrap();
        LEGACY.map(|name| {
            let name = name.as_bytes();
            program.windows(name.len()).any(|part| part == name)
        })
    };
    // The names can be found, if they are there.
    assert_eq!(found(Which::Legacy), [true; 4]);
    assert_eq!(found(Which::CoreVfs), [false; 4], "{LEGACY:?}");
}

/// `cargo build -p jjfsd` and an installation make this program only.
#[test]
fn the_package_builds_one_program() {
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = fs::read_to_string(package.join("Cargo.toml")).unwrap();
    let lines: Vec<_> = manifest.lines().collect();
    let programs = lines.iter().filter(|line| **line == "[[bin]]").count();
    assert_eq!(programs, 1, "{manifest}");
    assert!(
        manifest.contains("[[bin]]\nname = \"jjfsd\"\n"),
        "{manifest}"
    );
    // Cargo makes a program of each entry here, and of `src/main.rs`.
    let entries = fs::read_dir(package.join("src/bin")).unwrap();
    let names: Vec<_> = entries.map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(names, ["jjfsd"]);
    assert!(!package.join("src/main.rs").exists());
}
