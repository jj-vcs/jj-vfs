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
//! Names that jj reserves, as programs make them.

use std::fs;
use std::process::Command;

use crate::fixture::workspace_tree;
use crate::naming::kill;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::can_mount;
use crate::subject::stop;
use crate::writable::start;

/// `mv` gives something that jj has the name `.git`: it copies, as the rename
/// is refused. The copy is the only one, and it is there after a kill.
#[test]
fn mv_makes_a_repository_of_what_jj_has() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let at = |name: &str| place.mount().join(name);
    let main = fs::read(at("src/main.rs")).unwrap();
    fs::write(at("src/new"), "new").unwrap();
    let error = fs::rename(at("src"), at(".git")).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EXDEV));
    let mv = Command::new("mv").args([at("src"), at(".git")]).status();
    assert!(mv.unwrap().success());
    assert!(!at("src").exists());
    let check = || {
        assert_eq!(fs::read(at(".git/main.rs")).unwrap(), main);
        assert_eq!(fs::read(at(".git/new")).unwrap(), b"new");
    };
    check();
    kill(ours);
    let ours = start(&place, &server);
    check();
    stop(ours);
}
