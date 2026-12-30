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
//! The state directory of a jjfsd that serves a workspace for reading only.
//!
//! * **Nothing here is ours to change.** Another jjfsd may have left writes
//!   that no snapshot has seen ("leftovers"), and ignored files.
//!   [`ReadOnlyState`] moves, rewrites and removes nothing. It adds one empty
//!   file, `lock`, if the directory has none.
//! * **File times are the exception,** and hold no change of the user's: a
//!   mount that holds the lock keeps `clean-times` as the default jjfsd does
//!   (see [`crate::clean_times`]). If it did not, a file that changed under it
//!   could show an older time later, and `make` would skip it.
//! * **Never a silent old version.** A read-only mount shows the committed tree
//!   alone. With leftovers or ignored files that would look as if the user's
//!   changes were gone, so [`ReadOnlyState::open`] refuses to start. It says of
//!   each kind where the bytes are and what a start for writing does with them.
//!   Files that the index names are shown again, those without a path go to
//!   `lost-*`. Its own start code says which are which. Leftovers are shown
//!   again as far as possible, and the rest goes to `lost-*`.
//! * **`lost-*` is no reason to refuse:** no jjfsd shows what is in there, and
//!   it stays until the user deletes it. A start warns of it.
//! * **When in doubt, refuse:** an index that is damaged, unreadable or of a
//!   newer jjfsd, files that no index names, names that this jjfsd does not
//!   know, and links that lead nowhere (their disk may only be away) count as
//!   changes.
//! * **One jjfsd per state directory:** it takes the lock that
//!   [`crate::overlay::Overlay`] takes, before it looks, and holds it until it
//!   is dropped.
//! * **What it cannot see:** a deletion or a rename leaves no file. If a jjfsd
//!   is killed before it noted one down, nothing here tells of it, for this
//!   jjfsd as for the next one that writes.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;

use crate::manifest;
use crate::mode_store;
use crate::overlay::LEFTOVER_DIRS;
use crate::overlay::OVERLAY_DIR_NAME;
use crate::overlay::OWNER;
use crate::overlay::OWNER_IN_PROGRESS;
use crate::overlay::forecast_overlay;
use crate::overlay::has_content;
use crate::overlay::lock_state_dir;

/// All that a jjfsd of today makes in a state directory, besides `lost-*`.
/// Files that it renames into place are left under their first name by a crash.
const KNOWN: [&str; 14] = [
    "clean-times",
    "clean-times.tmp",
    "lent",
    "lock",
    manifest::MANIFEST,
    MANIFEST_IN_PROGRESS,
    manifest::ORIGINS,
    mode_store::FILE_NAME,
    mode_store::TEMPORARY_NAME,
    OVERLAY_DIR_NAME,
    OWNER,
    OWNER_IN_PROGRESS,
    LEFTOVER_DIRS[0],
    LEFTOVER_DIRS[1],
];

/// The same in [`OVERLAY_DIR_NAME`].
const KNOWN_IGNORED: [&str; 4] = ["data", "index", "index.reserve", "index.tmp"];

/// A manifest that a crash cut short: names of changes, no bytes. No start
/// moves or removes it.
const MANIFEST_IN_PROGRESS: &str = "manifest.new";

/// A locked state directory without local changes.
#[derive(Debug)]
pub struct ReadOnlyState {
    _lock: fs::File,
}

impl ReadOnlyState {
    /// Locks the existing directory `state_dir`. Fails with
    /// [`io::ErrorKind::WouldBlock`] if another jjfsd uses it, and with
    /// [`io::ErrorKind::DirectoryNotEmpty`] if it holds local changes or may
    /// hold some.
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        check_lock_file(&state_dir.join("lock"))?;
        let lock = lock_state_dir(state_dir)?;
        let changes = local_changes(state_dir)?;
        if !changes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::DirectoryNotEmpty,
                format!(
                    "it holds, or may hold, local changes that a read-only mount cannot show, and \
                     this start left them as they are.\n* {}\n* To see the committed files alone, \
                     pass another --state-dir.",
                    changes.join("\n* ")
                ),
            ));
        }
        for note in set_aside(state_dir)? {
            tracing::warn!("{note}");
        }
        Ok(Self { _lock: lock })
    }
}

/// Fails if `path` is there and is no file that can be locked. Opening a link
/// that leads nowhere would make a file outside the state directory, and
/// opening a pipe would wait.
fn check_lock_file(path: &Path) -> io::Result<()> {
    let is = match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => return Ok(()),
        Ok(_) => "is no file",
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        Err(_) if path.is_symlink() => "is a link that leads nowhere",
        Err(_) => return Ok(()),
    };
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{} {is}, so it cannot be locked; delete it, no jjfsd keeps anything in it",
            path.display()
        ),
    ))
}

/// What a start says of the things that earlier runs set aside in `state_dir`.
fn set_aside(state_dir: &Path) -> io::Result<Vec<String>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(state_dir)? {
        let name = entry?.file_name();
        if name
            .as_encoded_bytes()
            .starts_with(mode_store::KEPT_PREFIX.as_bytes())
        {
            found.push(format!(
                "{} is a damaged file of the modes of tracked files, which a start set aside \
                 after it kept what it could read; no jjfsd reads it, so delete it when you do \
                 not need it",
                state_dir.join(name).display()
            ));
        } else if is_lost(&name) {
            found.push(format!(
                "{} holds files that an earlier jjfsd could neither show nor bring into a commit; \
                 no mount shows them, so copy back by hand what you need, then delete it",
                state_dir.join(name).display()
            ));
        }
    }
    let list = state_dir.join(MANIFEST_IN_PROGRESS);
    if has_content(&list)? {
        found.push(format!(
            "{} is a list of changes that a jjfsd did not finish writing when it ended; it has \
             names only, and any bytes are in a `lost-*`; no jjfsd reads it, so delete it when \
             you do not need it",
            list.display()
        ));
    }
    found.sort();
    Ok(found)
}

fn is_lost(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b"lost-")
}

/// Why `state_dir` holds, or may hold, more than the committed tree. Each says
/// what the user can do.
fn local_changes(state_dir: &Path) -> io::Result<Vec<String>> {
    let mut found = doubtful_names(state_dir, |name| {
        is_lost(name) || KNOWN.iter().any(|known| name == *known)
    })?;
    let ignored = state_dir.join(OVERLAY_DIR_NAME);
    // Not a link that leads nowhere: that was found above.
    if ignored.try_exists()? {
        found.extend(doubtful_names(&ignored, |name| {
            KNOWN_IGNORED.iter().any(|known| name == *known)
        })?);
    }
    found.extend(leftovers(state_dir)?);
    found.extend(ignored_files(state_dir, &ignored));
    Ok(found)
}

/// Names in `dir` that are not `known`, and links that lead nowhere.
fn doubtful_names(dir: &Path, known: impl Fn(&OsStr) -> bool) -> io::Result<Vec<String>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !known(&entry.file_name()) {
            found.push(format!(
                "{}: this jjfsd does not know that name. A newer one may keep changes there, so \
                 start the jjfsd that made it.",
                path.display()
            ));
        } else if !path.try_exists()? {
            found.push(format!(
                "{}: a link that leads nowhere. What it led to may hold changes, so bring that \
                 back, or delete the link if it is gone for good.",
                path.display()
            ));
        }
    }
    found.sort();
    Ok(found)
}

/// Changes that are in no commit, as far as an earlier jjfsd knew.
fn leftovers(state_dir: &Path) -> io::Result<Option<String>> {
    let [staging, pins] = LEFTOVER_DIRS;
    let mut names = Vec::new();
    let mut text = String::new();
    for (name, holds) in [
        (staging, "the bytes of written files, under numbers"),
        (pins, "copies of such bytes, made for a snapshot"),
        (
            manifest::MANIFEST,
            "a list of the changes that the last snapshot saw, deletions too",
        ),
        (
            manifest::ORIGINS,
            "the path that each number was made for, and the symlinks that were made. A file that \
             was still empty may have its line there alone",
        ),
    ] {
        if has_content(&state_dir.join(name))? {
            names.push(name);
            text += &format!(" {} has {holds}.", state_dir.join(name).display());
        }
    }
    if names.is_empty() {
        return Ok(None);
    }
    if names.contains(&manifest::ORIGINS) && !names.contains(&staging) {
        // Its numbers are names there.
        text += &format!(" No bytes are in {}.", state_dir.join(staging).display());
    }
    let state_dir = state_dir.display();
    Ok(Some(format!(
        "unsaved changes ({}) of a jjfsd that ended before they were in a commit.{text} `jjfsd` \
         without `--read-only` shows new and edited files again, and moves what it cannot show to \
         {state_dir}/lost-<seconds>, to copy back by hand.",
        names.join(", "),
    )))
}

/// What there is of files that the index names, or should name, and what a
/// start for writing does with it. Most are ignored files, but a jjfsd on
/// core_vfs keeps its changes there, too.
fn ignored_files(state_dir: &Path, ignored: &Path) -> Vec<String> {
    let index = ignored.join("index");
    let data = ignored.join("data");
    let forecast = match forecast_overlay(&data, &index) {
        Ok(forecast) => forecast,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return vec![format!(
                "{}: {error}. So this one cannot tell which files there are, and does not start \
                 on them without `--read-only` either. Start the newer `jjfsd` that made them.",
                index.display()
            )];
        }
        Err(error) => {
            return vec![format!(
                "{}: cannot read which files there are: {error}. A jjfsd without `--read-only` \
                 does not start on them either until that works.",
                ignored.display()
            )];
        }
    };
    let index = index.display();
    let data = data.display();
    let lost = format!("{}/lost-<seconds>/overlay", state_dir.display());
    let mut found = Vec::new();
    if forecast.shown > 0 {
        found.push(format!(
            "{} ignored files, links and directories, or new and changed ones that no commit has \
             ({index}). A jjfsd without `--read-only` shows them: start it with the same \
             arguments otherwise.",
            forecast.shown
        ));
    }
    if forecast.moved > 0 {
        found.push(format!(
            "{} ignored files of no index entry, or of one without a path ({data}). They cannot \
             be shown: the next start without `--read-only` moves them to {lost}, to copy back by \
             hand.",
            forecast.moved
        ));
    }
    if forecast.dropped > 0 {
        found.push(format!(
            "{} index entries without their bytes ({index}). A file that was never finished \
             leaves one, and the next start without `--read-only` drops them. But if {data} is on \
             a disk that is away, bring it back before that.",
            forecast.dropped
        ));
    }
    if !forecast.intact {
        found.push(format!(
            "a damaged index of the ignored files ({index}). The next start without `--read-only` \
             keeps the entries that can be read. It moves the bytes of files that have lost \
             theirs to {lost}, to copy back by hand."
        ));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A list of changes is not said to hold the changes.
    #[test]
    fn each_thing_set_aside_is_described_as_what_it_is() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("lost-1")).unwrap();
        fs::write(dir.path().join(MANIFEST_IN_PROGRESS), "").unwrap();
        // An empty list says nothing.
        assert_eq!(set_aside(dir.path()).unwrap().len(), 1);
        fs::write(dir.path().join(MANIFEST_IN_PROGRESS), "deleted\ta\n").unwrap();
        fs::write(dir.path().join("lost-modes-1"), "x").unwrap();
        let notes = set_aside(dir.path()).unwrap();
        let [lost, modes, list] = &notes[..] else {
            panic!("{notes:?}");
        };
        assert!(lost.contains("lost-1 holds files"), "{lost}");
        assert!(
            modes.contains("lost-modes-1 is a damaged file of the modes"),
            "{modes}"
        );
        assert!(!modes.contains("copy back"), "{modes}");
        assert!(list.contains("manifest.new is a list"), "{list}");
        assert!(!list.contains("copy back"), "{list}");
    }
}
