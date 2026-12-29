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

//! What lets a user put back, by hand, the writes an earlier jjfsd left in
//! `lost-*`: staging files carry no path. Owner: package A6. An interim
//! measure until a write-ahead log replays them.
//!
//! * `manifest`: the changes the last snapshot walk saw, in the format
//!   [`render`] writes, with the staging file of each dirty file. Each walk
//!   that reports changes replaces it (a new file renamed over the old one, so
//!   a crash leaves the old or the new whole), as does the count of changes
//!   left behind at a stop. Each replacement is synced, with `origins` and the
//!   state directory, so both survive a crash of the machine as of the last
//!   walk. A staging file keeps its name across writes, so the bytes it holds
//!   may be newer than the walk. A changed file whose path the overlay index
//!   has is in `overlay/data` instead, and a start leaves it there: all of them
//!   in a mount of [`crate::core_backends`], and in one of the default backends
//!   those that a checkout turned from ignored files into changes.
//! * `origins`: one line per staging file, appended when it is made, with what
//!   it was made for: `committed <path>` for a committed file's first change
//!   (its path in the committed tree; it may have moved since), `new <name>`
//!   for a created file, whose directory a backend doesn't know. It names the
//!   files the last walk didn't see. One `write` before the reply to the FUSE
//!   call that made the staging file: it outlives a killed or crashed jjfsd at
//!   once, and a crash of the kernel once the next walk (`Overlay::sync_paths`)
//!   or `fsync` of a changed file (`Overlay::sync_new_origins`) syncs it. Lines
//!   are not synced one by one, which would add a disk wait to the first write
//!   of every file.
//! * A symlink has no staging file, so `origins` also gets one line per symlink
//!   made: `symlink <path> <target> <generation>`, or `symlink-name <name>
//!   <target> <generation>` when the directory's path is not known. Like the
//!   lines above it is one `write` before the reply to the FUSE call
//!   (`Overlay::note_symlink`), and synced by the `fsyncdir` of the symlink's
//!   directory (`Overlay::sync_origins`: POSIX makes a new symlink durable only
//!   then), an `fsync` of a changed file or the next walk, not per call. If the
//!   line cannot be written, the `symlink` call fails (`ENOSPC` on a full disk,
//!   `EIO` otherwise) and changes nothing, as a create whose overlay index line
//!   cannot be written does; a name that is taken is `EEXIST` before any line
//!   is written. A symlink that was removed or replaced since keeps its line,
//!   so the lines of a run say what was made, not what is left. A line names
//!   the path at creation, so `ln -s T tmp && mv tmp final` leaves only `tmp`
//!   in `lost-*`, as for files; replaying the lines is out of scope. An ignored
//!   symlink renamed to a tracked name gets its line at the rename, under the
//!   same rule (a rename whose line cannot be written is refused); one a rule
//!   change stops ignoring keeps its index record until a checkout retires it,
//!   so a restart finds it.
//! * In `lost-*`, `origins` also names the path of each overlay data file that
//!   jjfsd moved there because the tree has something else in its place:
//!   `overlay/<file>`, then `at <path>`, once for each name that the file had.
//!   A symlink that was set aside gets the same line as a new one, and a file
//!   with its target in `overlay/`. The lines are written before anything is
//!   moved. So after a kill one can name a file that is still in the overlay:
//!   the next start moves it to a `lost-*` of its own, with a line there.
//! * Both describe the staging directory's content, so a checkout or a walk
//!   after which nothing is dirty deletes them (`Overlay::forget_paths`), and
//!   the next start moves them to `lost-*` with the staging files.
//! * The count at a stop asks jj-daemon for nothing: a committed symlink under
//!   a changed name whose target jjfsd had not read has an empty target there.
//! * Fields are separated by tabs; a backslash, tab or newline in a path or a
//!   symlink target is written `\\`, `\t` or `\n`.

use std::fmt::Write as _;
use std::path::Path;

use crate::cas::TreeId;
use crate::control::ChangedEntry;
use crate::control::ChangedEntryKind;

/// The name of the manifest in the state directory.
pub const MANIFEST: &str = "manifest";

/// The name of the staging files' origins in the state directory.
pub const ORIGINS: &str = "origins";

/// `text` with backslashes, tabs and newlines escaped.
pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => escaped.push_str("\\\\"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// Whether the overlay index has the path of `file`, so that the next start
/// leaves it where it is.
fn is_in_overlay(file: &Path) -> bool {
    file.parent()
        .is_some_and(|dir| dir.ends_with("overlay/data"))
}

/// Where the bytes `file` are, from the state directory.
fn place_of(file: &Path) -> String {
    let dir = if is_in_overlay(file) {
        "overlay/data"
    } else {
        "staging"
    };
    let name = file.file_name().unwrap_or_default();
    format!("{dir}/{}", name.to_string_lossy())
}

/// The manifest's text for `entries`, the changes a walk at `generation`
/// saw on `root_tree_id`. `staging` names, by entry index, the staging file
/// of each dirty file; a file without one is a committed file under a
/// changed name (a rename or a copy).
pub fn render(
    root_tree_id: &TreeId,
    generation: u64,
    entries: &[ChangedEntry],
    staging: &[(usize, &Path)],
) -> String {
    let mut text = String::from(
        "# jjfsd: the changes its last snapshot walk saw, on top of root-tree.\n# Put them back \
         by hand: a staging file holds a file's bytes, maybe newer than the walk.\n# file \
         <staging file or file id> <x if executable, else -> <path>\n# symlink <path> <target>; \
         deleted <path>; tree <tree id> <path>\n",
    );
    if staging.iter().any(|(_, file)| is_in_overlay(file)) {
        text.push_str(
            "# overlay/data/<file> is in the state directory, also if this list is in lost-*. A \
             start that has no place for it moves it to lost-*/overlay/<file>.\n",
        );
    }
    let _ = writeln!(text, "root-tree\t{root_tree_id}");
    let _ = writeln!(text, "generation\t{generation}");
    let mut staging = staging.iter().peekable();
    for (index, entry) in entries.iter().enumerate() {
        let path = escape(&entry.repo_path);
        let line = match &entry.kind {
            ChangedEntryKind::File {
                file_id,
                executable,
            } => {
                let content = match staging.next_if(|(at, _)| *at == index) {
                    Some((_, file)) => place_of(file),
                    None => format!("id:{file_id}"),
                };
                let mode = if *executable { "x" } else { "-" };
                format!("file\t{content}\t{mode}\t{path}")
            }
            ChangedEntryKind::Symlink { target } => {
                format!("symlink\t{path}\t{}", escape(target))
            }
            ChangedEntryKind::Deleted => format!("deleted\t{path}"),
            ChangedEntryKind::Tree { tree_id } => format!("tree\t{tree_id}\t{path}"),
        };
        text.push_str(&line);
        text.push('\n');
    }
    text
}

/// What a staging file was made for, in `origins`.
#[derive(Clone, Copy, Debug)]
pub enum Origin<'a> {
    /// The first change of the committed file at this path.
    Committed(&'a str),
    /// A file created with this name.
    New(&'a str),
}

/// The `origins` line for the staging file `staging`.
pub fn origin_line(staging: &Path, origin: Origin<'_>) -> String {
    let (kind, path) = match origin {
        Origin::Committed(path) => ("committed", path),
        Origin::New(name) => ("new", name),
    };
    format!(
        "staging/{}\t{kind}\t{}\n",
        staging.file_name().unwrap_or_default().to_string_lossy(),
        escape(path)
    )
}

/// The `origins` line, in a `lost-` directory, for the overlay data file `data`
/// that was moved there from `path`.
pub fn aside_line(data: &str, path: &str) -> String {
    format!("overlay/{data}\tat\t{}\n", escape(path))
}

/// The `origins` line for a symlink made at `path` (its name, if `path_known`
/// is false) with `target` at `generation`.
pub fn symlink_line(path: &str, path_known: bool, target: &str, generation: u64) -> String {
    let kind = if path_known {
        "symlink"
    } else {
        "symlink-name"
    };
    format!(
        "{kind}\t{}\t{}\t{generation}\n",
        escape(path),
        escape(target)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cas::FileId;

    #[test]
    fn test_symlink_line_escapes_path_and_target() {
        assert_eq!(
            symlink_line("a/b\tc", true, "x\ny", 4),
            "symlink\ta/b\\tc\tx\\ny\t4\n"
        );
        assert_eq!(symlink_line("n", false, "t", 1), "symlink-name\tn\tt\t1\n");
    }

    #[test]
    fn test_render_names_staging_files_and_escapes_paths() {
        let entries = vec![
            ChangedEntry {
                repo_path: "src/lib.rs".to_owned(),
                kind: ChangedEntryKind::File {
                    file_id: FileId::new(Vec::new()),
                    executable: false,
                },
            },
            ChangedEntry {
                repo_path: "a\tb".to_owned(),
                kind: ChangedEntryKind::File {
                    file_id: FileId::new(vec![0xab]),
                    executable: true,
                },
            },
            ChangedEntry {
                repo_path: "old".to_owned(),
                kind: ChangedEntryKind::Deleted,
            },
            ChangedEntry {
                repo_path: "link".to_owned(),
                kind: ChangedEntryKind::Symlink {
                    target: "x\\y".to_owned(),
                },
            },
        ];
        let staging = Path::new("/state/staging/7");
        let text = render(&TreeId::new(vec![1, 2]), 9, &entries, &[(0, staging)]);
        let body: Vec<&str> = text.lines().filter(|line| !line.starts_with('#')).collect();
        assert_eq!(
            body,
            [
                "root-tree\t0102",
                "generation\t9",
                "file\tstaging/7\t-\tsrc/lib.rs",
                "file\tid:ab\tx\ta\\tb",
                "deleted\told",
                "symlink\tlink\tx\\\\y",
            ]
        );
    }

    #[test]
    fn test_origin_line() {
        assert_eq!(
            origin_line(Path::new("/state/staging/3"), Origin::Committed("dir/a\nb")),
            "staging/3\tcommitted\tdir/a\\nb\n"
        );
        assert_eq!(
            origin_line(Path::new("/state/staging/4"), Origin::New("x")),
            "staging/4\tnew\tx\n"
        );
    }
}
