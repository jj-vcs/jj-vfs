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

//! The seeds of the random tests (`write_model`, `excludes_parity_with_jj_lib`,
//! and both under `on_core`).
//!
//! * **By default** a test runs the first ten seeds of its plan and the extras
//!   that, with them, reached every line of jjfsd and core_vfs that the first
//!   300 reached, in both test binaries, when `ci/pick-seeds.sh` picked them.
//!   They hold only for the code and the random draws of then: a change to a
//!   generator (a new step, another order of draws) or to the code they reach
//!   makes them arbitrary, without any test failing. Pick them again then. The
//!   nightly run of 300 new seeds is what catches what they miss meanwhile.
//! * **`JJ_VFS_FULL_RANDOM=1`** runs [`FULL`] seeds from the plan's seed
//!   variable on (the scheduled workflow `random-full` gives a new one each
//!   day); any other value is off. The seed and count variables alone pick
//!   seeds too.
//! * **Every seed runs,** on as many threads as the machine has, and the test
//!   then fails with each failing seed and the command that runs it alone.

use std::panic::AssertUnwindSafe;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

/// How many seeds run with `JJ_VFS_FULL_RANDOM` set.
pub const FULL: u64 = 300;

/// The seeds of one random test.
pub struct Plan {
    /// The variables that pick the first seed and how many run.
    pub seed_var: &'static str,
    pub count_var: &'static str,
    /// The first seed; the default run has it and the nine after it.
    pub first: u64,
    /// The seeds that the default run has besides.
    pub extras: &'static [u64],
}

/// The number in the variable `name`, if it is set. Anything else there fails
/// the test: a typo must not run the default seeds instead.
pub fn number(name: &str) -> Option<u64> {
    let value = std::env::var(name).ok()?;
    let number = value.parse().ok();
    Some(number.unwrap_or_else(|| panic!("{name}={value:?} is not a number")))
}

impl Plan {
    pub fn seeds(&self) -> Vec<u64> {
        let (first, count) = (number(self.seed_var), number(self.count_var));
        let full = std::env::var("JJ_VFS_FULL_RANDOM").is_ok_and(|value| value == "1");
        if first.is_none() && count.is_none() && !full {
            let prefix = self.first..self.first + 10;
            return prefix.chain(self.extras.iter().copied()).collect();
        }
        let first = first.unwrap_or(self.first);
        let count = count.unwrap_or(FULL);
        (0..count)
            .map(|i| {
                first.checked_add(i).unwrap_or_else(|| {
                    panic!(
                        "{}={first} and {}={count} go past the largest seed",
                        self.seed_var, self.count_var
                    )
                })
            })
            .collect()
    }

    /// Runs `one` for every seed, and fails after them all if any failed.
    /// `test` is the test's path: `module_path!()` and its name. Returns the
    /// sum of what the seeds returned.
    pub fn run(&self, test: &str, one: impl Fn(u64) -> usize + Sync) -> usize {
        let seeds = self.seeds();
        let next = AtomicUsize::new(0);
        let total = AtomicUsize::new(0);
        let failed = Mutex::new(Vec::new());
        let threads = std::thread::available_parallelism().map_or(1, usize::from);
        std::thread::scope(|scope| {
            for _ in 0..threads.min(seeds.len()) {
                scope.spawn(|| {
                    while let Some(&seed) = seeds.get(next.fetch_add(1, Ordering::Relaxed)) {
                        match std::panic::catch_unwind(AssertUnwindSafe(|| one(seed))) {
                            Ok(count) => {
                                total.fetch_add(count, Ordering::Relaxed);
                            }
                            Err(_) => failed.lock().unwrap().push(seed),
                        }
                    }
                });
            }
        });
        let mut failed = failed.into_inner().unwrap();
        failed.sort_unstable();
        if !failed.is_empty() {
            // `on_core::write_model::x` is `x` of `write_model` in the
            // binary `on_core`.
            let (binary, path) = test.split_once("::").expect("a test in a module");
            // cargo-offload passes these variables to the build VM only when
            // named there, with what is named already.
            let named = std::env::var("CARGO_OFFLOAD_FORWARD_ENV")
                .map_or_else(|_| String::new(), |named| format!("{named},"));
            let again: Vec<String> = (failed.iter())
                .map(|seed| {
                    format!(
                        "  CARGO_OFFLOAD_FORWARD_ENV={named}{seed_var},{count_var} \
                         {seed_var}={seed} {count_var}=1 cargo test -p jjfsd --all-features \
                         --test {binary} -- --exact {path}",
                        seed_var = self.seed_var,
                        count_var = self.count_var,
                    )
                })
                .collect();
            panic!(
                "failing seeds: {failed:?}; each alone:\n{}",
                again.join("\n")
            );
        }
        total.into_inner()
    }
}
