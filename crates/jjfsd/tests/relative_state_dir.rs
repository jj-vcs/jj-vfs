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

//! State directories given as a relative path, or in a directory jjfsd can't
//! list. One test only: it changes the working directory of the process.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use jjfsd::cas::TreeId;
use jjfsd::control::DirtySignal;
use jjfsd::overlay::Overlay;

fn open(state_dir: &str) {
    let (signal, _receiver) = DirtySignal::new();
    // Twice: the first start creates the directory, the second finds it.
    for start in ["first", "second"] {
        let overlay = Overlay::new(Path::new(state_dir), TreeId::new(vec![1]), signal.clone());
        if let Err(error) = overlay {
            panic!("{start} start with {state_dir}: {error}");
        }
        assert!(Path::new(state_dir).join("staging").is_dir());
    }
}

#[test]
fn an_overlay_opens_with_a_relative_or_unlistable_parent() {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_current_dir(dir.path()).unwrap();
    open("state");
    open("several/new/levels");

    // Creating a directory needs write and search permission on its parent,
    // not read permission, which opening the parent to sync it needs. (Root
    // can list it anyway: this then tests nothing more, but still passes.)
    std::fs::create_dir("unlistable").unwrap();
    let chmod = |mode| {
        std::fs::set_permissions("unlistable", std::fs::Permissions::from_mode(mode)).unwrap();
    };
    chmod(0o300);
    open("unlistable/state");
    chmod(0o700);
}
