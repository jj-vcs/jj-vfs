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

//! The `jjfsd.v1alpha` protocol between jjfsd and jj-daemon.
//!
//! The messages and gRPC stubs are generated from
//! `proto/jjfsd/v1alpha/jjfsd.proto` and checked in under `src/generated/`,
//! so dependants need no `protoc`; `tests/generated_code.rs` keeps them in
//! sync. The proto documents the conventions: ids
//! are opaque bytes, paths are `/`-separated UTF-8 relative to the workspace
//! root, and every error is a standard gRPC status that jjfsd maps to an
//! errno. Both jjfsd and jj-daemon depend on this crate for the wire format;
//! it has no jj-lib dependency.
//!
//! * **Who serves what:** jj-daemon serves `VfsObjects` and `VfsControl` on its
//!   Unix socket. jjfsd is always the client and opens one `Control` stream per
//!   workspace.
//! * **Locking:** no `VfsObjects` RPC takes jj-daemon's workspace lock, so
//!   jjfsd may call it while jj-daemon waits on a `SnapshotResult`.
//! * **Versioning:** [`check_compatible`] decides whether a peer's `Hello` is
//!   accepted. Only the major version matters.
//! * **Content socket:** [`content`] frames the messages jj-daemon and jjfsd
//!   exchange outside gRPC, to hand over a descriptor of a cached file.
//! * **Building:** needs no `protoc`. Regenerating does: run
//!   `JJFSD_PROTO_REGENERATE=1 cargo test -p jjfsd-proto`.

use tonic::Status;

pub mod content;

/// Generated messages and stubs of package `jjfsd.v1alpha`.
pub mod v1alpha {
    include!("generated/jjfsd.v1alpha.rs");
}

/// The protocol version this crate implements.
pub const PROTOCOL_VERSION: v1alpha::ProtocolVersion =
    v1alpha::ProtocolVersion { major: 1, minor: 0 };

/// The largest chunk of file data in one `ReadFile` or `WriteFile` message.
pub const MAX_CHUNK_BYTES: usize = 1 << 20;

/// The decoding limit both sides set with `max_decoding_message_size`, above
/// tonic's 4 MiB default, for large `SnapshotResult`s and single-page
/// `ReadTree` responses.
/// Contract note: provisional, until those stream or page.
pub const MAX_MESSAGE_BYTES: usize = 64 << 20;

/// Checks a peer's `Hello` version against [`PROTOCOL_VERSION`].
///
/// A peer with a different major version is refused with
/// `FAILED_PRECONDITION`; minor versions only add fields and features, so any
/// minor version is accepted.
pub fn check_compatible(theirs: &v1alpha::ProtocolVersion) -> Result<(), Status> {
    if theirs.major == PROTOCOL_VERSION.major {
        Ok(())
    } else {
        Err(Status::failed_precondition(format!(
            "jjfsd.v1alpha protocol major version {} is not supported; this side speaks {}.{}",
            theirs.major, PROTOCOL_VERSION.major, PROTOCOL_VERSION.minor
        )))
    }
}
