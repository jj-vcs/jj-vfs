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

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;

fn trim_ascii_whitespace(path: &Path) -> &Path {
    let bytes = path.as_os_str().as_bytes();
    let start = bytes
        .iter()
        .position(|&b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|&b| !b.is_ascii_whitespace())
        .map_or(start, |p| p + 1);
    Path::new(OsStr::from_bytes(&bytes[start..end]))
}

/// Normalizes a path into a strictly relative hierarchy within the current
/// subtree.
///
/// # Behavior
/// - Trims leading and trailing ASCII whitespace without decoding into a UTF-8
///   string, preserving non-UTF-8 path bytes safely.
/// - Strips leading root slashes (`/`) and current directory prefixes (`./`).
/// - Skips internal current directory components (`.`).
/// - Trailing slashes are discarded as per `Path::components()`.
/// - **Rejects parent directory navigation (`..`)**: returns a
///   `VfsError::invalid_argument`.
/// - **Rejects prefix components** (such as Windows drive letters): returns a
///   `VfsError::invalid_argument`.
/// - Empty paths, `.`, or `/` normalize to an empty `PathBuf` (`""`),
///   representing the relative root.
///
/// # When to Use
/// Use this function for mount points (e.g. `source.mount`), file registration
/// paths, and workspace targets where a path must refer to a resource strictly
/// within a directory tree and must **never** navigate outside or upwards.
///
/// # Difference from `clean_lexical_path`
/// Unlike [`clean_lexical_path`], which permits `..` to traverse upward within
/// an allowable hierarchy, `normalize_relative_path` strictly forbids any `..`
/// components entirely and strips leading `/` to enforce a relative path rooted
/// at the current directory.
pub fn normalize_relative_path<P: AsRef<Path>>(path: P) -> VfsResult<PathBuf> {
    let path_ref = path.as_ref();
    let trimmed_path = trim_ascii_whitespace(path_ref);
    let mut normalized = PathBuf::new();
    for component in trimmed_path.components() {
        match component {
            Component::Normal(c) => normalized.push(c),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir => {
                return Err(VfsError::invalid_argument(format!(
                    "Path [{}] cannot contain parent directory components (..)",
                    path_ref.display()
                )));
            }
            Component::Prefix(_) => {
                return Err(VfsError::invalid_argument(format!(
                    "Path [{}] contains invalid prefix component",
                    path_ref.display()
                )));
            }
        }
    }
    Ok(normalized)
}

/// Lexically resolves and cleans a path containing relative navigation
/// components (`.` and `..`).
///
/// # Behavior
/// - Preserves leading `RootDir` (`/`) if present, marking the path as
///   absolute.
/// - Pushes `Normal` components without requiring UTF-8 decoding.
/// - Skips `CurDir` (`.`) components.
/// - Resolves `ParentDir` (`..`) by popping the preceding component.
/// - **Enforces root boundary**: If `..` attempts to navigate above the root
///   (popping from an empty relative path or past `RootDir`), returns a
///   `VfsError::invalid_argument`.
/// - **Rejects prefix components** (such as Windows drive letters): returns a
///   `VfsError::invalid_argument`.
///
/// # When to Use
/// Use this function when resolving paths or URLs that legitimately use
/// relative navigation to refer to sibling or ancestor resources within a known
/// hierarchy, such as:
/// - Resolving relative submodule URLs in `.gitmodules` (e.g., `../other-repo`
///   relative to `platform/superproject`).
/// - Resolving relative `<include>` fetch paths in Repo manifests.
///
/// # Difference from `normalize_relative_path`
/// Unlike [`normalize_relative_path`], which strictly rejects any `..`
/// component and strips leading `/`, `clean_lexical_path`:
/// 1. Allows `..` to navigate upwards and resolves it by popping prior
///    segments.
/// 2. Enforces that `..` cannot navigate above the root boundary.
/// 3. Preserves leading `/` for absolute paths rather than stripping it.
pub fn clean_lexical_path<P: AsRef<Path>>(path: P) -> VfsResult<PathBuf> {
    let path_ref = path.as_ref();
    let mut is_absolute = false;
    let mut normalized = PathBuf::new();

    for component in path_ref.components() {
        match component {
            Component::RootDir => {
                is_absolute = true;
                normalized.clear();
                normalized.push(Component::RootDir.as_os_str());
            }
            Component::Normal(c) => normalized.push(c),
            Component::CurDir => {}
            Component::ParentDir => {
                if (is_absolute && normalized == Path::new("/"))
                    || (!is_absolute && normalized.as_os_str().is_empty())
                {
                    return Err(VfsError::invalid_argument(format!(
                        "Path [{}] escapes root boundary via '..'",
                        path_ref.display()
                    )));
                }
                normalized.pop();
            }
            c => {
                return Err(VfsError::invalid_argument(format!(
                    "Unsupported component '{}' in path [{}]",
                    c.as_os_str().to_string_lossy(),
                    path_ref.display()
                )));
            }
        }
    }
    Ok(normalized)
}
