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

use std::sync::Arc;
use std::sync::Mutex;

use crate::core_vfs::error::VfsErrorKind;
use crate::core_vfs::extensions::Extensions;
use crate::core_vfs::extensions::ExtensionsBuilder;

trait SampleService: Send + Sync {
    fn value(&self) -> u32;
}

#[derive(Debug)]
struct ConcreteService(u32);

impl SampleService for ConcreteService {
    fn value(&self) -> u32 {
        self.0
    }
}

struct DropRecorder {
    label: &'static str,
    log: Arc<Mutex<Vec<&'static str>>>,
}

impl Drop for DropRecorder {
    fn drop(&mut self) {
        self.log.lock().unwrap().push(self.label);
    }
}

struct First(#[allow(dead_code)] DropRecorder);
struct Second(#[allow(dead_code)] DropRecorder);
struct Third(#[allow(dead_code)] DropRecorder);

#[test]
fn empty_extensions_returns_none_and_require_errors() {
    let extensions = Extensions::empty();
    assert!(extensions.is_empty());
    assert_eq!(extensions.len(), 0);
    assert!(!extensions.contains::<u32>());
    assert_eq!(extensions.get::<u32>(), None);

    let err = extensions.require::<u32>().unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::FailedPrecondition);
    assert!(err.to_string().contains("u32"));
    assert!(
        err.location()
            .unwrap()
            .file()
            .ends_with("extensions_test.rs")
    );
}

#[test]
fn insert_get_and_require_concrete_types() {
    let extensions = ExtensionsBuilder::new()
        .with(42u32)
        .with(String::from("hello"))
        .build();

    assert!(!extensions.is_empty());
    assert_eq!(extensions.len(), 2);
    assert!(extensions.contains::<u32>());
    assert!(extensions.contains::<String>());
    assert!(!extensions.contains::<u64>());
    assert_eq!(extensions.get::<u32>(), Some(&42u32));
    assert_eq!(extensions.require::<u32>().unwrap(), &42u32);
    assert_eq!(
        extensions.get::<String>().map(String::as_str),
        Some("hello")
    );
    assert_eq!(extensions.get::<u64>(), None);

    let err = extensions.require::<u64>().unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::FailedPrecondition);
    assert!(err.to_string().contains("u64"));
}

#[test]
fn duplicate_insert_replaces_previous_value() {
    let mut builder = ExtensionsBuilder::new();
    builder.insert(1u32).insert(2u32);
    let extensions = builder.build();

    assert_eq!(extensions.len(), 1);
    assert_eq!(extensions.get::<u32>(), Some(&2u32));
}

#[test]
fn trait_object_lookup_requires_exact_arc_dyn_type() {
    let service: Arc<dyn SampleService> = Arc::new(ConcreteService(99));
    let extensions = ExtensionsBuilder::new()
        .with::<Arc<dyn SampleService>>(Arc::clone(&service))
        .build();

    assert!(extensions.contains::<Arc<dyn SampleService>>());
    assert!(!extensions.contains::<Arc<ConcreteService>>());
    let fetched = extensions.require::<Arc<dyn SampleService>>().unwrap();
    assert_eq!(fetched.value(), 99);

    let err = extensions.require::<Arc<ConcreteService>>().unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::FailedPrecondition);
    assert!(err.to_string().contains("ConcreteService"));
}

#[test]
fn drops_extensions_in_reverse_registration_order() {
    let log = Arc::new(Mutex::new(Vec::new()));
    {
        let _extensions = ExtensionsBuilder::new()
            .with(First(DropRecorder {
                label: "first",
                log: Arc::clone(&log),
            }))
            .with(Second(DropRecorder {
                label: "second",
                log: Arc::clone(&log),
            }))
            .with(Third(DropRecorder {
                label: "third",
                log: Arc::clone(&log),
            }))
            .build();
    }
    assert_eq!(*log.lock().unwrap(), vec!["third", "second", "first"]);
}
