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

//! Which jjfsd binary runs, and the proof of what it is.
//!
//! A [`Binary`] exists only after the file at its path said, in
//! `--version`, that it serves with the dispatcher its [`Implementation`]
//! names. A binary that is missing, does not answer, does not say or says
//! something else is an error, never a skip and never another binary. The
//! jj-lib version comes from the same answer, so the fake jj-daemon agrees
//! with a binary built elsewhere.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::time::SystemTime;

use crate::harness::Implementation;

/// The variable that names the binary the scenarios run; unset for the one
/// cargo built with the tests.
pub const BIN_VAR: &str = "JJFSD_ACCEPTANCE_BIN";

/// The binary cargo built with the tests, and what it is. The crate of
/// `jjfsd-legacy` runs these files, too, with its own binary.
pub const BUILT: (&str, Implementation) = match (
    option_env!("CARGO_BIN_EXE_jjfsd"),
    option_env!("CARGO_BIN_EXE_jjfsd-legacy"),
) {
    (Some(path), None) => (path, Implementation::CoreVfs),
    (None, Some(path)) => (path, Implementation::Legacy),
    _ => panic!("cargo builds one of the two for each crate"),
};

/// A jjfsd binary that proved which implementation it is.
#[derive(Clone, Debug)]
pub struct Binary {
    pub implementation: Implementation,
    pub path: PathBuf,
    /// The jj-lib version it links.
    pub jj_lib_version: String,
    /// Of the file's bytes, as `sha256sum` prints it.
    pub sha256: String,
    /// What tells it to be `implementation`, where one program can be several.
    pub options: &'static [&'static str],
    stamp: Stamp,
}

/// Length and modification time of a binary when it was identified.
type Stamp = (u64, SystemTime);

/// What a file says and is, whatever was asked of it.
#[derive(Clone)]
struct Answer {
    stamp: Stamp,
    /// What `--version` printed.
    report: String,
    sha256: String,
}

/// The [`Answer`] of the binary at `path`. Every binary is run and read once
/// in a test process, and again only if the file changed.
fn ask(path: &Path) -> Result<Answer, String> {
    static ASKED: Mutex<BTreeMap<PathBuf, Answer>> = Mutex::new(BTreeMap::new());
    let stamp = stamp(path)?;
    // Held while the binary runs, for at most the two limits below: another
    // test that wants the same one waits for the answer.
    let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = asked.get(path).filter(|known| known.stamp == stamp) {
        return Ok(known.clone());
    }
    let report = bounded_output(
        Command::new("timeout")
            .args(["-k", "5", "60"])
            .arg(path)
            .arg("--version"),
    )
    .map_err(|error| format!("{path:?} --version: {error}"))?;
    let sums = bounded_output(
        Command::new("timeout")
            .args(["-k", "5", "120", "sha256sum"])
            .arg(path),
    )
    .map_err(|error| format!("sha256sum {path:?}: {error}"))?;
    let sha256 = sums
        .split_whitespace()
        .next()
        // sha256sum marks an escaped file name with a leading backslash.
        .map(|sum| sum.trim_start_matches('\\').to_owned())
        .ok_or_else(|| format!("sha256sum printed nothing for {path:?}"))?;
    let answer = Answer {
        stamp,
        report,
        sha256,
    };
    asked.insert(path.to_owned(), answer.clone());
    Ok(answer)
}

impl Binary {
    /// The binary the scenarios run: `JJFSD_ACCEPTANCE_BIN`, or the built
    /// one. Identified once per test process.
    pub fn under_test(implementation: Implementation) -> &'static Binary {
        static UNDER_TEST: OnceLock<Result<Binary, String>> = OnceLock::new();
        UNDER_TEST
            .get_or_init(|| Self::identify(&path_from(BIN_VAR), implementation))
            .as_ref()
            .unwrap_or_else(|error| panic!("{error}"))
    }

    /// The binary for tests of the harness itself: the one under test, or the
    /// built one when that only reads, as those tests write.
    pub fn for_self_tests() -> &'static Binary {
        static BUILT_ONE: OnceLock<Result<Binary, String>> = OnceLock::new();
        let implementation = Implementation::from_env();
        if !implementation.only_reads() {
            return Self::under_test(implementation);
        }
        BUILT_ONE
            .get_or_init(|| Self::identify(Path::new(BUILT.0), BUILT.1))
            .as_ref()
            .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Asks the binary at `path` what it is and checks that it is
    /// `implementation`.
    pub fn identify(path: &Path, implementation: Implementation) -> Result<Binary, String> {
        // Absolute from here on: `Command` looks a bare name up in `PATH`,
        // while the file's length and hash would be those of the file of that
        // name in the working directory.
        let path = &std::path::absolute(path).map_err(|error| format!("{path:?}: {error}"))?;
        let Answer {
            stamp,
            report,
            sha256,
        } = ask(path)?;
        let field = |name: &str| {
            report
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
                .ok_or_else(|| {
                    format!(
                        "{path:?} does not say which {name} it has: --version printed {report:?}"
                    )
                })
        };
        let dispatcher = field("dispatcher")?;
        if dispatcher != implementation.dispatcher() {
            return Err(format!(
                "{path:?} serves with the dispatcher {dispatcher:?}, but {:?} was asked for, \
                 whose dispatcher is {:?}",
                implementation.name(),
                implementation.dispatcher()
            ));
        }
        let jj_lib_version = field("jj-lib")?.to_owned();
        Ok(Binary {
            implementation,
            path: path.to_owned(),
            jj_lib_version,
            sha256,
            options: if implementation.only_reads() {
                &["--read-only"]
            } else {
                &[]
            },
            stamp,
        })
    }

    /// The path to start, once the file is seen to be the identified one: a
    /// build that replaces it during a run would run something else.
    pub fn checked_path(&self) -> &Path {
        assert_eq!(
            stamp(&self.path).as_ref(),
            Ok(&self.stamp),
            "{:?} changed after it was identified",
            self.path
        );
        &self.path
    }
}

/// The path in the variable `name`, or the built binary's when it is unset.
pub fn path_from(name: &str) -> PathBuf {
    std::env::var_os(name).map_or_else(|| BUILT.0.into(), PathBuf::from)
}

fn stamp(path: &Path) -> Result<Stamp, String> {
    let metadata =
        std::fs::metadata(path).map_err(|error| format!("no jjfsd: {path:?}: {error}"))?;
    let modified = metadata
        .modified()
        .map_err(|error| format!("{path:?}: {error}"))?;
    Ok((metadata.len(), modified))
}

/// The standard output of `command`, which bounds its own time (`timeout`).
fn bounded_output(command: &mut Command) -> Result<String, String> {
    let output = command.output().map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_binary_is_what_it_says_and_nothing_else() {
        let (built, implementation) = (Path::new(BUILT.0), BUILT.1);
        let (other, dispatcher) = match implementation {
            Implementation::Legacy => (Implementation::CoreVfs, "\"core_vfs_reimpl\""),
            _ => (Implementation::Legacy, "\"core_vfs\""),
        };
        let binary = Binary::identify(built, implementation).unwrap();
        assert_eq!(binary.jj_lib_version, jjfsd::settings::JJ_LIB_VERSION);
        assert_eq!(binary.sha256.len(), 64);
        let error = Binary::identify(built, other).unwrap_err();
        assert!(error.contains(dispatcher), "{error}");
    }

    /// A binary is run once however often it is identified, and again once the
    /// file is another one.
    #[test]
    fn a_binary_is_asked_once_until_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (path, log) = (dir.path().join("jjfsd"), dir.path().join("runs"));
        for (runs, version) in ["1", "1.2"].into_iter().enumerate() {
            let script = format!(
                "#!/bin/sh\necho run >> {}\necho 'dispatcher: core_vfs_reimpl'\necho 'jj-lib: \
                 {version}'\n",
                log.display()
            );
            // Written by a child: a process that another test forks could
            // hold a file of ours open for writing, and it would not run.
            let written = Command::new("sh")
                .args(["-c", "printf %s \"$1\" > \"$2\" && chmod +x \"$2\"", "sh"])
                .arg(script)
                .arg(&path)
                .status()
                .unwrap();
            assert!(written.success());
            let identify = || Binary::identify(&path, Implementation::Legacy).unwrap();
            let (first, again) = (identify(), identify());
            assert_eq!(first.jj_lib_version, version);
            assert_eq!(first.sha256, again.sha256);
            let log = std::fs::read_to_string(&log).unwrap();
            assert_eq!(log.lines().count(), runs + 1);
        }
    }

    /// A bare name is the file of that name in the working directory, for all
    /// that is done with it, never the program of that name in `PATH`. The
    /// working directory is one per process, so a process of its own.
    #[test]
    fn a_bare_name_is_one_file() {
        const CHILD: &str = "JJFSD_ACCEPTANCE_BARE_NAME_TEST";
        if std::env::var_os(CHILD).is_some() {
            let binary = Binary::identify(Path::new("env"), Implementation::Legacy).unwrap();
            assert_eq!(binary.jj_lib_version, "9");
            let here = std::env::current_dir().unwrap();
            assert_eq!(binary.checked_path(), here.join("env"));
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let written = Command::new("sh")
            .args(["-c", "printf %s \"$1\" > env && chmod +x env", "sh"])
            .arg("#!/bin/sh\necho 'dispatcher: core_vfs_reimpl'\necho 'jj-lib: 9'\n")
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(written.success());
        let child = Command::new("timeout")
            .args(["-k", "5", "120"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "binary::tests::a_bare_name_is_one_file"])
            .current_dir(dir.path())
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && said.contains("1 passed"),
            "{}: {said}{}",
            child.status,
            String::from_utf8_lossy(&child.stderr)
        );
    }

    #[test]
    fn a_missing_or_silent_binary_is_an_error() {
        let identify = |path: &str| Binary::identify(Path::new(path), Implementation::Legacy);
        let error = identify("/nonexistent/jjfsd").unwrap_err();
        assert!(error.contains("no jjfsd"), "{error}");
        // `env --version` succeeds and names no dispatcher.
        let env = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("env"))
            .find(|path| path.is_file())
            .unwrap();
        let error = identify(env.to_str().unwrap()).unwrap_err();
        assert!(error.contains("does not say which dispatcher"), "{error}");
    }
}
