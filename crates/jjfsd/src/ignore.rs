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

//! Whether a new path is ignored, by the same matcher stock jj snapshots with.
//!
//! * The matcher is `jj_lib::gitignore::GitIgnoreFile`, so jjfsd and `jj`
//!   cannot drift apart on pattern syntax. [`is_ignored`] mirrors the way stock
//!   jj's snapshot walk chains it: the base rules (excludes) first, then the
//!   `.gitignore` of each directory from the root down, each chained when the
//!   walk enters the directory, so a directory's own `.gitignore` applies to
//!   its entries but not to the directory itself.
//! * A directory that matches makes everything below it ignored: stock jj then
//!   visits only paths it already tracks, and never reads a `.gitignore` inside
//!   it. This function therefore stops at the first matching ancestor and never
//!   asks for the rules below it.
//! * Whether the path is tracked is not decided here. Stock jj tests the rules
//!   only for paths the working-copy commit does not track, so callers check
//!   the base tree first.
//! * No write may be lost, so every doubt answers "not ignored": a rule source
//!   that cannot be read ([`RuleSource::Unknown`]) or a path that is not a
//!   valid repo path stops the walk with `false`, which keeps the entry in the
//!   dirty set and so in the next snapshot.

use std::path::Path;
use std::sync::Arc;

use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::repo_path::RepoPath;

/// What a directory's `.gitignore` is right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleSource {
    /// No `.gitignore` regular file in the directory.
    Absent,
    /// The bytes of the `.gitignore`.
    Bytes(Vec<u8>),
    /// A `.gitignore` exists but its bytes cannot be read now.
    Unknown,
}

/// The matcher that holds only `base_rules` (the excludes), which stock jj
/// builds once before its walk. Empty rules ignore nothing.
pub fn base_matcher(base_rules: &[u8]) -> Arc<GitIgnoreFile> {
    if base_rules.is_empty() {
        return GitIgnoreFile::empty();
    }
    GitIgnoreFile::empty()
        .chain(RepoPath::root(), Path::new("<excludes>"), base_rules)
        .unwrap_or_else(|_| GitIgnoreFile::empty())
}

/// Chains the `.gitignore` bytes of the directory `dir` (`""` for the root,
/// else `a/b`) onto `parent`.
pub fn chain_directory(
    parent: &Arc<GitIgnoreFile>,
    dir: &str,
    gitignore: &[u8],
) -> Option<Arc<GitIgnoreFile>> {
    let prefix = RepoPath::from_internal_string(dir).ok()?;
    parent
        .chain(prefix, Path::new(".gitignore"), gitignore)
        .ok()
}

/// What entering a directory from the root finds out.
#[derive(Clone, Debug)]
pub enum Entered {
    /// The directory, or one above it, is ignored: so is everything below.
    Ignored,
    /// A rule source was unknown, so nothing can be said.
    Doubt,
    /// The matcher for the entries of the directory.
    Chain(Arc<GitIgnoreFile>),
}

/// Enters the directory made of `dirs` (components from the root, none for
/// the root itself) the way stock jj's walk does, asking `gitignore_of` for
/// the `.gitignore` of each directory (`""` for the root) down to the first
/// ignored one.
pub fn enter(
    base: &Arc<GitIgnoreFile>,
    dirs: &[&str],
    gitignore_of: &mut dyn FnMut(&str) -> RuleSource,
) -> Entered {
    let mut chain = Arc::clone(base);
    let mut dir = String::new();
    for index in 0..=dirs.len() {
        if index > 0 {
            if !dir.is_empty() {
                dir.push('/');
            }
            dir.push_str(dirs[index - 1]);
            let Ok(path) = RepoPath::from_internal_string(&dir) else {
                return Entered::Doubt;
            };
            if chain.matches_dir(path) {
                return Entered::Ignored;
            }
        }
        match gitignore_of(&dir) {
            RuleSource::Absent => {}
            RuleSource::Bytes(bytes) => match chain_directory(&chain, &dir, &bytes) {
                Some(chained) => chain = chained,
                None => return Entered::Doubt,
            },
            RuleSource::Unknown => return Entered::Doubt,
        }
    }
    Entered::Chain(chain)
}

/// Whether the entry `name` of the directory `dir` matches `chain`, the
/// matcher [`enter`] returned for `dir`.
pub fn entry_matches(chain: &Arc<GitIgnoreFile>, dir: &str, name: &str, is_dir: bool) -> bool {
    let full = if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    };
    let Ok(path) = RepoPath::from_internal_string(&full) else {
        return false;
    };
    if is_dir {
        chain.matches_dir(path)
    } else {
        chain.matches_file(path)
    }
}

/// Whether the new entry at `path` (components from the root) is ignored.
/// `base` comes from [`base_matcher`]; `gitignore_of` gets a directory path
/// (`""` for the root) and says what its `.gitignore` is, and is called for
/// the directories above the entry only until one is ignored.
pub fn is_ignored(
    base: &Arc<GitIgnoreFile>,
    components: &[&str],
    is_dir: bool,
    gitignore_of: &mut dyn FnMut(&str) -> RuleSource,
) -> bool {
    let Some((name, dirs)) = components.split_last() else {
        return false;
    };
    match enter(base, dirs, gitignore_of) {
        Entered::Ignored => true,
        Entered::Doubt => false,
        Entered::Chain(chain) => entry_matches(&chain, &dirs.join("/"), name, is_dir),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// Rule files by directory path, `""` for the root.
    fn rules(files: &[(&str, &str)]) -> BTreeMap<String, String> {
        files
            .iter()
            .map(|(dir, text)| ((*dir).to_owned(), (*text).to_owned()))
            .collect()
    }

    fn ignored(base: &str, files: &BTreeMap<String, String>, path: &str, is_dir: bool) -> bool {
        let components: Vec<&str> = path.split('/').collect();
        is_ignored(
            &base_matcher(base.as_bytes()),
            &components,
            is_dir,
            &mut |dir| {
                files.get(dir).map_or(RuleSource::Absent, |text| {
                    RuleSource::Bytes(text.clone().into_bytes())
                })
            },
        )
    }

    #[test]
    fn no_rules_ignore_nothing() {
        let files = rules(&[]);
        assert!(!ignored("", &files, "src/main.rs", false));
        assert!(!ignored("", &files, "target", true));
    }

    #[test]
    fn a_directory_only_pattern_ignores_the_directory_and_what_is_below() {
        let files = rules(&[("", "target/\n")]);
        assert!(ignored("", &files, "target", true));
        assert!(!ignored("", &files, "target", false), "a file named target");
        assert!(ignored("", &files, "target/app.o", false));
        assert!(ignored("", &files, "target/debug/deps/x.rlib", false));
        assert!(ignored("", &files, "crate/target", true), "unanchored");
    }

    #[test]
    fn an_anchored_pattern_matches_only_at_its_directory() {
        let files = rules(&[("", "/build\n")]);
        assert!(ignored("", &files, "build", true));
        assert!(!ignored("", &files, "sub/build", true));
        let nested = rules(&[("sub", "/gen\n")]);
        assert!(ignored("", &nested, "sub/gen", false));
        assert!(!ignored("", &nested, "gen", false));
        assert!(!ignored("", &nested, "sub/deeper/gen", false));
    }

    #[test]
    fn a_nested_gitignore_applies_below_its_directory_only() {
        let files = rules(&[("sub", "*.tmp\n")]);
        assert!(ignored("", &files, "sub/a.tmp", false));
        assert!(ignored("", &files, "sub/deep/a.tmp", false));
        assert!(!ignored("", &files, "a.tmp", false));
        assert!(!ignored("", &files, "other/a.tmp", false));
    }

    #[test]
    fn a_nested_negation_wins_over_the_parent() {
        let files = rules(&[("", "*.log\n"), ("sub", "!keep.log\n")]);
        assert!(ignored("", &files, "a.log", false));
        assert!(ignored("", &files, "sub/a.log", false));
        assert!(!ignored("", &files, "sub/keep.log", false));
        assert!(ignored("", &files, "keep.log", false));
    }

    #[test]
    fn a_negation_in_the_same_file_follows_line_order() {
        let files = rules(&[("", "*.o\n!important.o\n")]);
        assert!(ignored("", &files, "a.o", false));
        assert!(!ignored("", &files, "important.o", false));
    }

    #[test]
    fn a_gitignore_inside_an_ignored_directory_has_no_effect() {
        // Stock jj never enters an ignored directory, so `!x` below cannot
        // bring anything back.
        let files = rules(&[("", "out/\n"), ("out", "!x\n")]);
        assert!(ignored("", &files, "out/x", false));
    }

    #[test]
    fn a_directory_own_gitignore_does_not_ignore_the_directory() {
        let files = rules(&[("sub", "*\n")]);
        assert!(!ignored("", &files, "sub", true));
        assert!(ignored("", &files, "sub/anything", false));
    }

    #[test]
    fn the_base_rules_apply_first_and_a_gitignore_can_override_them() {
        let files = rules(&[("", "!keep.swp\n")]);
        assert!(ignored("*.swp\n", &files, "a.swp", false));
        assert!(!ignored("*.swp\n", &files, "keep.swp", false));
        assert!(ignored("*.swp\n", &rules(&[]), "x/a.swp", false));
    }

    #[test]
    fn an_unreadable_gitignore_ignores_nothing() {
        let components = ["target", "app.o"];
        let found = is_ignored(&base_matcher(b""), &components, false, &mut |_| {
            RuleSource::Unknown
        });
        assert!(!found, "doubt keeps the entry in the dirty set");
    }

    #[test]
    fn the_rule_source_is_asked_only_down_to_the_first_ignored_directory() {
        let files = rules(&[("", "target/\n")]);
        let components = ["target", "a", "b", "c.o"];
        let mut asked = Vec::new();
        let found = is_ignored(&base_matcher(b""), &components, false, &mut |dir| {
            asked.push(dir.to_owned());
            files.get(dir).map_or(RuleSource::Absent, |text| {
                RuleSource::Bytes(text.clone().into_bytes())
            })
        });
        assert!(found);
        assert_eq!(asked, [""]);
    }
}
