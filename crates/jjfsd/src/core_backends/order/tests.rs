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

use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;

use super::*;

/// The message of the panic in `run`, if there is one.
fn panic_of(run: impl FnOnce()) -> Option<String> {
    let panic = catch_unwind(AssertUnwindSafe(run)).err()?;
    Some(*panic.downcast::<String>().unwrap())
}

#[test]
fn locks_can_be_taken_in_their_order_and_again_after() {
    let state = NodeState::new("file", 1);
    for _ in 0..2 {
        let workspace = Held::take(Rank::Workspace);
        *state.lock().unwrap() += 1;
        *state.lock().unwrap() += 1;
        drop(workspace);
    }
    assert_eq!(*state.lock().unwrap(), 5);
    Held::check_none();
}

#[test]
#[cfg(debug_assertions)]
fn a_lock_out_of_order_panics_before_it_is_waited_for() {
    let (one, other) = (NodeState::new("file", ()), NodeState::new("file", ()));
    let held = one.lock().unwrap();
    // Two nodes, the same one, and what comes before a node.
    let expected = "takes the lock Node while it holds [Node]";
    assert_eq!(panic_of(|| drop(other.lock())).as_deref(), Some(expected));
    assert_eq!(panic_of(|| drop(one.lock())).as_deref(), Some(expected));
    let workspace = panic_of(|| drop(Held::take(Rank::Workspace)));
    let expected = "takes the lock Workspace while it holds [Node]";
    assert_eq!(workspace.as_deref(), Some(expected));
    let waits = panic_of(Held::check_none);
    assert_eq!(waits.as_deref(), Some("waits while it holds [Node]"));

    // Each thread has its own, and a refused lock is not held.
    std::thread::scope(|scope| scope.spawn(|| other.lock().unwrap()._held.rank).join()).unwrap();
    drop(held);
    Held::check_none();
    drop(other.lock().unwrap());
}

#[test]
fn a_panic_under_the_lock_fails_the_node_and_holds_nothing() {
    let state = NodeState::new("symlink", ());
    let panicked = panic_of(|| {
        let _state = state.lock().unwrap();
        panic!("{}", "expected by the test");
    });
    assert_eq!(panicked.as_deref(), Some("expected by the test"));
    let error = state.lock().err().unwrap();
    assert_eq!(error.errno(), libc::EIO);
    assert!(error.to_string().contains("state of a symlink"), "{error}");
    Held::check_none();
}

#[test]
fn the_state_of_a_node_can_be_locked_in_its_turn_to_store() {
    let state = NodeState::new("file", 1);
    let workspace = Held::take(Rank::Workspace);
    let turn = state.turn_to_store();
    *state.lock().unwrap() += 1;
    drop((turn, workspace));
    assert_eq!(*state.lock().unwrap(), 2);
}

#[test]
#[cfg(debug_assertions)]
fn a_turn_to_store_out_of_order_panics_before_it_is_waited_for() {
    let state = NodeState::new("file", ());
    let _turn = state.turn_to_store();
    let kept = Held::take(Rank::Kept);
    let expected = "takes a turn at Kept while it holds [Kept]";
    assert_eq!(
        panic_of(|| drop(state.turn_to_store())).as_deref(),
        Some(expected)
    );
    drop(kept);
    let locked = state.lock().unwrap();
    let expected = "takes a turn at Kept while it holds [Node]";
    assert_eq!(
        panic_of(|| drop(state.turn_to_store())).as_deref(),
        Some(expected)
    );
    drop(locked);
}
