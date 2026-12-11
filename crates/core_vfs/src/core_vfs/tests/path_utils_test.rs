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

use std::path::PathBuf;

use crate::core_vfs::path_utils::*;

#[test]
fn test_normalize_relative_path_empty_and_root() {
    assert_eq!(normalize_relative_path("").unwrap(), PathBuf::from(""));
    assert_eq!(normalize_relative_path(".").unwrap(), PathBuf::from(""));
    assert_eq!(normalize_relative_path("./").unwrap(), PathBuf::from(""));
    assert_eq!(normalize_relative_path("/").unwrap(), PathBuf::from(""));
    assert_eq!(normalize_relative_path("///").unwrap(), PathBuf::from(""));
    assert_eq!(normalize_relative_path("./.").unwrap(), PathBuf::from(""));
    assert_eq!(normalize_relative_path("   ").unwrap(), PathBuf::from(""));
    assert_eq!(
        normalize_relative_path("  ./  ").unwrap(),
        PathBuf::from("")
    );
}

#[test]
fn test_normalize_relative_path_valid() {
    assert_eq!(
        normalize_relative_path("foo").unwrap(),
        PathBuf::from("foo")
    );
    assert_eq!(
        normalize_relative_path("foo/").unwrap(),
        PathBuf::from("foo")
    );
    assert_eq!(
        normalize_relative_path("./foo").unwrap(),
        PathBuf::from("foo")
    );
    assert_eq!(
        normalize_relative_path("./foo/").unwrap(),
        PathBuf::from("foo")
    );
    assert_eq!(
        normalize_relative_path("/foo/bar").unwrap(),
        PathBuf::from("foo/bar")
    );
    assert_eq!(
        normalize_relative_path("./foo/bar/").unwrap(),
        PathBuf::from("foo/bar")
    );
    assert_eq!(
        normalize_relative_path("//foo///bar//").unwrap(),
        PathBuf::from("foo/bar")
    );
    assert_eq!(
        normalize_relative_path("foo/./bar").unwrap(),
        PathBuf::from("foo/bar")
    );
    assert_eq!(
        normalize_relative_path("a/b/c/d").unwrap(),
        PathBuf::from("a/b/c/d")
    );
}

#[test]
fn test_normalize_relative_path_rejects_parent_dir() {
    assert!(normalize_relative_path("..").is_err());
    assert!(normalize_relative_path("../foo").is_err());
    assert!(normalize_relative_path("foo/..").is_err());
    assert!(normalize_relative_path("foo/../bar").is_err());
    assert!(normalize_relative_path("/foo/../../bar").is_err());
}

#[test]
fn test_clean_lexical_path_relative() {
    assert_eq!(clean_lexical_path("a/b/c").unwrap(), PathBuf::from("a/b/c"));
    assert_eq!(
        clean_lexical_path("a/b/../c").unwrap(),
        PathBuf::from("a/c")
    );
    assert_eq!(
        clean_lexical_path("a/b/./c/..").unwrap(),
        PathBuf::from("a/b")
    );
    assert_eq!(
        clean_lexical_path("a/b/c/../../..").unwrap(),
        PathBuf::from("")
    );
    assert_eq!(clean_lexical_path("a/..").unwrap(), PathBuf::from(""));
    assert!(clean_lexical_path("..").is_err());
    assert!(clean_lexical_path("a/../..").is_err());
    assert!(clean_lexical_path("a/b/../../../c").is_err());
}

#[test]
fn test_clean_lexical_path_absolute() {
    assert_eq!(
        clean_lexical_path("/a/b/c").unwrap(),
        PathBuf::from("/a/b/c")
    );
    assert_eq!(
        clean_lexical_path("/a/b/../c").unwrap(),
        PathBuf::from("/a/c")
    );
    assert_eq!(clean_lexical_path("/a/..").unwrap(), PathBuf::from("/"));
    assert!(clean_lexical_path("/a/../..").is_err());
    assert!(clean_lexical_path("/..").is_err());
}

#[test]
fn test_non_utf8_path_handling() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    // Create an invalid UTF-8 OsStr containing non-UTF-8 bytes (e.g. 0xff,
    // 0xfe)
    let non_utf8_bytes = b"foo/\xff\xfe/bar";
    let non_utf8_os_str = OsStr::from_bytes(non_utf8_bytes);
    let path = Path::new(non_utf8_os_str);

    let norm = normalize_relative_path(path).unwrap();
    assert_eq!(norm.as_os_str().as_bytes(), b"foo/\xff\xfe/bar");

    let clean = clean_lexical_path(path).unwrap();
    assert_eq!(clean.as_os_str().as_bytes(), b"foo/\xff\xfe/bar");

    // Test non-UTF-8 path with parent navigation
    let relative_traversal_bytes = b"foo/\xff\xfe/../bar";
    let rel_path = Path::new(OsStr::from_bytes(relative_traversal_bytes));
    let clean_rel = clean_lexical_path(rel_path).unwrap();
    assert_eq!(clean_rel.as_os_str().as_bytes(), b"foo/bar");
}
