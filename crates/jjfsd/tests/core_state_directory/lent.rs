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

//! The default jjfsd has lent an ignored file to the kernel, and a program
//! still has a mapping of it when ours starts on the state directory. Its
//! stores go around jjfsd, to the bytes file. Here a descriptor stands for the
//! mapping.

use std::os::unix::fs::FileExt as _;

use core_vfs_reimpl::types::OpenFlags as LegacyFlags;
use jjfsd::control::ControlHandler as _;
use jjfsd::core_backends::KernelCaches;
use jjfsd::core_backends::WorkspaceControl;

use super::*;

/// Nothing is mounted, so there is no kernel to tell.
struct NoKernel;

impl KernelCaches for NoKernel {
    fn entry(&self, _: InodeId, _: &OsStr) {}
    fn lookups(&self, _: InodeId) {}
    fn attributes(&self, _: InodeId) {}
    fn inode(&self, _: InodeId) {}
    fn flush(&self, _: Duration) -> VfsResult<()> {
        Ok(())
    }
    fn refused(&self) -> Option<InodeId> {
        None
    }
}

struct Lent {
    target: Target,
    control: WorkspaceControl,
    mapping: fs::File,
    cas: Arc<FakeCas>,
    state: TempDir,
}

/// The committed tree with `content` at the name of the lent file.
fn committed(cas: &FakeCas, content: &[u8]) -> TreeId {
    cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"*.o\n")),
        file("a.o", cas.insert_file(content)),
    ])
}

/// The state directory with the ignored file `a.o` that was lent, and the
/// mapping of its bytes. Not a copy: the mapping is of this very file.
fn left_by_legacy() -> (Arc<FakeCas>, TempDir, fs::File) {
    let (cas, root) = fixture_with_rules("*.o\n");
    let legacy = Mount::new(cas.clone(), root);
    legacy.write("a.o", b"v1");
    let (ino, flags) = (legacy.ino("a.o"), LegacyFlags::new(libc::O_RDWR));
    let fh = legacy.fs.open(owner(), ino, flags).unwrap().fh;
    let lent = legacy.fs.backing_file(owner(), ino, flags).unwrap();
    let mapping = lent.file.try_clone().unwrap();
    drop(lent);
    legacy.fs.release(owner(), ino, fh).unwrap();
    let Mount { env, fs } = legacy;
    drop(fs);
    let state = env.state_dir;
    drop((env.overlay, env.extensions));
    (cas, state, mapping)
}

/// What the default jjfsd leaves there, for its recording.
pub(super) fn state_left_by_legacy() -> Left {
    let (cas, state, _) = left_by_legacy();
    (cas, committed(&FakeCas::new(), b""), state)
}

/// The same from the recording. No program had the file open, so whoever opens
/// the bytes file now stands for the mapping.
fn left_as_recorded() -> (Arc<FakeCas>, TempDir, fs::File) {
    let (cas, _, state) = left::unpack("lent", "*.o\n");
    let mut data = fs::read_dir(state.path().join("overlay/data")).unwrap();
    let bytes = data.next().unwrap().unwrap().path();
    assert!(data.next().is_none());
    let mapping = fs::File::options().read(true).write(true).open(bytes);
    (cas, state, mapping.unwrap())
}

/// While no jjfsd ran, the workspace went on to a commit that has the file. So
/// what the default jjfsd left there shows as an edit of it.
fn lent_over_a_tracked_name() -> impl Iterator<Item = Lent> {
    [left_by_legacy, left_as_recorded].into_iter().map(|leave| {
        let (cas, state, mapping) = leave();
        let target = Target::start(&cas, &committed(&cas, b"of the tree"), state.path());
        assert_eq!(target.read("a.o").unwrap(), b"v1");
        let (workspace, overlay) = (target.workspace.clone(), target.overlay.clone());
        let control = WorkspaceControl::new(workspace, overlay, Box::new(NoKernel));
        control.apply_settings(&Settings::default()).unwrap();
        Lent {
            target,
            control,
            mapping,
            cas,
            state,
        }
    })
}

impl Lent {
    /// Checks out the commit that has `content`, which the snapshot
    /// `generation` has uploaded.
    fn check_out(&self, content: &[u8], generation: u64) {
        let root = committed(&self.cas, content);
        self.control.checkout(&root, Some(generation)).unwrap();
    }
}

#[test]
fn a_store_after_the_snapshot_is_kept_by_its_checkout() {
    for lent in lent_over_a_tracked_name() {
        let generation = lent.control.snapshot().unwrap().snapshot_gen;
        lent.mapping.write_all_at(b"v2", 0).unwrap();
        lent.check_out(b"v1", generation);
        assert_eq!(lent.target.read("a.o").unwrap(), b"v2");
        // No snapshot has it yet, and the next one does.
        let generation = lent.control.snapshot().unwrap().snapshot_gen;
        lent.check_out(b"v2", generation);
        assert_eq!(lent.target.read("a.o").unwrap(), b"v2");
    }
}

#[test]
fn a_store_after_the_checkout_can_be_found_in_lost() {
    for lent in lent_over_a_tracked_name() {
        let generation = lent.control.snapshot().unwrap().snapshot_gen;
        lent.check_out(b"v1", generation);
        assert_eq!(lent.target.read("a.o").unwrap(), b"v1");
        lent.mapping.write_all_at(b"v2", 0).unwrap();
        let lost = lost(lent.state.path());
        assert!(lost.contains(&b"v2".to_vec()), "{lost:?}");
    }
}

/// What a snapshot uploads is what it has seen, whatever is stored meanwhile.
#[test]
fn a_store_during_the_upload_is_not_in_the_snapshot() {
    for lent in lent_over_a_tracked_name() {
        let mapping = lent.mapping.try_clone().unwrap();
        lent.target
            .overlay
            .set_test_hook(Some(Arc::new(move |point| {
                if point == "snapshot:walked" {
                    mapping.write_all_at(b"v2", 0).unwrap();
                }
            })));
        let snapshot = lent.control.snapshot().unwrap();
        lent.target.overlay.set_test_hook(None);
        let [entry] = &snapshot.entries[..] else {
            panic!("{snapshot:?}");
        };
        let kind = format!("{:?}", entry.kind);
        let uploaded = format!("{:?}", lent.cas.insert_file(b"v1"));
        assert!(kind.contains(&uploaded), "{kind}, not {uploaded}");
        assert_eq!(lent.target.read("a.o").unwrap(), b"v2");
    }
}
