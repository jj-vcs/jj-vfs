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

//! The settings jj-daemon sends as the first message of a `Control` stream
//! (`Settings` in the proto), and the shared handle jjfsd keeps them in.
//!
//! * **Memory only.** Settings are never persisted: every attach brings them
//!   again, and jjfsd serves no mount before the first ones arrive, so no run
//!   starts without them.
//! * **Replaced as a whole.** A `Settings` received on a new attach, or later
//!   on the same stream, replaces the previous one; nothing merges. A
//!   `Settings` that fails validation (another jj-lib version) is never stored,
//!   so the last good one stays in use while jjfsd attaches again. A mismatch
//!   is an error by design, not a state to support: jj-daemon and jjfsd are
//!   upgraded together and restarted together (see `control` for what jjfsd
//!   does meanwhile).
//! * **One jj-lib.** jj-daemon and jjfsd link the same gitignore matcher, so an
//!   excludes file means the same on both sides only if the jj-lib versions are
//!   equal. [`JJ_LIB_VERSION`] is the version cargo resolved for this crate
//!   (see `build.rs`), not a string kept by hand.
//! * **Applied in order.** The handler applies each good `Settings` to the
//!   classifier ([`crate::control::ControlHandler::apply_settings`]), before
//!   the handle shows it for an attach, and in turn with the requests for one
//!   sent again, so a snapshot queued behind it walks with it.
//! * **Observers.** [`SettingsHandle::subscribe`] reports every change of the
//!   stored value, so code that derives state from the settings (the ignore
//!   matcher) can rebuild it. A `Settings` equal to the stored one is not a
//!   change.

use std::path::Path;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use jj_lib::gitignore::GitIgnoreError;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::repo_path::RepoPath;
use jjfsd_proto::v1alpha;
use tokio::sync::watch;

/// The version of the jj-lib this jjfsd links, from `Cargo.lock`.
pub const JJ_LIB_VERSION: &str = env!("JJFSD_JJ_LIB_VERSION");

/// One excludes file: where jj-daemon read it, for messages, and its bytes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IgnoreFile {
    pub origin: String,
    pub content: Vec<u8>,
}

/// jj-daemon's settings for one workspace.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Settings {
    /// The global excludes file, then the repository's `.git/info/exclude`,
    /// lowest precedence first; a file that does not exist is absent.
    pub excludes: Vec<IgnoreFile>,
    /// The jj-lib version jj-daemon is built with.
    pub jj_lib_version: String,
}

impl Settings {
    /// Converts a message, failing when it names another jj-lib than
    /// `expected`: the two sides would then read the same excludes
    /// differently. The versions are the jj-lib release numbers, so two
    /// builds from different fork commits between releases compare equal
    /// even if the matcher changed in between.
    pub fn from_proto(
        message: v1alpha::Settings,
        expected_jj_lib_version: &str,
    ) -> Result<Settings, VfsError> {
        if message.jj_lib_version != expected_jj_lib_version {
            return Err(VfsError::failed_precondition(format!(
                "jj-daemon is built with jj-lib {:?} but jjfsd with jj-lib {:?}: both read \
                 gitignore files with that library and must use the same version. Upgrade \
                 jj-daemon and jjfsd together and restart them together.",
                message.jj_lib_version, expected_jj_lib_version
            )));
        }
        Ok(Settings {
            excludes: message
                .excludes
                .into_iter()
                .map(|file| IgnoreFile {
                    origin: file.origin,
                    content: file.content,
                })
                .collect(),
            jj_lib_version: message.jj_lib_version,
        })
    }

    /// The excludes as one gitignore matcher, rooted at the workspace root:
    /// the same chain stock jj builds, each file over the ones before it. A
    /// file whose bytes jj-lib cannot parse is an error naming its origin.
    pub fn base_ignores(&self) -> Result<Arc<GitIgnoreFile>, GitIgnoreError> {
        base_ignores(&self.excludes)
    }
}

/// [`Settings::base_ignores`] for a list of excludes files.
pub fn base_ignores(excludes: &[IgnoreFile]) -> Result<Arc<GitIgnoreFile>, GitIgnoreError> {
    excludes
        .iter()
        .try_fold(GitIgnoreFile::empty(), |chain, file| {
            chain.chain(RepoPath::root(), Path::new(&file.origin), &file.content)
        })
}

/// The current settings, shared between the `Control` stream, which stores
/// them, and the code that reads them. Clones share one value.
#[derive(Clone, Debug)]
pub struct SettingsHandle {
    sender: Arc<watch::Sender<Option<Arc<Settings>>>>,
}

impl Default for SettingsHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsHandle {
    /// A handle that holds no settings yet.
    pub fn new() -> Self {
        Self {
            sender: Arc::new(watch::Sender::new(None)),
        }
    }

    /// The settings of the last good attach, or `None` before the first one.
    pub fn current(&self) -> Option<Arc<Settings>> {
        self.sender.borrow().clone()
    }

    /// Reports each change of the stored settings, starting with the current
    /// value.
    pub fn subscribe(&self) -> watch::Receiver<Option<Arc<Settings>>> {
        self.sender.subscribe()
    }

    /// Replaces the stored settings; observers wake only if they differ.
    pub fn replace(&self, settings: Settings) {
        self.sender.send_if_modified(|current| {
            if current.as_deref() == Some(&settings) {
                return false;
            }
            *current = Some(Arc::new(settings));
            true
        });
    }
}
