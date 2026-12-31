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

//! Randomized parity with jj-lib's own chaining: random excludes, random
//! `.gitignore` files in random directories and random files, with the
//! snapshot compared to what stock jj would leave out (the excludes first,
//! then each directory's `.gitignore` from the root down, stopping at an
//! ignored directory). One family creates files under the excludes in force,
//! one changes the excludes afterwards and checks what appears. Which cases
//! run: [`write_support::seeds`], with `PARITY_SEED` and `PARITY_CASES`.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::repo_path::RepoPath;
use jjfsd::control::ChangedEntry;
use jjfsd::control::ControlHandler as _;
use jjfsd::settings::IgnoreFile;
use jjfsd::settings::JJ_LIB_VERSION;
use jjfsd::settings::Settings;
use write_support::seeds::Plan;
use write_support_dirs::Mount;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[(self.next() % xs.len() as u64) as usize]
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const DIRS: &[&str] = &["a", "b", "build", "deep"];
const FILES: &[&str] = &["x.o", "keep", "n.tmp", "f.txt", "pinned.o"];
const PATTERNS: &[&str] = &[
    "*.o",
    "!*.o",
    "!pinned.o",
    "*.tmp",
    "!n.tmp",
    "keep",
    "!keep",
    "build/",
    "/build",
    "build",
    "!build/",
    "a/",
    "/a",
    "a/*.o",
    "/f.txt",
    "f.txt",
    "!f.txt",
    "deep/",
    "**/deep",
    "deep/*",
    "!deep/keep",
    "a/b/",
    "b/**",
    "*",
    "!*/",
    "x.*",
    "/keep",
    "!a/",
    "**/n.tmp",
    "build/keep",
];

fn rules(rng: &mut Rng) -> String {
    let n = rng.below(4);
    (0..n)
        .map(|_| format!("{}\n", rng.pick(PATTERNS)))
        .collect()
}

fn settings(files: &[String]) -> Settings {
    Settings {
        excludes: files
            .iter()
            .enumerate()
            .map(|(i, text)| IgnoreFile {
                origin: format!("ex{i}"),
                content: text.as_bytes().to_vec(),
            })
            .collect(),
        jj_lib_version: JJ_LIB_VERSION.to_owned(),
    }
}

/// Stock jj: base excludes, then each ancestor's .gitignore, stop at an
/// ignored directory.
fn stock_ignored(excludes: &[String], gitignores: &[(String, String)], path: &str) -> bool {
    let mut chain = GitIgnoreFile::empty();
    for (i, text) in excludes.iter().enumerate() {
        chain = chain
            .chain(
                RepoPath::root(),
                Path::new(&format!("ex{i}")),
                text.as_bytes(),
            )
            .unwrap();
    }
    let parts: Vec<&str> = path.split('/').collect();
    let gi = |dir: &str| {
        gitignores
            .iter()
            .find(|(d, _)| d == dir)
            .map(|(_, t)| t.clone())
    };
    let chain_dir = |chain: Arc<GitIgnoreFile>, dir: &str| -> Arc<GitIgnoreFile> {
        match gi(dir) {
            Some(text) => chain
                .chain(
                    if dir.is_empty() {
                        RepoPath::root()
                    } else {
                        RepoPath::from_internal_string(dir).unwrap()
                    },
                    Path::new(".gitignore"),
                    text.as_bytes(),
                )
                .unwrap(),
            None => chain,
        }
    };
    chain = chain_dir(chain, "");
    for n in 1..parts.len() {
        let dir = parts[..n].join("/");
        if chain.matches_dir(RepoPath::from_internal_string(&dir).unwrap()) {
            return true;
        }
        chain = chain_dir(chain, &dir);
    }
    chain.matches_file(RepoPath::from_internal_string(path).unwrap())
}

fn snapshot_files(m: &Mount, files: &BTreeSet<String>) -> BTreeSet<String> {
    m.handler()
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|ChangedEntry { repo_path, .. }| repo_path)
        .filter(|p| files.contains(p))
        .collect()
}

fn one_case(seed: u64) {
    let mut rng = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
    // Directories.
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    for _ in 0..rng.below(5) + 1 {
        let depth = rng.below(3) + 1;
        let mut path = String::new();
        for _ in 0..depth {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(rng.pick(DIRS));
            dirs.insert(path.clone());
        }
    }
    let mut gitignores: Vec<(String, String)> = Vec::new();
    for dir in std::iter::once(String::new()).chain(dirs.iter().cloned()) {
        if rng.below(2) == 0 {
            let text = rules(&mut rng);
            if !text.is_empty() {
                gitignores.push((dir, text));
            }
        }
    }
    let mut files: BTreeSet<String> = BTreeSet::new();
    for dir in std::iter::once(String::new()).chain(dirs.iter().cloned()) {
        for f in FILES {
            if rng.below(2) == 0 {
                files.insert(if dir.is_empty() {
                    (*f).to_owned()
                } else {
                    format!("{dir}/{f}")
                });
            }
        }
    }
    let ex1: Vec<String> = (0..rng.below(3)).map(|_| rules(&mut rng)).collect();
    let ex2: Vec<String> = (0..rng.below(3)).map(|_| rules(&mut rng)).collect();

    // Directories and .gitignore files exist before any excludes hide things.
    let m = Mount::fixture();
    m.handler().apply_settings(&settings(&[])).unwrap();
    for dir in &dirs {
        m.mkdir(dir);
    }
    for (dir, text) in &gitignores {
        let p = if dir.is_empty() {
            ".gitignore".to_owned()
        } else {
            format!("{dir}/.gitignore")
        };
        m.write(&p, text.as_bytes());
    }
    m.handler().snapshot().unwrap();

    // Phase 1: excludes ex1, create files.
    m.handler().apply_settings(&settings(&ex1)).unwrap();
    for f in &files {
        m.write(f, f.as_bytes());
    }
    let stock1: BTreeSet<String> = files
        .iter()
        .filter(|p| !stock_ignored(&ex1, &gitignores, p))
        .cloned()
        .collect();
    let got1 = snapshot_files(&m, &files);
    // Directories created before the excludes are normal, dirty directories.
    // Stock jj would still stop at a directory the excludes ignore, so only
    // compare when no directory is ignored by ex1 (otherwise jjfsd may show
    // more, which is not a loss).
    assert!(
        stock1 == got1,
        "seed {seed}: phase 1 hid files stock reports\n ex1={ex1:?}\n gi={gitignores:?}\n \
         stock={stock1:?}\n got={got1:?}"
    );
    let dirs_ignored1 = dirs
        .iter()
        .any(|d| stock_ignored(&ex1, &gitignores, &format!("{d}/zz-probe")));
    let _ = dirs_ignored1;

    // Phase 2: excludes ex2: hidden files that ex2 does not ignore appear.
    m.handler().apply_settings(&settings(&ex2)).unwrap();
    let stock2: BTreeSet<String> = files
        .iter()
        .filter(|p| !stock_ignored(&ex2, &gitignores, p))
        .cloned()
        .collect();
    let got2 = snapshot_files(&m, &files);
    let want: BTreeSet<String> = got1.union(&stock2).cloned().collect();
    assert_eq!(
        got2, want,
        "seed {seed}: phase 2\n ex1={ex1:?}\n ex2={ex2:?}\n gi={gitignores:?}\n got1={got1:?}\n \
         stock2={stock2:?}"
    );
    for f in &files {
        assert_eq!(m.read(f), f.as_bytes(), "seed {seed}: {f} served");
    }
}

/// The cases of a test, besides 0 to 9 (see [`write_support::seeds`]).
fn plan(extras: &'static [u64]) -> Plan {
    Plan {
        seed_var: "PARITY_SEED",
        count_var: "PARITY_CASES",
        first: 0,
        extras,
    }
}

#[test]
fn random_excludes_and_gitignores_change_like_stock_jj() {
    plan(&[178, 184, 194, 199]).run(
        concat!(
            module_path!(),
            "::random_excludes_and_gitignores_change_like_stock_jj"
        ),
        |seed| {
            one_case(seed);
            0
        },
    );
}

/// Fresh mount, files created with the excludes in force from the start:
/// the snapshot must equal stock exactly (directories created under the
/// excludes too).
#[test]
fn random_excludes_and_gitignores_at_create_equal_stock_jj() {
    plan(&[]).run(
        concat!(
            module_path!(),
            "::random_excludes_and_gitignores_at_create_equal_stock_jj"
        ),
        |seed| {
            let mut rng = Rng(seed.wrapping_mul(0xD1B54A32D192ED03) | 1);
            let ex: Vec<String> = (0..rng.below(3) + 1).map(|_| rules(&mut rng)).collect();
            let mut gitignores: Vec<(String, String)> = Vec::new();
            let mut dirs: BTreeSet<String> = BTreeSet::new();
            for _ in 0..rng.below(4) + 1 {
                let mut path = String::new();
                for _ in 0..rng.below(3) + 1 {
                    if !path.is_empty() {
                        path.push('/');
                    }
                    path.push_str(rng.pick(DIRS));
                    dirs.insert(path.clone());
                }
            }
            // .gitignore only in the root here: a nested one written into an
            // ignored directory is itself hidden, as in stock (never read).
            let root_rules = rules(&mut rng);
            if !root_rules.is_empty() {
                gitignores.push((String::new(), root_rules.clone()));
            }
            let mut files: BTreeSet<String> = BTreeSet::new();
            for dir in std::iter::once(String::new()).chain(dirs.iter().cloned()) {
                for f in FILES {
                    if rng.below(2) == 0 {
                        files.insert(if dir.is_empty() {
                            (*f).to_owned()
                        } else {
                            format!("{dir}/{f}")
                        });
                    }
                }
            }
            let m = Mount::fixture();
            if !root_rules.is_empty() {
                m.write(".gitignore", root_rules.as_bytes());
                m.handler().snapshot().unwrap();
            }
            m.handler().apply_settings(&settings(&ex)).unwrap();
            for d in &dirs {
                m.mkdir(d);
            }
            for f in &files {
                m.write(f, f.as_bytes());
            }
            let stock: BTreeSet<String> = files
                .iter()
                .filter(|p| !stock_ignored(&ex, &gitignores, p))
                .cloned()
                .collect();
            let got = snapshot_files(&m, &files);
            assert_eq!(got, stock, "seed {seed}\n ex={ex:?}\n gi={gitignores:?}");
            0
        },
    );
}
