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

//! What `jjfsd-legacy` says that it is.

/// `--version` names the dispatcher the binary serves with and its jj-lib;
/// the first line, all that `-V` prints, stays the name and the version.
#[test]
fn version_names_the_dispatcher_and_jj_lib() {
    let print = |flag: &str| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_jjfsd-legacy"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(output.status.success(), "{flag}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let version = concat!("jjfsd ", env!("CARGO_PKG_VERSION"), "\n");
    assert_eq!(print("-V"), version);
    assert_eq!(
        print("--version"),
        format!(
            "{version}dispatcher: core_vfs_reimpl\njj-lib: {}\n",
            jjfsd::settings::JJ_LIB_VERSION
        )
    );
}
