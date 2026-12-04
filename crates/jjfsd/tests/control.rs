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

//! The parts of `control` that other packages construct directly.

use jjfsd::control::DirtySignal;

#[tokio::test]
async fn dirty_signals_reach_the_receiver() {
    let (signal, mut receiver) = DirtySignal::new();
    let clone = signal.clone();
    signal.raise();
    clone.raise();
    assert!(receiver.recv().await);
    assert!(receiver.recv().await);
    assert!(receiver.try_recv().is_none());
}

#[tokio::test]
async fn raising_after_the_stream_is_gone_is_harmless() {
    let (signal, receiver) = DirtySignal::new();
    drop(receiver);
    // The overlay calls this with the store locked; it must never panic or
    // block.
    signal.raise();
}

#[tokio::test]
async fn the_receiver_ends_when_every_signal_is_dropped() {
    let (signal, mut receiver) = DirtySignal::new();
    drop(signal);
    assert!(!receiver.recv().await);
}
