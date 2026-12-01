// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Immutable type-indexed extension container for filesystem contexts.
//!
//! Extensions are registered once during startup via [`ExtensionsBuilder`] and
//! frozen into [`Extensions`] before serving requests. Lookups are lock-free
//! and require no interior mutability.
//!
//! Lookup matches the exact concrete type `T`. To share a trait object,
//! register and look up `Arc<dyn MyTrait>` explicitly (for example,
//! `builder.insert::<Arc<dyn MyTrait>>(Arc::clone(&service))` and
//! `extensions.require::<Arc<dyn MyTrait>>()?`).

use std::any::Any;
use std::any::TypeId;
use std::any::type_name;
use std::fmt;

use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsErrorKind;
use crate::core_vfs::error::VfsResult;

/// An immutable, lock-free, type-indexed container of context extensions.
///
/// Built once via [`ExtensionsBuilder`] and dropped in reverse registration
/// (LIFO) order.
#[derive(Default)]
pub struct Extensions {
    entries: Box<[(TypeId, Box<dyn Any + Send + Sync>)]>,
}

impl fmt::Debug for Extensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Extensions")
            .field("len", &self.entries.len())
            .finish()
    }
}

impl Extensions {
    /// Creates an empty extension container without allocating.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Returns a reference to the extension registered under type `T`, if any.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        let target = TypeId::of::<T>();
        self.entries
            .iter()
            .find(|(id, _)| *id == target)
            .and_then(|(_, value)| value.downcast_ref::<T>())
    }

    /// Returns a reference to the extension registered under type `T`, or a
    /// [`VfsErrorKind::FailedPrecondition`] error if it is not registered.
    #[track_caller]
    pub fn require<T: Send + Sync + 'static>(&self) -> VfsResult<&T> {
        if let Some(value) = self.get::<T>() {
            return Ok(value);
        }
        Err(VfsError::new(
            VfsErrorKind::FailedPrecondition,
            format!("Missing required extension: {}", type_name::<T>()),
        ))
    }

    /// Returns `true` if an extension of type `T` is registered.
    pub fn contains<T: Send + Sync + 'static>(&self) -> bool {
        let target = TypeId::of::<T>();
        self.entries.iter().any(|(id, _)| *id == target)
    }

    /// Returns the number of registered extensions.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no extensions are registered.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Builder for constructing an immutable [`Extensions`] container.
#[derive(Default)]
pub struct ExtensionsBuilder {
    entries: Vec<(TypeId, Box<dyn Any + Send + Sync>)>,
}

impl fmt::Debug for ExtensionsBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtensionsBuilder")
            .field("len", &self.entries.len())
            .finish()
    }
}

impl ExtensionsBuilder {
    /// Creates an empty builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an extension of type `T`, replacing any previously registered
    /// value of the same type.
    pub fn insert<T: Send + Sync + 'static>(&mut self, value: T) -> &mut Self {
        let id = TypeId::of::<T>();
        if let Some(pos) = self
            .entries
            .iter()
            .position(|(existing, _)| *existing == id)
        {
            self.entries.remove(pos);
        }
        self.entries.push((id, Box::new(value)));
        self
    }

    /// Chainable variant of [`Self::insert`].
    pub fn with<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        self.insert(value);
        self
    }

    /// Freezes the registered extensions into an immutable [`Extensions`].
    ///
    /// Entries are stored in reverse registration order so that Rust's slice
    /// drop order tears down extensions in LIFO order.
    pub fn build(mut self) -> Extensions {
        self.entries.reverse();
        Extensions {
            entries: self.entries.into_boxed_slice(),
        }
    }
}
