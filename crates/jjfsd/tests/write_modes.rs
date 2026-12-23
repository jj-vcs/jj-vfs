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

//! A clean (tracked, unchanged) file keeps the mode set on it across a
//! restart of jjfsd: jj records only the executable bit, and a key made 600
//! must not come back 644. A chmod that cannot be stored is refused.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::collections::BTreeMap;
use std::sync::Arc;

use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::filesystem::SetAttrRequest;
use jjfsd::cas::TreeEntry;
use jjfsd::cas::TreeId;
use jjfsd::control::ControlHandler as _;
use jjfsd::fake_cas::FakeCas;
use jjfsd::mode_store::ModeFaults;
use write_support::owner;
use write_support_dirs::Mount;
use write_support_dirs::file;
use write_support_dirs::tree;

/// A tree of `files` (paths with `/`, and their bytes).
fn tree_of(cas: &FakeCas, files: &[(&str, &[u8])]) -> TreeId {
    let mut here: Vec<TreeEntry> = Vec::new();
    let mut below: BTreeMap<&str, Vec<(&str, &[u8])>> = BTreeMap::new();
    for (path, bytes) in files {
        match path.split_once('/') {
            Some((dir, rest)) => below.entry(dir).or_default().push((rest, bytes)),
            None => here.push(file(path, cas.insert_file(bytes))),
        }
    }
    for (dir, files) in below {
        here.push(tree(dir, tree_of(cas, &files)));
    }
    here.sort_by(|a, b| a.name.cmp(&b.name));
    cas.insert_tree(here)
}

fn mount(files: &[(&str, &[u8])]) -> (Mount, TreeId) {
    let cas = Arc::new(FakeCas::new());
    let root = tree_of(&cas, files);
    (Mount::new(cas, root.clone()), root)
}

fn perm(m: &Mount, path: &str) -> u16 {
    m.fs.getattr(owner(), m.ino(path), None).unwrap().perm
}

fn try_chmod(m: &Mount, path: &str, mode: u16) -> core_vfs_reimpl::error::VfsResult<()> {
    let set = SetAttrRequest {
        perm: Some(mode),
        ..Default::default()
    };
    m.fs.setattr(owner(), m.ino(path), None, set).map(|_| ())
}

fn chmod(m: &Mount, path: &str, mode: u16) {
    try_chmod(m, path, mode).unwrap();
}

#[test]
fn a_chmod_of_a_clean_file_survives_a_restart() {
    let (m, root) = mount(&[("a.txt", b"alpha"), ("src/lib.rs", b"lib")]);
    chmod(&m, "a.txt", 0o600);
    chmod(&m, "src/lib.rs", 0o640);
    let m = m.restart(root);
    assert_eq!(perm(&m, "a.txt"), 0o600);
    assert_eq!(perm(&m, "src/lib.rs"), 0o640);
}

#[test]
fn a_chmod_that_cannot_be_stored_is_refused_and_changes_nothing() {
    for faults in [
        ModeFaults {
            writes: 1,
            errno: libc::ENOSPC,
            ..Default::default()
        },
        ModeFaults {
            syncs: 1,
            errno: libc::EIO,
            ..Default::default()
        },
        ModeFaults {
            renames: 1,
            errno: libc::EIO,
            ..Default::default()
        },
    ] {
        let (m, root) = mount(&[("a.txt", b"alpha")]);
        chmod(&m, "a.txt", 0o600);
        let modes = m.env.state_dir.path().join(jjfsd::mode_store::FILE_NAME);
        let before = std::fs::read(&modes).unwrap();
        m.env.overlay.modes().inject_faults(faults);
        let error = try_chmod(&m, "a.txt", 0o640).unwrap_err();
        assert_eq!(error.errno(), faults.errno, "{faults:?}");
        assert_eq!(perm(&m, "a.txt"), 0o600, "{faults:?}");
        assert_eq!(std::fs::read(&modes).unwrap(), before, "{faults:?}");
        let m = m.restart(root);
        assert_eq!(perm(&m, "a.txt"), 0o600, "{faults:?} after a restart");
    }
}

/// A chmod through a handle of a file a checkout removed records nothing: a
/// later checkout that brings the same content back shows 644, not the mode
/// set on the removed file.
#[test]
fn a_chmod_of_a_file_a_checkout_removed_records_nothing() {
    let (m, first) = mount(&[("a.txt", b"alpha"), ("b", b"b")]);
    let ino = m.ino("a.txt");
    let flags = core_vfs_reimpl::types::OpenFlags::new(libc::O_RDONLY);
    let opened = m.fs.open(owner(), ino, flags).unwrap();
    let without = tree_of(&m.env.cas, &[("b", b"b")]);
    m.handler().checkout(&without, None).unwrap();
    let set = SetAttrRequest {
        perm: Some(0o666),
        ..Default::default()
    };
    m.fs.setattr(owner(), ino, Some(opened.fh), set).unwrap();
    m.fs.release(owner(), ino, opened.fh).unwrap();
    m.handler().checkout(&first, None).unwrap();
    assert_eq!(perm(&m, "a.txt"), 0o644, "live");
    let m = m.restart(first);
    assert_eq!(perm(&m, "a.txt"), 0o644, "after a restart");
}

/// After a restart, nothing has looked at the file when `jj file untrack`
/// keeps it as an ignored file: its index record still has its mode.
#[test]
fn a_file_kept_by_untrack_before_any_stat_keeps_its_mode() {
    let files: &[(&str, &[u8])] = &[(".gitignore", b"*.env\n"), ("src/local.env", b"SECRET")];
    let (m, root) = mount(files);
    chmod(&m, "src/local.env", 0o600);
    let m = m.restart(root);
    let untracked = tree_of(&m.env.cas, &[(".gitignore", b"*.env\n"), ("src/x", b"x")]);
    m.handler()
        .checkout_keeping(&untracked, Some(0), &["src/local.env".to_owned()])
        .unwrap();
    let index = jjfsd::overlay_index::load(&m.env.state_dir.path().join("overlay/index")).unwrap();
    assert_eq!(index["src/local.env"].perm, Some(0o600));
    assert_eq!(perm(&m, "src/local.env"), 0o600);
    let m = m.restart(untracked);
    assert_eq!(perm(&m, "src/local.env"), 0o600);
}

#[test]
fn a_chmod_back_to_the_default_mode_survives_a_restart() {
    let (m, root) = mount(&[("a.txt", b"alpha")]);
    chmod(&m, "a.txt", 0o600);
    chmod(&m, "a.txt", 0o644);
    let m = m.restart(root);
    assert_eq!(perm(&m, "a.txt"), 0o644);
    assert!(m.env.overlay.modes().is_empty());
}

#[test]
fn a_chmod_with_a_truncate_to_the_same_size_survives_a_restart() {
    let (m, root) = mount(&[("a.txt", b"alpha")]);
    perm(&m, "a.txt");
    let set = SetAttrRequest {
        perm: Some(0o600),
        size: Some(5),
        ..Default::default()
    };
    m.fs.setattr(owner(), m.ino("a.txt"), None, set).unwrap();
    let m = m.restart(root);
    assert_eq!(perm(&m, "a.txt"), 0o600);
}
