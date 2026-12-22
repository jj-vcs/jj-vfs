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

//! A sequence of steps as text: what a mismatch is saved as and replayed
//! from. A step is one line, an operation and its arguments separated by
//! single spaces (so no path holds a space); [`super::side`] gives each its
//! meaning. Lines that start with `#` are comments.

use std::path::Path;
use std::path::PathBuf;

const HEADER: &str = "jjfsd differential trace 1";

/// How much is compared after a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The step's result, a snapshot, and everything the mount shows.
    EveryStep,
    /// The step's result; the rest after the last step.
    Sparse,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Self::EveryStep => "every-step",
            Self::Sparse => "sparse",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trace {
    /// The profile and seed, or the workflow, it came from.
    pub name: String,
    pub mode: Mode,
    pub steps: Vec<String>,
}

impl Trace {
    pub fn parse(text: &str) -> Result<Trace, String> {
        let mut lines = text
            .lines()
            .filter(|line| !line.starts_with('#') && !line.trim().is_empty());
        let mut expect = |prefix: &str| {
            let line = lines.next().unwrap_or_default();
            line.strip_prefix(prefix)
                .map(str::to_owned)
                .ok_or_else(|| format!("expected a line {prefix:?}, got {line:?}"))
        };
        expect(HEADER)?;
        let name = expect("name ")?;
        let mode = expect("mode ")?;
        let mode = [Mode::EveryStep, Mode::Sparse]
            .into_iter()
            .find(|known| known.name() == mode)
            .ok_or_else(|| format!("unknown mode {mode:?}"))?;
        expect("steps")?;
        let steps: Vec<String> = lines.map(str::to_owned).collect();
        if steps.is_empty() {
            return Err("no steps".to_owned());
        }
        Ok(Trace { name, mode, steps })
    }

    pub fn load(path: &Path) -> Result<Trace, String> {
        Self::parse(&std::fs::read_to_string(path).map_err(|error| error.to_string())?)
    }

    fn text(&self, comment: &str) -> String {
        let mut text = format!("{HEADER}\n");
        for line in comment.lines() {
            text += &format!("# {line}\n");
        }
        text += &format!("name {}\nmode {}\nsteps\n", self.name, self.mode.name());
        for step in &self.steps {
            text += &format!("{step}\n");
        }
        text
    }

    /// Writes the trace to `<name>-<mode><suffix>.trace` in `JJFSD_DIFF_OUT`,
    /// or in cargo's directory for the files of tests.
    pub fn save(&self, suffix: &str, comment: &str) -> PathBuf {
        let dir = std::env::var_os("JJFSD_DIFF_OUT").map_or_else(
            || Path::new(env!("CARGO_TARGET_TMPDIR")).join("jjfsd-differential"),
            PathBuf::from,
        );
        std::fs::create_dir_all(&dir).expect("create the directory for traces");
        let path = dir.join(format!("{}-{}{suffix}.trace", self.name, self.mode.name()));
        std::fs::write(&path, self.text(comment)).expect("write a trace");
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trace_reads_back_as_written() {
        let trace = Trace {
            name: "full-7".to_owned(),
            mode: Mode::Sparse,
            steps: vec!["mkdir d0 0755".to_owned(), "snapshot".to_owned()],
        };
        assert_eq!(Trace::parse(&trace.text("two\nlines")), Ok(trace));
    }
}
