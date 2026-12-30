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

//! State directories that the default jjfsd has left, recorded. Whoever
//! upgrades has one, so ours must still serve it when no program makes such
//! directories any more. See `mount/left_behind.rs` for more of them.
//!
//! [`the_default_jjfsd_still_leaves_these`] makes them again and compares. With
//! `JJFSD_RECORD_STATE_DIRECTORIES=1` it writes them.

use std::path::PathBuf;

use super::recorded::state_directory::Recorded;
use super::recorded::state_directory::entries;
use super::recorded::state_directory::without_the_moment;
use super::recorded::state_directory::write_out;
use super::*;

/// The name of the recording, what happened, and what makes it.
const CASES: [(&str, &str, Leave); 3] = [
    (
        "left",
        "Ignored files of every kind, one with three names. Copied while it ran.",
        left_by_legacy,
    ),
    (
        "edited",
        "The ignored file `a.env`. Copied while it ran.",
        edited_by_legacy,
    ),
    (
        "lent",
        "The ignored file `a.o`, which the kernel wrote to by itself (passthrough). Then a clean \
         stop.",
        lent::state_left_by_legacy,
    ),
];

const EDITED_RULES: &str = "*.env\n";

/// What [`left_by_legacy`] leaves.
pub(super) fn as_recorded() -> Left {
    unpack("left", LEFT_RULES)
}

/// An ignored file that a later tree has.
pub(super) fn edited_by_legacy() -> Left {
    let (cas, root) = fixture_with_rules(EDITED_RULES);
    let legacy = Mount::new(cas.clone(), root.clone());
    legacy.write("a.env", b"edited");
    let state = copy(legacy.env.state_dir.path());
    (cas, root, state)
}

pub(super) fn edited_as_recorded() -> Left {
    unpack("edited", EDITED_RULES)
}

/// The recording `name`, on the tree with `rules` that it was made on.
pub(super) fn unpack(name: &str, rules: &str) -> Left {
    let (cas, root) = fixture_with_rules(rules);
    let text = fs::read_to_string(file_of(name)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    write_out(&Recorded::parse(&text).state, &state);
    (cas, root, copy(&state))
}

fn file_of(name: &str) -> PathBuf {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/core_state_directory");
    tests.join(format!("state_directories/{name}.txt"))
}

/// This goes with the default jjfsd.
#[test]
fn the_default_jjfsd_still_leaves_these() {
    let write = std::env::var_os("JJFSD_RECORD_STATE_DIRECTORIES").is_some_and(|it| it == "1");
    for (name, how, leave) in CASES {
        let (_, _, state) = leave();
        let recorded = Recorded {
            state: without_the_moment(entries(state.path())),
            shown: BTreeMap::new(),
            set_aside: BTreeMap::new(),
        };
        let text = recorded.render(how, "tests/core_state_directory/left.rs");
        if write {
            fs::write(file_of(name), text).unwrap();
            continue;
        }
        let kept = fs::read_to_string(file_of(name)).unwrap();
        assert!(text == kept, "{name}\nnow: {text}\nkept: {kept}");
    }
}
