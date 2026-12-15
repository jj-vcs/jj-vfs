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

//! The read-only switch: a change in flight when it flips finishes before the
//! switch returns, so a check that follows sees it; later changes fail.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;

use jjfsd::read_only::WriteGate;

#[test]
fn a_change_in_flight_finishes_before_the_switch_returns() {
    let gate = WriteGate::new();
    let log: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let (in_flight_tx, in_flight_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (about_to_switch_tx, about_to_switch_rx) = mpsc::channel();

    let change = std::thread::spawn({
        let gate = gate.clone();
        let log = log.clone();
        move || {
            let guard = gate.enter().expect("the gate is open");
            in_flight_tx.send(()).unwrap();
            // The change goes on until the test lets it finish.
            release_rx.recv().unwrap();
            log.lock().unwrap().push("change finished");
            drop(guard);
        }
    });
    in_flight_rx.recv().unwrap();

    let switch = std::thread::spawn({
        let gate = gate.clone();
        let log = log.clone();
        move || {
            about_to_switch_tx.send(()).unwrap();
            gate.set_read_only(true);
            log.lock().unwrap().push("switched");
        }
    });
    // The switch is about to start; the change is released only now. If the
    // switch did not wait for it, it would return first.
    about_to_switch_rx.recv().unwrap();
    release_tx.send(()).unwrap();
    change.join().unwrap();
    switch.join().unwrap();

    assert_eq!(*log.lock().unwrap(), ["change finished", "switched"]);
    let refused = gate.enter().err().expect("later changes are refused");
    assert_eq!(refused.errno(), libc::EROFS);
    assert!(gate.is_read_only());
}

#[test]
fn switching_back_takes_changes_again() {
    let gate = WriteGate::new();
    gate.set_read_only(true);
    assert!(gate.enter().is_err());
    gate.set_read_only(false);
    assert!(gate.enter().is_ok());
}
