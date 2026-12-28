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

//! `FUSE_BATCH_FORGET`: the kernel gives back the references of many inodes in
//! one request. A test binary of its own, because it reads fuser's log to see
//! that the kernel did send one.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use common::FlatFs;
use common::LONG;
use common::MountPoint;
use common::PATIENCE;
use common::can_mount;
use common::config;
use core_vfs::core_vfs::types::InodeId;
use core_vfs_fuse::SessionConfig;

static BATCHES: AtomicUsize = AtomicUsize::new(0);

struct CountBatches;

impl log::Log for CountBatches {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        if record.args().to_string().contains("BATCHFORGET") {
            BATCHES.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn flush(&self) {}
}

#[test]
fn a_batch_forget_returns_the_references_of_every_inode_in_it() {
    if !can_mount() {
        return;
    }
    log::set_logger(&CountBatches).unwrap();
    log::set_max_level(log::LevelFilter::Debug);
    let at = MountPoint::new();
    let names: Vec<_> = (0..100).map(|i| format!("f{i}")).collect();
    let fs = Arc::new(FlatFs::new(at.owner, names.clone()));
    let config = SessionConfig {
        cache: LONG,
        ..config(1)
    };
    let session = fs.mount(&at, &config);
    for name in &names {
        fs::metadata(at.path.join(name)).unwrap();
    }
    // The only worker is busy while the kernel forgets, so the forgets queue
    // up, and the kernel sends queued ones together.
    fs.update(|state| state.busy = true);
    let path = at.path.clone();
    let statfs = std::thread::spawn(move || {
        std::process::Command::new("stat")
            .arg("-f")
            .arg(path)
            .output()
            .unwrap()
    });
    drop(fs.wait("statfs", |state| state.calls.contains_key("statfs")));
    for name in &names {
        fs.invalidator.entry(InodeId::ROOT, name.as_ref());
    }
    fs.invalidator.flush(PATIENCE).unwrap();
    assert!(fs.state().returned.is_empty());
    fs.update(|state| state.busy = false);

    let state = fs.wait("every inode to come back", |state| {
        state.returned.len() == names.len()
    });
    assert_eq!(state.returned, state.given);
    drop(state);
    assert!(BATCHES.load(Ordering::Relaxed) > 0, "no batch was sent");
    assert!(statfs.join().unwrap().status.success());
    session.unmount().unwrap();
}
