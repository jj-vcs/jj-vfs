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

//! Whether a jjfsd really gets FUSE passthrough on this machine.
//!
//! jjfsd asks for it, but the kernel grants it only to a process with
//! `CAP_SYS_ADMIN` and only for backing file systems it can use, and jjfsd
//! reports a refusal in its log at most. Two runs that differ in it tested
//! different code, so [`measured`] finds out by looking, once per binary: with
//! jjfsd frozen, an uncached read of an ignored file comes back only if the
//! kernel answers it from the backing file.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::mpsc;
use std::time::Duration;

use crate::binary::Binary;
use crate::fixture::workspace_tree;
use crate::harness;
use crate::observe;
use crate::subject::StartOptions;
use crate::subject::Subject;
use crate::watch;

/// How long the kernel gets for a read of 4 KiB that it answers alone.
const KERNEL_ONLY: Duration = Duration::from_secs(3);

/// How long the whole measurement may take.
const LIMIT: Duration = Duration::from_secs(180);

/// `active` or `inactive`, or `unknown: ` and why, for jjfsd processes of
/// `binary` with this run's settings.
pub fn measured(binary: &Binary) -> String {
    if binary.implementation.only_reads() {
        // It takes no file to measure with, and has no passthrough.
        return "not measured".to_owned();
    }
    static MEASURED: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());
    let mut measured = MEASURED.lock().unwrap_or_else(PoisonError::into_inner);
    measured
        .entry(binary.path.clone())
        .or_insert_with(|| {
            let (result, expired) = watch::watched(LIMIT, || is_active(binary));
            match harness::verdict(result, expired) {
                Ok(true) => "active".to_owned(),
                Ok(false) => "inactive".to_owned(),
                Err(error) => format!("unknown: {error}"),
            }
        })
        .clone()
}

fn is_active(binary: &Binary) -> bool {
    let mut subject = Subject::start_binary(binary, &workspace_tree(), &StartOptions::default());
    // `target/` is ignored: only such files are offered to the kernel.
    let path = subject.join("target/probe");
    fs::create_dir(subject.join("target")).unwrap();
    fs::write(&path, vec![b'p'; 4096]).unwrap();
    let file = observe::open_direct(&path).unwrap();
    subject.freeze();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(observe::read_block(&file));
    });
    let early = receiver.recv_timeout(KERNEL_ONLY);
    subject.thaw();
    let active = early.is_ok();
    let block = early
        .or_else(|_| receiver.recv_timeout(LIMIT))
        .expect("the read of the probe")
        .unwrap();
    assert_eq!(block, vec![b'p'; 4096], "the bytes of the probe");
    active
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subject::passthrough_setting;

    /// The measurement takes an answer from a frozen jjfsd for one of the
    /// kernel, so a frozen jjfsd may answer nothing, from the first moment on.
    #[test]
    fn a_frozen_jjfsd_answers_nothing() {
        let _watch = crate::watch::for_self_test(crate::harness::SCENARIO_LIMIT);
        if !harness::prerequisites("freeze self test", harness::MOUNT) {
            return;
        }
        let binary = Binary::for_self_tests();
        let mut subject =
            Subject::start_binary(binary, &workspace_tree(), &StartOptions::default());
        // Tracked, so the kernel never serves it alone.
        let path = subject.join("a.txt");
        fs::write(&path, vec![b'p'; 4096]).unwrap();
        for round in 0..200 {
            let file = observe::open_direct(&path).unwrap();
            subject.freeze();
            let (sender, receiver) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = sender.send(observe::read_block(&file));
            });
            let early = receiver.recv_timeout(Duration::from_millis(20));
            subject.thaw();
            assert!(early.is_err(), "round {round}: answered while frozen");
            receiver.recv_timeout(LIMIT).unwrap().unwrap();
        }
        subject.leaves_unretired_changes("a.txt");
    }

    /// `CAP_SYS_ADMIN` is what the kernel wants for passthrough. Without it
    /// the measurement must say "inactive"; with it either may be true (the
    /// backing file system has a say), but it must be known.
    #[test]
    fn passthrough_is_measured() {
        let _watch = crate::watch::for_self_test(crate::harness::SCENARIO_LIMIT);
        if !harness::prerequisites("passthrough self test", harness::MOUNT) {
            return;
        }
        let seen = measured(Binary::for_self_tests());
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let capabilities = (status.lines())
            .find_map(|line| line.strip_prefix("CapEff:"))
            .map(|value| u64::from_str_radix(value.trim(), 16).unwrap())
            .unwrap();
        let admin = capabilities & (1 << 21) != 0;
        if admin && passthrough_setting() == "on" {
            assert!(!seen.starts_with("unknown"), "{seen}");
        } else {
            assert_eq!(seen, "inactive");
        }
    }
}
