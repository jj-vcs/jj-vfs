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

//! Exports the version of the jj-lib that jjfsd links as
//! `JJFSD_JJ_LIB_VERSION`.
//!
//! jj-lib has no version constant, and a string kept by hand would drift from
//! `Cargo.toml` at the first bump. The version cargo resolved is in
//! `Cargo.lock`, in the `dependencies` of the `jjfsd` package, so this script
//! reads it from there. Cargo writes the lock file before it runs a build
//! script, so it is current. The build fails, rather than guessing, when the
//! lock file does not name exactly one jj-lib for jjfsd.

use std::path::Path;

fn main() {
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo");
    let Some(lock) = Path::new(&manifest_dir)
        .ancestors()
        .map(|dir| dir.join("Cargo.lock"))
        .find(|path| path.is_file())
    else {
        fail(&format!(
            "no Cargo.lock in {} or any directory above it; jjfsd takes the version of the jj-lib \
             it links from the lock file, so build it inside its workspace (not from a packaged \
             crate) with the lock file present",
            Path::new(&manifest_dir).display()
        ));
    };
    println!("cargo:rerun-if-changed={}", lock.display());
    let text = std::fs::read_to_string(&lock)
        .unwrap_or_else(|error| fail(&format!("cannot read {}: {error}", lock.display())));
    let version = jj_lib_version_of(&text, "jjfsd")
        .unwrap_or_else(|error| fail(&format!("{error} (in {})", lock.display())));
    println!("cargo:rustc-env=JJFSD_JJ_LIB_VERSION={version}");
}

/// Ends the build with a plain error message instead of a panic backtrace.
fn fail(message: &str) -> ! {
    eprintln!("error: jjfsd/build.rs: {message}");
    std::process::exit(1);
}

/// The version of `jj-lib` among the dependencies of `package` in `lock`.
pub(crate) fn jj_lib_version_of(lock: &str, package: &str) -> Result<String, String> {
    let mut versions = Vec::new();
    let mut dependencies = None;
    for block in lock.split("\n[[package]]\n") {
        let field = |name: &str| {
            block
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(" = \""))
                .and_then(|rest| rest.strip_suffix('"'))
        };
        match field("name") {
            Some(name) if name == package => {
                dependencies = Some(
                    block
                        .lines()
                        .skip_while(|line| !line.starts_with("dependencies = ["))
                        .skip(1)
                        .take_while(|line| *line != "]")
                        .map(|line| line.trim().trim_end_matches(',').trim_matches('"'))
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                );
            }
            Some("jj-lib") => {
                if let Some(version) = field("version") {
                    versions.push(version.to_owned());
                }
            }
            _ => {}
        }
    }
    let dependencies = dependencies.ok_or_else(|| format!("{package} is not in Cargo.lock"))?;
    let wanted: Vec<_> = dependencies
        .iter()
        .filter(|dependency| dependency.split(' ').next() == Some("jj-lib"))
        .collect();
    match wanted.as_slice() {
        [] => Err(format!("{package} does not depend on jj-lib")),
        // With several jj-lib versions in the lock, cargo qualifies the name.
        [dependency] => match dependency.split_once(' ') {
            // The line reads `jj-lib 0.48.0` or `jj-lib 0.48.0 (registry+...)`.
            Some((_, rest)) => Ok(rest.split(' ').next().unwrap_or(rest).to_owned()),
            None => match versions.as_slice() {
                [version] => Ok(version.clone()),
                _ => Err("Cargo.lock lists no single jj-lib version".to_owned()),
            },
        },
        _ => Err(format!("{package} depends on several jj-lib versions")),
    }
}
