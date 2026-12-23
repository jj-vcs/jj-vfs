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

//! What a writable mount does when the stream to jj-daemon breaks and comes
//! back. The tests of the default jjfsd in `as_jjfsd` have the long outages,
//! and [`crate::snapshots`] and [`crate::checkouts`] the breaks during a
//! request.

use std::fs;
use std::time::Duration;

use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromJjfsd;

use crate::fixture::Tree;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::can_mount;
use crate::subject::stop_and_hear_of;
use crate::writable::attach_announces;
use crate::writable::start;

/// The change was announced to the jj-daemon that went, and undone since.
#[test]
fn a_write_after_a_break_is_announced_although_the_last_one_was_undone() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let ours = start(&place, &server);
    server.runtime.block_on(async {
        let mut session = server.daemon.next_session().await;
        assert!(!attach_announces(&mut session).await);
        fs::write(place.mount().join("new.txt"), "new").unwrap();
        let announced = session.next().await.msg;
        let is_announced = matches!(announced, Some(FromJjfsd::WorkspaceDirty(_)));
        assert!(is_announced, "{announced:?}");
        fs::remove_file(place.mount().join("new.txt")).unwrap();
        session.break_stream();
        let mut session = server.daemon.next_session().await;
        assert!(!attach_announces(&mut session).await, "nothing has changed");
        fs::write(place.mount().join("a.txt"), "edited").unwrap();
        // Not the end of the stream either.
        let announced = session.next_within(Duration::from_secs(10)).await.msg;
        let is_announced = matches!(announced, Some(FromJjfsd::WorkspaceDirty(_)));
        assert!(is_announced, "the write was not announced: {announced:?}");
    });
    stop_and_hear_of(Left::Changes, &place, ours);
}
