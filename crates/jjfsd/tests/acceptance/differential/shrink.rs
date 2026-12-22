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

//! Finds a shorter sequence that still fails, by leaving out runs of steps:
//! halves first, then ever shorter runs, until no single step can go or the
//! budget is spent. The result fails whenever the input does.

use std::time::Instant;

/// `fails` runs a sequence; it is called at most `runs` times, and not after
/// `deadline`.
pub fn shrink(
    mut steps: Vec<String>,
    mut runs: usize,
    deadline: Instant,
    mut fails: impl FnMut(&[String]) -> bool,
) -> Vec<String> {
    let mut chunk = steps.len().div_ceil(2);
    while chunk > 0 {
        let mut removed = false;
        let mut end = steps.len();
        while end > 0 {
            let start = end.saturating_sub(chunk);
            let shorter = [&steps[..start], &steps[end..]].concat();
            if runs == 0 || Instant::now() >= deadline {
                return steps;
            }
            // A sequence without steps is no trace.
            if !shorter.is_empty() {
                runs -= 1;
                if fails(&shorter) {
                    steps = shorter;
                    removed = true;
                }
            }
            end = start;
        }
        // One step may only become removable once another is gone.
        if chunk > 1 || !removed {
            chunk /= 2;
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn numbers(count: usize) -> Vec<String> {
        (0..count).map(|n| n.to_string()).collect()
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[test]
    fn it_keeps_only_what_the_failure_needs() {
        let needs = ["3".to_owned(), "17".to_owned()];
        let least = shrink(numbers(40), 1000, later(), |steps| {
            needs.iter().all(|step| steps.contains(step))
        });
        assert_eq!(least, needs);
    }

    #[test]
    fn it_stops_at_its_budget_with_a_failing_sequence() {
        let mut runs = 0;
        let least = shrink(numbers(40), 5, later(), |steps| {
            runs += 1;
            steps.contains(&"3".to_owned())
        });
        assert_eq!(runs, 5);
        assert!(least.contains(&"3".to_owned()));
        let least = shrink(numbers(4), 5, Instant::now(), |_| panic!("ran"));
        assert_eq!(least, numbers(4));
    }
}
